//! `chrome.management`: the list of installed extensions, enabling, disabling and removing them. Signet has no apps
//! (hosted, packaged or bookmark apps), so the app calls answer like Chrome does for an extension that is not an app.

use super::{errors, ApiNamespace, CallCx, Reply};
use crate::common::Emitter;
use crate::host::{Effect, ExtensionHost};
use crate::manifest::Manifest;
use crate::permissions::{describe_manifest, PermissionLine};
use crate::registry::{Installed, Source};
use serde_json::{json, Value};

pub struct Management;

const METHODS: [&str; 12] = [
    "getAll", "get", "getSelf", "getPermissionWarningsById", "getPermissionWarningsByManifest", "setEnabled", "uninstall", "uninstallSelf", "launchApp",
    "createAppShortcut", "setLaunchType", "generateAppForLink",
];

pub fn no_extension(id: &str) -> String {
    format!("Failed to find extension with id {id}")
}

fn not_an_app(id: &str) -> String {
    format!("Extension {id} is not an App.")
}

impl ApiNamespace for Management {
    fn name(&self) -> &'static str {
        "management"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        METHODS.iter().chain(["installReplacementWebApp"].iter()).map(|m| format!("management.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let id_arg = a(0).as_str().unwrap_or("");
        match method {
            "management.getAll" => Reply::json(Value::Array(host.management_all())),
            "management.getSelf" => match host.registry.get(cx.ext) {
                Some(i) => Reply::json(host.management_info(i)),
                None => Reply::json(Value::Null),
            },
            "management.get" => match host.registry.get(id_arg) {
                Some(i) => Reply::json(host.management_info(i)),
                None => Reply::err(no_extension(id_arg)),
            },
            "management.getPermissionWarningsById" => match host.registry.get(id_arg) {
                Some(i) => Reply::json(json!(warnings(&i.manifest))),
                None => Reply::err(no_extension(id_arg)),
            },
            "management.getPermissionWarningsByManifest" => match Manifest::parse(id_arg) {
                Ok(m) => Reply::json(json!(warnings(&m))),
                Err(_) => Reply::err("Failed to parse manifest."),
            },
            "management.setEnabled" => {
                if host.registry.get(id_arg).is_none() {
                    return Reply::err(no_extension(id_arg));
                }
                let on = a(1).as_bool().unwrap_or(true);
                if host.registry.get(id_arg).is_some_and(|i| i.enabled == on) {
                    return Reply::ok();
                }
                fx.extend(host.set_enabled(id_arg, on));
                Reply::ok()
            }
            "management.uninstall" | "management.uninstallSelf" => {
                let (target, options) = if method == "management.uninstallSelf" { (cx.ext, a(0)) } else { (id_arg, a(1)) };
                let Some(item) = host.registry.get(target) else { return Reply::err(no_extension(target)) };
                // Chrome always asks when an extension removes another one; for itself the dialog is optional.
                let ask = target != cx.ext || options.get("showConfirmDialog").and_then(|b| b.as_bool()) == Some(true);
                if ask {
                    fx.push(Effect::UninstallPrompt { call_id: cx.call.id, extension_id: target.to_string(), name: item.name.clone() });
                    return Reply::Later;
                }
                fx.extend(host.remove_extension(target));
                Reply::ok()
            }
            "management.launchApp" | "management.createAppShortcut" | "management.setLaunchType" => match host.registry.get(id_arg) {
                Some(_) => Reply::err(not_an_app(id_arg)),
                None => Reply::err(no_extension(id_arg)),
            },
            "management.generateAppForLink" => {
                let url = id_arg;
                if !(url.starts_with("http://") || url.starts_with("https://")) || url::Url::parse(url).is_err() {
                    return Reply::err("The specified URL is not valid.");
                }
                if a(1).as_str().is_none_or(|t| t.is_empty()) {
                    return Reply::err("The title cannot be empty.");
                }
                Reply::err("Signet does not support apps: use the install as app command of the page menu.")
            }
            "management.installReplacementWebApp" => {
                if cx.manifest.get("replacement_web_app").and_then(|u| u.as_str()).is_none() {
                    return Reply::err("Web app is not a valid replacement web app for this extension.");
                }
                Reply::err("Signet cannot install replacement web apps.")
            }
            _ => Reply::err(errors::not_supported(method)),
        }
    }
}

/// Chrome's warning sentences for what a manifest asks (permissions that show no warning in Chrome are left out).
pub fn warnings(m: &Manifest) -> Vec<String> {
    describe_manifest(&m.raw).iter().filter_map(warning_text).collect()
}

fn warning_text(l: &PermissionLine) -> Option<String> {
    Some(match l {
        PermissionLine::AllSites => "Read and change all your data on all websites".into(),
        PermissionLine::Hosts { hosts, more } => {
            let list = match (hosts.as_slice(), more) {
                ([a], 0) => a.clone(),
                ([a, b], 0) => format!("{a} and {b}"),
                ([a, b, c], 0) => format!("{a}, {b}, and {c}"),
                _ => return Some("Read and change your data on a number of websites".into()),
            };
            format!("Read and change your data on {list}")
        }
        PermissionLine::Known(k) => match *k {
            "tabs" => "Read your browsing history",
            "history" => "Read and change your browsing history on all your signed-in devices",
            "topSites" => "Read a list of your most frequently visited websites",
            "bookmarks" => "Read and change your bookmarks",
            "webRequest" => "Read and change all your data on all websites",
            "declarativeNetRequest" => "Block content on any page",
            "downloads" => "Manage your downloads",
            "clipboardRead" => "Read data you copy and paste",
            "clipboardWrite" => "Modify data you copy and paste",
            "notifications" => "Display notifications",
            "nativeMessaging" => "Communicate with cooperating native applications",
            "geolocation" => "Detect your physical location",
            "management" => "Manage your apps, extensions, and themes",
            "proxy" => "Read and change all your data on all websites",
            "debugger" => "Access the page debugger backend for the tabs",
            "privacy" => "Change your privacy-related settings",
            "desktopCapture" => "Capture content of your screen",
            "pageCapture" => "Read and change all your data on all websites",
            "browsingData" => "Delete your browsing data",
            // `cookies` and `identity` show no sentence of their own in Chrome.
            _ => return None,
        }
        .into(),
        PermissionLine::Unknown(_) => return None,
    })
}

impl ExtensionHost {
    /// `ExtensionInfo` of every installed extension (shared modules are not extensions the caller sees).
    pub(crate) fn management_all(&self) -> Vec<Value> {
        self.registry.list().iter().filter(|i| !Self::is_shared_module(i)).map(|i| self.management_info(i)).collect()
    }

    /// `chrome.management.ExtensionInfo` of an installed extension (store pages, `management.*`).
    pub(crate) fn management_info(&self, i: &Installed) -> Value {
        let m = &i.manifest.raw;
        let id = &i.id;
        let access = self.access_of(id, m);
        let text = |k: &str| m.get(k).and_then(|v| v.as_str());
        let file = |p: &str| format!("chrome-extension://{id}/{}", p.trim_start_matches('/'));
        let options = i.manifest.options_page.clone().or_else(|| m.get("options_ui").and_then(|o| o.get("page")).and_then(|p| p.as_str()).map(String::from));
        let mut icons = i.manifest.icons.clone();
        icons.sort_by_key(|(size, _)| *size);
        let store = i.source == Source::Store;
        let mut info = json!({
            "id": id,
            "name": i.name,
            "shortName": text("short_name").unwrap_or(&i.name),
            "description": i.manifest.description,
            "version": i.version,
            "mayDisable": true,
            "enabled": i.enabled,
            "isApp": false,
            "type": if m.get("theme").is_some() { "theme" } else { "extension" },
            "installType": if i.source == Source::Unpacked { "development" } else { "normal" },
            "offlineEnabled": m.get("offline_enabled").and_then(|b| b.as_bool()).unwrap_or(false),
            "optionsUrl": options.as_deref().map(file).unwrap_or_default(),
            "permissions": access.permissions,
            "hostPermissions": access.origins,
        });
        let o = info.as_object_mut().expect("object");
        if !i.enabled {
            o.insert("disabledReason".into(), json!("unknown"));
        }
        if let Some(v) = &i.manifest.version_name {
            o.insert("versionName".into(), json!(v));
        }
        if !icons.is_empty() {
            o.insert("icons".into(), icons.iter().map(|(size, p)| json!({ "size": size, "url": file(p) })).collect());
        }
        match (text("homepage_url"), store) {
            (Some(h), _) => o.insert("homepageUrl".into(), json!(h)),
            (None, true) => o.insert("homepageUrl".into(), json!(format!("https://chrome.google.com/webstore/detail/{id}"))),
            _ => None,
        };
        match (text("update_url"), store) {
            (Some(u), _) => o.insert("updateUrl".into(), json!(u)),
            (None, true) => o.insert("updateUrl".into(), json!("https://clients2.google.com/service/update2/crx")),
            _ => None,
        };
        info
    }

    pub(crate) fn management_installed(&mut self, id: &str) {
        if let Some(i) = self.registry.get(id) {
            let info = self.management_info(i);
            self.management_event("management.onInstalled", vec![info]);
        }
    }

    /// `management.onInstalled`, `onUninstalled`, `onEnabled`, `onDisabled` for every extension that holds `management`.
    pub(crate) fn management_event(&mut self, name: &str, args: Vec<Value>) {
        for holder in self.out.extensions_with("management") {
            self.out.emit(&holder, name, args.clone(), true, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostConfig;
    use crate::registry::Source;

    fn host_with(manifest: Value, source: Source) -> (tempfile::TempDir, ExtensionHost, String) {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let m = Manifest::from_value(manifest).expect("manifest");
        let id = "a".repeat(32);
        let item = Installed { id: id.clone(), version: m.version.clone(), name: m.name.clone(), dir: d.path().to_path_buf(), source, enabled: true, installed_at: 0, manifest: m };
        h.registry.add(item, 1);
        (d, h, id)
    }

    fn base() -> Value {
        json!({
            "manifest_version": 3, "name": "Demo", "version": "1.2.3", "version_name": "1.2 beta", "description": "d",
            "permissions": ["storage", "tabs"], "host_permissions": ["https://a.test/*"],
            "icons": { "48": "i48.png", "16": "i16.png" }, "options_page": "opts.html", "homepage_url": "https://demo.test"
        })
    }

    #[test]
    fn info_is_complete() {
        let (_d, h, id) = host_with(base(), Source::Unpacked);
        let info = h.management_info(h.registry.get(&id).expect("item"));
        assert_eq!(info["installType"], "development");
        assert_eq!(info["versionName"], "1.2 beta");
        assert_eq!(info["optionsUrl"], format!("chrome-extension://{id}/opts.html"));
        assert_eq!(info["icons"][0], json!({ "size": 16, "url": format!("chrome-extension://{id}/i16.png") }));
        assert_eq!(info["hostPermissions"], json!(["https://a.test/*"]));
        assert!(info["permissions"].as_array().expect("array").iter().any(|p| p == "tabs"));
        assert_eq!(info["homepageUrl"], "https://demo.test");
        assert!(info.get("disabledReason").is_none() && info["mayDisable"] == true && info["type"] == "extension");
    }

    #[test]
    fn store_extensions_get_store_urls_and_disabled_ones_a_reason() {
        let mut m = base();
        m.as_object_mut().expect("object").remove("homepage_url");
        let (_d, mut h, id) = host_with(m, Source::Store);
        h.registry.set_enabled(&id, false);
        let info = h.management_info(h.registry.get(&id).expect("item"));
        assert_eq!(info["installType"], "normal");
        assert_eq!(info["homepageUrl"], format!("https://chrome.google.com/webstore/detail/{id}"));
        assert!(info["updateUrl"].as_str().expect("url").contains("update2/crx"));
        assert_eq!(info["disabledReason"], "unknown");
        assert_eq!(info["enabled"], false);
    }

    #[test]
    fn a_theme_is_typed_as_one() {
        let (_d, h, id) = host_with(json!({ "manifest_version": 3, "name": "T", "version": "1", "theme": {} }), Source::Store);
        assert_eq!(h.management_info(h.registry.get(&id).expect("item"))["type"], "theme");
    }

    #[test]
    fn warnings_use_chromes_sentences() {
        let m = Manifest::from_value(base()).expect("manifest");
        let w = warnings(&m);
        assert_eq!(w, vec!["Read and change your data on a.test".to_string(), "Read your browsing history".to_string()]);
        let all = Manifest::from_value(json!({ "manifest_version": 3, "name": "x", "version": "1", "host_permissions": ["<all_urls>"], "permissions": ["management", "storage"] })).expect("manifest");
        assert_eq!(warnings(&all), vec!["Read and change all your data on all websites", "Manage your apps, extensions, and themes"]);
    }

    #[test]
    fn host_lists_with_commas_and_a_number_of_websites() {
        let hosts = |h: &[&str], more| warning_text(&PermissionLine::Hosts { hosts: h.iter().map(|s| s.to_string()).collect(), more });
        assert_eq!(hosts(&["a.com", "b.com"], 0).as_deref(), Some("Read and change your data on a.com and b.com"));
        assert_eq!(hosts(&["a.com", "b.com", "c.com"], 0).as_deref(), Some("Read and change your data on a.com, b.com, and c.com"));
        assert_eq!(hosts(&["a.com", "b.com", "c.com"], 2).as_deref(), Some("Read and change your data on a number of websites"));
    }

    #[test]
    fn error_texts() {
        assert_eq!(no_extension("x"), "Failed to find extension with id x");
        assert_eq!(not_an_app("x"), "Extension x is not an App.");
    }

    // ---- through the dispatcher ----

    use crate::common::{ApiContext, ContextKind, CrxResult};
    use crate::host::Call;
    use crate::router::RouterAction;
    use crate::tabs::{TabHost, TabInfo};
    use std::path::Path;

    struct NoTabs;
    impl TabHost for NoTabs {
        fn tab(&self, _: i64) -> Option<TabInfo> {
            None
        }
        fn active_tab(&self, _: Option<i64>) -> Option<TabInfo> {
            None
        }
        fn all_tab_ids(&self) -> Vec<i64> {
            vec![]
        }
        fn insert_css(&self, _: i64, _: &str, _: &str) -> Result<String, String> {
            Ok("k".into())
        }
        fn remove_css(&self, _: i64, _: &str) {}
        fn activate_at(&self, _: i64, _: Option<i64>) -> Option<Value> {
            None
        }
        fn read_extension_file(&self, _: &str, _: &str) -> Result<String, String> {
            Err("no".into())
        }
    }

    fn unpacked(h: &mut ExtensionHost, root: &Path, folder: &str, extra: Value) -> (String, Vec<Effect>) {
        let dir = root.join(folder);
        std::fs::create_dir_all(&dir).expect("dir");
        let mut m = json!({ "manifest_version": 3, "name": folder, "version": "1.0" });
        for (k, v) in extra.as_object().expect("object") {
            m[k] = v.clone();
        }
        std::fs::write(dir.join("manifest.json"), m.to_string()).expect("manifest");
        let fx = h.add_unpacked(&dir).expect("add");
        (crate::id::id_from_path(&dir), fx)
    }

    fn call(h: &mut ExtensionHost, ext: &str, method: &str, args: Value) -> (Result<Option<Value>, String>, Vec<Effect>) {
        let c = Call { id: 9, extension_id: ext.into(), context: ApiContext::new(ContextKind::Worker, "w", ""), method: json!(method), args };
        let fx = h.call(c, &NoTabs);
        let r = fx.iter().find_map(|e| match e {
            Effect::Reply { call_id: 9, result } => Some(match result {
                CrxResult::Ok(v) => Ok(v.clone()),
                other => Err(other.to_json().to_string()),
            }),
            _ => None,
        });
        (r.unwrap_or(Ok(None)), fx)
    }

    fn event(fx: &[Effect], name: &str) -> Option<Vec<Value>> {
        fx.iter().find_map(|e| if let Effect::Router(RouterAction::DeliverRunning { name: n, args, .. }) = e { (n == name).then(|| args.clone()) } else { None })
    }

    #[test]
    fn get_all_get_and_get_self_through_the_gate() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let (a, _) = unpacked(&mut h, d.path(), "a", json!({ "permissions": ["management"] }));
        let (b, _) = unpacked(&mut h, d.path(), "b", json!({}));
        let (all, _) = call(&mut h, &a, "management.getAll", json!([]));
        assert_eq!(all.expect("ok").expect("value").as_array().expect("array").len(), 2);
        let (got, _) = call(&mut h, &a, "management.get", json!([b]));
        assert_eq!(got.expect("ok").expect("value")["name"], "b");
        let (missing, _) = call(&mut h, &a, "management.get", json!(["z".repeat(32)]));
        assert!(missing.expect_err("error").contains("Failed to find extension with id"));
        // getSelf needs no permission, getAll does
        let (me, _) = call(&mut h, &b, "management.getSelf", json!([]));
        assert_eq!(me.expect("ok").expect("value")["id"], json!(b));
        let (denied, _) = call(&mut h, &b, "management.getAll", json!([]));
        assert!(denied.expect_err("denied").contains("'management' permission"));
    }

    #[test]
    fn enabling_disabling_and_uninstalling_raise_the_events() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let (a, _) = unpacked(&mut h, d.path(), "a", json!({ "permissions": ["management"] }));
        let (b, fx) = unpacked(&mut h, d.path(), "b", json!({}));
        assert_eq!(event(&fx, "management.onInstalled").expect("installed event")[0]["id"], json!(b));
        let (r, fx) = call(&mut h, &a, "management.setEnabled", json!([b, false]));
        assert!(r.is_ok());
        assert_eq!(event(&fx, "management.onDisabled").expect("disabled")[0]["enabled"], false);
        let (_, fx) = call(&mut h, &a, "management.setEnabled", json!([b, true]));
        assert_eq!(event(&fx, "management.onEnabled").expect("enabled")[0]["enabled"], true);
        // Removing another extension needs the user: a prompt, and the call waits.
        let (r, fx) = call(&mut h, &a, "management.uninstall", json!([b]));
        assert!(r.is_ok() && fx.iter().any(|e| matches!(e, Effect::UninstallPrompt { extension_id, .. } if *extension_id == b)));
        assert!(h.registry.get(&b).is_some());
        let fx = h.store_uninstall_done(9, &b, true);
        assert_eq!(event(&fx, "management.onUninstalled"), Some(vec![json!(b)]));
        assert!(h.registry.get(&b).is_none());
        let (_, fx) = call(&mut h, &a, "management.uninstall", json!([b, {}]));
        assert!(fx.iter().any(|e| matches!(e, Effect::Reply { result, .. } if result.to_json().to_string().contains("Failed to find"))));
    }

    #[test]
    fn uninstall_self_needs_no_dialog_unless_asked() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let (a, _) = unpacked(&mut h, d.path(), "a", json!({}));
        let (_, fx) = call(&mut h, &a, "management.uninstallSelf", json!([{ "showConfirmDialog": true }]));
        assert!(fx.iter().any(|e| matches!(e, Effect::UninstallPrompt { .. })));
        assert!(h.registry.get(&a).is_some());
        let (r, _) = call(&mut h, &a, "management.uninstallSelf", json!([]));
        assert!(r.is_ok());
        assert!(h.registry.get(&a).is_none());
    }

    #[test]
    fn app_calls_answer_like_chrome_for_an_extension() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let (a, _) = unpacked(&mut h, d.path(), "a", json!({ "permissions": ["management"] }));
        for m in ["launchApp", "createAppShortcut"] {
            let (r, _) = call(&mut h, &a, &format!("management.{m}"), json!([a]));
            assert!(r.expect_err("error").contains(&format!("Extension {a} is not an App.")), "{m}");
        }
        let (r, _) = call(&mut h, &a, "management.setLaunchType", json!([a, "OPEN_AS_WINDOW"]));
        assert!(r.expect_err("error").contains("is not an App"));
        let (r, _) = call(&mut h, &a, "management.generateAppForLink", json!(["notaurl", "T"]));
        assert!(r.expect_err("error").contains("URL is not valid"));
        let (r, _) = call(&mut h, &a, "management.getPermissionWarningsByManifest", json!(["{ nope"]));
        assert!(r.expect_err("error").contains("parse manifest"));
        let (r, _) = call(&mut h, &a, "management.getPermissionWarningsByManifest", json!([r#"{"manifest_version":3,"name":"x","version":"1","permissions":["history"]}"#]));
        assert!(r.expect("ok").expect("value")[0].as_str().expect("text").contains("browsing history"));
    }
}
