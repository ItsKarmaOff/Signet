//! The life of an extension seen from `chrome.runtime`: reload, update checks against the store, and the browser update marker.

use super::rtstate::{RtAnswer, RtOp};
use super::{Effect, ExtensionHost};
use crate::api::Reply;
use crate::common::{CrxResult, Emitter};
use crate::crx::{parse_update_response, update_check_url};
use crate::registry::Source;
use serde_json::{json, Value};
use std::path::PathBuf;

/// `runtime.requestUpdateCheck` answers `throttled` when the extension asked less than this long ago.
const UPDATE_CHECK_EVERY_MS: u64 = 5 * 60 * 1000;

const NO_UPDATES: &str = "Autoupdate is not enabled.";

impl ExtensionHost {
    /// `runtime.reload`: the extension is unloaded and loaded again. An unpacked folder is read again (it may have
    /// changed), a store extension restarts as it is. Raises `onInstalled` (`update`) and `onExtensionLoaded` (`reload`).
    pub(crate) fn reload_extension(&mut self, id: &str) -> Vec<Effect> {
        if let Some(path) = self.unpacked.path_of(id).map(PathBuf::from) {
            return self.reload_unpacked(&path);
        }
        let Some(version) = self.registry.get(id).filter(|i| i.enabled).map(|i| i.version.clone()) else { return vec![] };
        let mut fx = Vec::new();
        self.deactivate(id, &mut fx);
        self.activate(id, &mut fx);
        self.out.emit(id, "runtime.onInstalled", vec![json!({ "reason": "update", "previousVersion": version })], true, true);
        self.loaded(id, "reload");
        self.pump(&mut fx);
        fx
    }

    /// `runtime.requestUpdateCheck`: asks the store whether a newer version exists. Only extensions installed from the
    /// store can be updated; the app does the HTTP request and answers with [`RtAnswer::UpdateCheck`].
    pub(crate) fn request_update_check(&mut self, ext: &str, call_id: u64, fx: &mut Vec<Effect>) -> Reply {
        let Some(item) = self.registry.get(ext) else { return Reply::err(NO_UPDATES) };
        if item.source != Source::Store {
            return Reply::err(NO_UPDATES);
        }
        let now = self.now();
        if self.rt.update_checks.get(ext).is_some_and(|last| now.saturating_sub(*last) < UPDATE_CHECK_EVERY_MS) {
            return Reply::json(json!({ "status": "throttled" }));
        }
        self.rt.update_checks.insert(ext.to_string(), now);
        let url = update_check_url(&[(ext.to_string(), item.version.clone())], &self.cfg.prodversion);
        self.rt.update_calls.insert(call_id, ext.to_string());
        fx.push(Effect::Rt(RtOp::UpdateCheck { call_id, url }));
        Reply::Later
    }

    /// What the app found out: a native host event, an update check answer, or the end of a web auth flow.
    pub fn rt_answer(&mut self, answer: RtAnswer) -> Vec<Effect> {
        match answer {
            RtAnswer::Native { port, event } => self.native_event(port, event),
            RtAnswer::UpdateCheck { call_id, body } => self.update_check_done(call_id, body),
            RtAnswer::Auth { flow, outcome } => self.auth_flow_done(flow, outcome),
        }
    }

    fn update_check_done(&mut self, call_id: u64, body: Result<String, String>) -> Vec<Effect> {
        let Some(ext) = self.rt.update_calls.remove(&call_id) else { return vec![] };
        let result = match body {
            Err(_) => CrxResult::err("Update check failed."),
            Ok(xml) => {
                let current = self.registry.get(&ext).map(|i| i.version.clone()).unwrap_or_default();
                let newer = parse_update_response(&xml).into_iter().find(|u| u.id == ext && crate::manifest::compare_versions(&u.version, &current) == std::cmp::Ordering::Greater);
                CrxResult::ok(match newer {
                    Some(u) => json!({ "status": "update_available", "version": u.version }),
                    None => json!({ "status": "no_update" }),
                })
            }
        };
        vec![Effect::Reply { call_id, result }]
    }

    /// True when the browser engine is not the one of the previous run (extensions then get `onInstalled` with reason
    /// `chrome_update`). The first run only records the version. Remembers the current one.
    pub(crate) fn browser_updated(&mut self) -> bool {
        let file = self.cfg.data_dir.join("extension-browser-version.json");
        let now: Value = json!(self.cfg.prodversion);
        let before: Option<Value> = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok());
        if before.as_ref() != Some(&now) {
            let _ = crate::common::write_atomic(&file, now.to_string().as_bytes());
        }
        before.is_some_and(|b| b != now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostConfig;
    use crate::router::RouterAction;

    fn named(fx: &[Effect], name: &str) -> Option<Vec<Value>> {
        fx.iter().find_map(|e| if let Effect::Router(RouterAction::DeliverRunning { name: n, args, .. }) = e { (n == name).then(|| args.clone()) } else { None })
    }

    fn unpacked(h: &mut ExtensionHost, root: &std::path::Path, extra: Value) -> String {
        let dir = root.join("ext");
        std::fs::create_dir_all(&dir).expect("dir");
        let mut m = json!({ "manifest_version": 3, "name": "E", "version": "1.0" });
        for (k, v) in extra.as_object().expect("object") {
            m[k] = v.clone();
        }
        std::fs::write(dir.join("manifest.json"), m.to_string()).expect("manifest");
        h.add_unpacked(&dir).expect("add");
        crate::id::id_from_path(&dir)
    }

    /// An extension that looks installed from the store and is loaded.
    fn store_ext(h: &mut ExtensionHost, root: &std::path::Path) -> String {
        let dir = root.join("store-ext");
        std::fs::create_dir_all(&dir).expect("dir");
        let m = json!({ "manifest_version": 3, "name": "S", "version": "1.0" });
        std::fs::write(dir.join("manifest.json"), m.to_string()).expect("manifest");
        let manifest = crate::manifest::Manifest::from_value(m).expect("manifest");
        let id = "a".repeat(32);
        h.registry.add(crate::registry::Installed { id: id.clone(), version: "1.0".into(), name: "S".into(), dir, source: Source::Store, enabled: true, installed_at: 0, manifest }, 1);
        let mut fx = vec![];
        h.activate(&id, &mut fx);
        id
    }

    #[test]
    fn reload_runs_the_extension_again_and_says_so() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let id = unpacked(&mut h, d.path(), json!({}));
        let fx = h.reload_extension(&id);
        assert!(fx.iter().any(|e| matches!(e, Effect::UnloadExtension { .. })) && fx.iter().any(|e| matches!(e, Effect::LoadExtension { .. })));
        assert_eq!(named(&fx, "runtime.onInstalled"), Some(vec![json!({ "reason": "update", "previousVersion": "1.0" })]));
        assert_eq!(named(&fx, "runtime.onExtensionLoaded"), Some(vec![json!({ "reason": "reload" })]));
    }

    #[test]
    fn a_store_extension_reloads_without_its_folder_changing() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let id = store_ext(&mut h, d.path());
        let fx = h.reload_extension(&id);
        assert!(fx.iter().any(|e| matches!(e, Effect::LoadExtension { .. })));
        assert_eq!(named(&fx, "runtime.onInstalled"), Some(vec![json!({ "reason": "update", "previousVersion": "1.0" })]));
    }

    #[test]
    fn the_browser_update_marker_is_recorded_and_compared() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut cfg = HostConfig::new(d.path());
        cfg.prodversion = "150.0.1.0".into();
        let mut h = ExtensionHost::new(cfg);
        assert!(!h.browser_updated(), "first run only records");
        assert!(!h.browser_updated(), "same engine");
        h.cfg.prodversion = "151.0.1.0".into();
        assert!(h.browser_updated());
        assert!(!h.browser_updated());
    }

    #[test]
    fn update_check_is_for_store_extensions_throttled_and_compared_with_the_installed_version() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let dev = unpacked(&mut h, d.path(), json!({}));
        let mut fx = vec![];
        assert!(matches!(h.request_update_check(&dev, 5, &mut fx), Reply::Now(CrxResult::Err(m)) if m == NO_UPDATES), "an unpacked folder has no updates");
        let id = store_ext(&mut h, d.path());
        assert!(matches!(h.request_update_check(&id, 6, &mut fx), Reply::Later));
        assert!(matches!(&fx[0], Effect::Rt(RtOp::UpdateCheck { call_id: 6, url }) if url.contains(&id)));
        let xml = |v: &str| format!(r#"<gupdate><app appid="{id}"><updatecheck codebase="https://x.test/e.crx" version="{v}" status="ok"/></app></gupdate>"#);
        let out = h.rt_answer(RtAnswer::UpdateCheck { call_id: 6, body: Ok(xml("1.1")) });
        assert_eq!(out, vec![Effect::Reply { call_id: 6, result: CrxResult::ok(json!({ "status": "update_available", "version": "1.1" })) }]);
        // Asking again at once is throttled.
        assert!(matches!(h.request_update_check(&id, 7, &mut fx), Reply::Now(CrxResult::Ok(Some(v))) if v["status"] == "throttled"));
        h.rt.update_checks.clear();
        assert!(matches!(h.request_update_check(&id, 8, &mut fx), Reply::Later));
        let out = h.rt_answer(RtAnswer::UpdateCheck { call_id: 8, body: Ok(xml("1.0")) });
        assert_eq!(out, vec![Effect::Reply { call_id: 8, result: CrxResult::ok(json!({ "status": "no_update" })) }]);
        h.rt.update_checks.clear();
        let mut fx = vec![];
        assert!(matches!(h.request_update_check(&id, 9, &mut fx), Reply::Later));
        let out = h.rt_answer(RtAnswer::UpdateCheck { call_id: 9, body: Err("offline".into()) });
        assert_eq!(out, vec![Effect::Reply { call_id: 9, result: CrxResult::err("Update check failed.") }]);
    }
}
