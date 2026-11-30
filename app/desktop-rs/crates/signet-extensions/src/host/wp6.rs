//! Host side of the declarative and remaining API gaps: `declarativeContent` changes, managed storage, host access
//! requests, `onRuleMatchedDebug`. The domain code is in `api/declarative_content.rs`, `managed.rs`, `action.rs` and the
//! DNR engine; this file only connects them to the host's models and effects.

use super::{Effect, ExtensionHost};
use crate::action::{png_icons, IconUpdate};
use crate::api::declarative_content::{DcChange, DeclarativeContent};
use crate::api::tab_events::TabEvent;
use crate::common::Emitter;
use crate::host::Injection;
use crate::manifest::RunAt;
use crate::registry::Source;
use crate::scripting::{Body, ExecSpec, ExecWorld, FrameSelect, ScriptJob, ScriptOp, Source as ScriptSource};
use crate::urlmatch::{can_access_url, extension_file_path};
use serde_json::{json, Value};

/// Call ids of the jobs the declarative rules start: far above the web layer's, so an answer is never mistaken.
const JOB_BASE: u64 = 1 << 62;

impl ExtensionHost {
    /// An extension loads: its declarative rules, its managed policy and whether it is unpacked (debug events).
    pub(super) fn wp6_activate(&mut self, id: &str, fx: &mut Vec<Effect>) {
        let Some(item) = self.registry.get(id).cloned() else { return };
        let raw = item.manifest.raw.clone();
        self.dnr.set_unpacked(id, item.source == Source::Unpacked);
        let bookmarks = self.access_of(id, &raw).permissions.iter().any(|p| p == "bookmarks");
        let changes = self.declarative.load_extension(id, &item.version, &raw, bookmarks);
        self.apply_declarative(changes);
        let (values, notes) = crate::managed::load(&crate::managed::policy_dirs(&self.cfg.data_dir), id, &item.dir, &raw);
        self.storage.set_managed(id, values);
        for n in notes {
            fx.push(Effect::Log(format!("[extensions] {} ({id}): {n}", item.name)));
        }
    }

    /// Re-reads the policy files of every loaded extension (call it when they may have changed).
    pub fn reload_policies(&mut self) -> Vec<Effect> {
        let mut fx = Vec::new();
        let ids: Vec<String> = self.active.iter().cloned().collect();
        for id in ids {
            let Some(item) = self.registry.get(&id).cloned() else { continue };
            let (values, notes) = crate::managed::load(&crate::managed::policy_dirs(&self.cfg.data_dir), &id, &item.dir, &item.manifest.raw);
            self.storage.set_managed(&id, values);
            fx.extend(notes.into_iter().map(|n| Effect::Log(format!("[extensions] {} ({id}): {n}", item.name))));
        }
        self.pump(&mut fx);
        fx
    }

    /// Carries out what the declarative rules decided.
    pub(crate) fn apply_declarative(&mut self, changes: Vec<DcChange>) {
        for c in changes {
            match c {
                DcChange::Show { ext, tab, on } => self.actions.set_shown(&ext, tab, on),
                DcChange::Icon { ext, tab, image_data } => {
                    let images = image_data.as_ref().and_then(|v| png_icons(v).ok()).unwrap_or_default();
                    self.declarative.fx.push(Effect::SetActionIcon(IconUpdate { extension_id: ext, tab_id: Some(tab), images }));
                }
                DcChange::Watch { ext, selectors } => self.out.emit(&ext, "declarativeContent.__watch", vec![json!(selectors)], false, false),
                DcChange::Inject { ext, tab, js, css, all_frames, key } => self.declarative_inject(&ext, tab, &js, &css, all_frames, &key),
            }
        }
    }

    /// `RequestContentScript`: inject the files into the tab, as an isolated world script and a stylesheet.
    fn declarative_inject(&mut self, ext: &str, tab: i64, js: &[String], css: &[String], all_frames: bool, key: &str) {
        let Some(item) = self.registry.get(ext).cloned() else { return };
        let access = self.access_of(ext, &item.manifest.raw);
        let url = self.declarative.url_of(tab).unwrap_or_default();
        if !can_access_url(&access, ext, &url) {
            return;
        }
        let read = |f: &String| extension_file_path(&item.dir, ext, f).and_then(|p| std::fs::read_to_string(p).ok()).map(|code| (f.clone(), code));
        let frames = if all_frames { FrameSelect::All } else { FrameSelect::Ids(vec![0]) };
        let mut ops = Vec::new();
        let styles: Vec<String> = css.iter().filter_map(read).map(|(_, c)| c).collect();
        if !styles.is_empty() {
            ops.push(ScriptOp::InsertCss { css: styles.join("\n"), key: key.to_string() });
        }
        let sources: Vec<ScriptSource> = js.iter().filter_map(read).map(|(name, code)| ScriptSource { name: Some(name), code }).collect();
        if !sources.is_empty() {
            ops.push(ScriptOp::Execute { spec: ExecSpec { world: ExecWorld::Isolated, body: Body::Files(sources), immediate: false, documents: None }, token: key.to_string() });
        }
        for op in ops {
            self.declarative.jobs += 1;
            let call_id = JOB_BASE + self.declarative.jobs;
            let job = ScriptJob { tab_id: tab, extension_id: ext.to_string(), access: access.clone(), frames: frames.clone(), op };
            self.declarative.fx.push(Effect::Scripting { call_id, job: Box::new(job) });
        }
    }

    /// The observer program for the frames of a page, when the extension has rules that look at CSS selectors.
    pub(super) fn declarative_injection(&self, ext: &str, manifest: &Value, phase: Option<RunAt>) -> Option<Injection> {
        if phase.is_some_and(|p| p != RunAt::DocumentIdle) {
            return None;
        }
        let selectors = self.declarative.watched(ext);
        if selectors.is_empty() || !self.access_of(ext, manifest).permissions.iter().any(|p| p == "declarativeContent") {
            return None;
        }
        Some(Injection { extension_id: ext.to_string(), run_at: RunAt::DocumentIdle, css: String::new(), js: DeclarativeContent::observer_js(&selectors) })
    }

    /// A tab shows a page: declarative rules are judged again, requests for host access of the old page end.
    pub(crate) fn wp6_tab_url(&mut self, tab: i64, url: &str) {
        if self.declarative.url_of(tab).is_some_and(|old| old != url) {
            self.actions.tab_navigated(tab);
        }
        let changes = self.declarative.tab_url(tab, url);
        self.apply_declarative(changes);
    }

    pub(crate) fn wp6_tab_gone(&mut self, tab: i64) {
        self.declarative.tab_gone(tab);
    }

    /// Tab events that matter to the declarative rules (the page of a tab changed).
    pub(crate) fn wp6_tab_event(&mut self, ev: &TabEvent) {
        match ev {
            TabEvent::Created(t) => self.wp6_tab_url(t.id, &t.url),
            TabEvent::Updated { tab, change } if change.contains_key("url") => self.wp6_tab_url(tab.id, &tab.url),
            TabEvent::Removed { tab_id, .. } => self.wp6_tab_gone(*tab_id),
            _ => {}
        }
    }

    /// The app says whether the page of a tab is bookmarked (only needed while `bookmarks_wanted`).
    pub fn page_bookmarked(&mut self, tab: i64, on: bool) -> Vec<Effect> {
        let changes = self.declarative.set_bookmarked(tab, on);
        self.apply_declarative(changes);
        self.pumped()
    }

    /// True while a declarative rule looks at the bookmark state of pages.
    pub fn bookmarks_wanted(&self) -> bool {
        self.declarative.wants_bookmarks()
    }

    /// The user answered the toolbar's host access request of an extension for a tab. Allowing grants the patterns that
    /// were asked for (or the origin of the page) to the extension.
    pub fn answer_host_access_request(&mut self, ext: &str, tab: i64, allowed: bool) -> Vec<Effect> {
        let Some(patterns) = self.actions.host_request(ext, tab).cloned() else { return vec![] };
        if allowed {
            let origins = if patterns.is_empty() {
                self.declarative.url_of(tab).and_then(|u| crate::urlmatch::url_as_pattern(&u)).and_then(|p| p.split_once("://").map(|(s, rest)| format!("{s}://{}/*", rest.split('/').next().unwrap_or(""))))
                    .into_iter()
                    .collect()
            } else {
                patterns
            };
            self.grants.grant_origins(ext, origins);
        }
        self.actions.remove_host_request(ext, tab, None);
        self.pumped()
    }

    /// Must this event stay away from content scripts? (`storage.session` changes while it is closed to them.)
    pub fn event_hidden_from_content(&self, ext: &str, name: &str, args: &[Value]) -> bool {
        self.storage.event_hidden_from_content(ext, name, args)
    }

    /// Moves what the models queued into the event queue and the effects: debug matches of DNR, declarative jobs.
    pub(super) fn wp6_pump(&mut self, fx: &mut Vec<Effect>) {
        for (ext, info) in self.dnr.take_debug_events() {
            self.out.emit(&ext, "declarativeNetRequest.onRuleMatchedDebug", vec![info], false, false);
        }
        fx.append(&mut self.declarative.fx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostConfig;

    fn host() -> (tempfile::TempDir, ExtensionHost) {
        let d = tempfile::tempdir().expect("tempdir");
        let h = ExtensionHost::new(HostConfig::new(d.path()));
        (d, h)
    }

    fn unpacked(h: &mut ExtensionHost, manifest: Value, files: &[(&str, &str)]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("manifest.json"), manifest.to_string()).expect("manifest");
        for (name, body) in files {
            std::fs::write(dir.path().join(name), body).expect("file");
        }
        let fx = h.add_unpacked(dir.path()).expect("add");
        let id = fx.iter().find_map(|e| if let Effect::LoadExtension { id, .. } = e { Some(id.clone()) } else { None }).expect("loaded");
        (dir, id)
    }

    #[test]
    fn managed_storage_reads_policy_through_the_manifest_schema_at_load() {
        let (data, mut h) = host();
        let pol = data.path().join("policies").join("managed");
        std::fs::create_dir_all(&pol).unwrap();
        let schema = json!({ "type": "object", "properties": { "url": { "type": "string" } } });
        let m = json!({ "manifest_version": 3, "name": "M", "version": "1", "permissions": ["storage"], "storage": { "managed_schema": "schema.json" } });
        let (_dir, id) = unpacked(&mut h, m, &[("schema.json", &schema.to_string())]);
        // The extension id is only known after the install: write the policy then, and load again.
        std::fs::write(pol.join("p.json"), json!({ "3rdparty": { "extensions": { id.clone(): { "url": "https://x", "other": 1 } } } }).to_string()).unwrap();
        let fx = h.reload_policies();
        assert!(fx.iter().any(|e| matches!(e, Effect::Log(l) if l.contains("unknown property"))));
        assert_eq!(h.storage.get(&id, crate::storage::Area::Managed, &Value::Null), json!({ "url": "https://x" }));
    }

    #[test]
    fn show_action_declared_by_rules_reaches_the_toolbar_state() {
        let (_d, mut h) = host();
        let m = json!({ "manifest_version": 3, "name": "D", "version": "1", "permissions": ["declarativeContent"], "action": {} });
        let (_dir, id) = unpacked(&mut h, m, &[]);
        h.tab_created(1, "https://a.test/");
        h.wp6_tab_url(1, "https://a.test/");
        h.actions.set_enabled(&id, None, false);
        assert!(!h.actions.is_enabled(&id, Some(1)));
        let rules = json!([{ "conditions": [{ "instanceType": "declarativeContent.PageStateMatcher", "pageUrl": { "hostEquals": "a.test" } }], "actions": [{ "instanceType": "declarativeContent.ShowAction" }] }]);
        let manifest = h.registry.get(&id).unwrap().manifest.raw.clone();
        let access = h.access_of(&id, &manifest);
        let (_, changes) = h.declarative.add_rules(&id, &manifest, &access, &rules).unwrap();
        h.apply_declarative(changes);
        assert!(h.actions.is_enabled(&id, Some(1)) && !h.actions.is_enabled(&id, Some(2)));
        assert_eq!(h.actions.snapshot()[&id]["tabs"]["1"]["enabled"], true);
        h.wp6_tab_url(1, "https://b.test/");
        assert!(!h.actions.is_enabled(&id, Some(1)));
    }

    #[test]
    fn the_observer_is_injected_only_for_extensions_with_selector_rules() {
        let (_d, mut h) = host();
        let m = json!({ "manifest_version": 3, "name": "D", "version": "1", "permissions": ["declarativeContent"] });
        let (_dir, id) = unpacked(&mut h, m, &[]);
        let frame = crate::host::Frame { url: "https://a.test/", is_main_frame: true, fallback_url: None };
        assert!(h.injections(&frame, None).is_empty());
        let rules = json!([{ "conditions": [{ "instanceType": "declarativeContent.PageStateMatcher", "css": ["input[type=password]"] }], "actions": [{ "instanceType": "declarativeContent.ShowAction" }] }]);
        let manifest = h.registry.get(&id).unwrap().manifest.raw.clone();
        let access = h.access_of(&id, &manifest);
        let (_, changes) = h.declarative.add_rules(&id, &manifest, &access, &rules).unwrap();
        h.apply_declarative(changes);
        let inj = h.injections(&frame, None);
        assert_eq!(inj.len(), 1);
        assert!(inj[0].js.contains("declarativeContent.__css") && inj[0].js.contains("input[type=password]"));
        assert!(h.injections(&frame, Some(RunAt::DocumentStart)).is_empty());
    }

    #[test]
    fn a_host_access_request_is_listed_for_the_toolbar_and_granting_it_adds_the_origin() {
        let (_d, mut h) = host();
        let m = json!({ "manifest_version": 3, "name": "H", "version": "1", "optional_host_permissions": ["https://*.a.test/*"] });
        let (_dir, id) = unpacked(&mut h, m, &[]);
        h.declarative.tab_url(7, "https://www.a.test/page");
        h.actions.add_host_request(&id, 7, None);
        assert_eq!(h.actions.snapshot()[&id]["tabs"]["7"]["hostAccessRequest"], json!([]));
        h.answer_host_access_request(&id, 7, true);
        assert_eq!(h.grants.origins_of(&id), vec!["https://www.a.test/*".to_string()]);
        assert!(h.actions.host_request(&id, 7).is_none());
    }

    #[test]
    fn request_content_script_makes_a_scripting_job_for_the_tab() {
        let (_d, mut h) = host();
        let m = json!({ "manifest_version": 3, "name": "R", "version": "1", "permissions": ["declarativeContent"], "host_permissions": ["https://a.test/*"] });
        let (_dir, id) = unpacked(&mut h, m, &[("a.js", "window.x = 1"), ("a.css", "body{}")]);
        h.declarative.tab_url(3, "https://a.test/");
        let rule = json!([{ "conditions": [{ "instanceType": "declarativeContent.PageStateMatcher", "pageUrl": { "hostEquals": "a.test" } }], "actions": [{ "instanceType": "declarativeContent.RequestContentScript", "js": ["a.js"], "css": ["a.css"], "allFrames": true }] }]);
        let manifest = h.registry.get(&id).unwrap().manifest.raw.clone();
        let access = h.access_of(&id, &manifest);
        let (_, changes) = h.declarative.add_rules(&id, &manifest, &access, &rule).unwrap();
        h.apply_declarative(changes);
        let fx = h.pumped();
        let jobs: Vec<_> = fx.iter().filter_map(|e| if let Effect::Scripting { call_id, job } = e { Some((*call_id, job.clone())) } else { None }).collect();
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|(id, j)| *id > JOB_BASE && j.tab_id == 3 && j.frames == FrameSelect::All));
        assert!(jobs.iter().any(|(_, j)| matches!(&j.op, ScriptOp::InsertCss { css, .. } if css == "body{}")));
        assert!(jobs.iter().any(|(_, j)| matches!(&j.op, ScriptOp::Execute { spec, .. } if matches!(&spec.body, Body::Files(f) if f[0].code == "window.x = 1"))));
        // An extension without access to the page asks for nothing.
        let (_d2, mut h2) = host();
        let m2 = json!({ "manifest_version": 3, "name": "R", "version": "1", "permissions": ["declarativeContent"] });
        let (_dir2, id2) = unpacked(&mut h2, m2, &[("a.js", "1")]);
        h2.declarative.tab_url(3, "https://a.test/");
        let man2 = h2.registry.get(&id2).unwrap().manifest.raw.clone();
        let acc2 = h2.access_of(&id2, &man2);
        let (_, ch2) = h2.declarative.add_rules(&id2, &man2, &acc2, &rule).unwrap();
        h2.apply_declarative(ch2);
        assert!(h2.pumped().iter().all(|e| !matches!(e, Effect::Scripting { .. })));
    }
}
