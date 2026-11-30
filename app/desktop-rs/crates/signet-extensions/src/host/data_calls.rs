//! `impl ExtensionHost` for the data namespaces: cookies, browsingData, contentSettings, history, bookmarks, topSites,
//! sessions, search and readingList. Child module of `host` (it reads the host's private fields).
//!
//! - contentSettings, readingList, `sessions.getDevices` and `browsingData.settings` are answered here.
//! - Everything that needs the browser's data becomes `Effect::TabAction` with the method name unchanged. The app runs
//!   history, topSites, bookmarks, sessions and search through [`crate::data_exec::exec`]; cookies and browsingData are
//!   asynchronous in CEF, the app drives them with the helpers of `cookies` and `browsing_data`. Their last argument is a
//!   context object `{ ext, now, access: { permissions, origins } }` added by the host.
//! - Events from the browser come back through [`ExtensionHost::data_events`].

use super::*;
use crate::browsing_data;
use crate::common::Emitter;
use crate::content_settings::{self, ContentSettings};
use crate::cookies;
use crate::reading_list::ReadingList;
use crate::urlmatch::can_access_url;

/// State of the data namespaces that lives in the host.
pub(super) struct DataApis {
    content: ContentSettings,
    reading: ReadingList,
}

impl DataApis {
    pub(super) fn new(dir: &Path) -> Self {
        DataApis { content: ContentSettings::load(dir.join("extension-content-settings.json")), reading: ReadingList::load(dir.join("extension-reading-list.json")) }
    }

    pub(super) fn flush(&mut self) {
        self.content.flush();
        self.reading.flush();
    }
}

const COOKIE_METHODS: [&str; 5] = ["get", "getAll", "set", "remove", "getAllCookieStores"];
const HISTORY_METHODS: [&str; 6] = ["search", "getVisits", "addUrl", "deleteUrl", "deleteRange", "deleteAll"];
const BOOKMARK_METHODS: [&str; 11] = ["get", "getChildren", "getRecent", "getTree", "getSubTree", "search", "create", "move", "update", "remove", "removeTree"];
const BROWSING_METHODS: [&str; 16] = [
    "settings", "remove", "removeAppcache", "removeCache", "removeCacheStorage", "removeCookies", "removeDownloads", "removeFileSystems", "removeFormData", "removeHistory", "removeIndexedDB",
    "removeLocalStorage", "removePasswords", "removePluginData", "removeServiceWorkers", "removeWebSQL",
];
const READING_METHODS: [&str; 4] = ["addEntry", "query", "removeEntry", "updateEntry"];

/// Namespaces this module answers to.
pub(super) fn is_data_namespace(ns: &str) -> bool {
    matches!(ns, "cookies" | "browsingData" | "contentSettings" | "history" | "bookmarks" | "topSites" | "sessions" | "search" | "readingList")
}

impl ExtensionHost {
    pub(super) fn register_data_methods(&mut self) {
        let t = &mut self.table;
        for m in COOKIE_METHODS {
            t.register(&["cookies"], &format!("cookies.{m}"));
        }
        for m in BROWSING_METHODS {
            t.register(&["browsingData"], &format!("browsingData.{m}"));
        }
        for (ty, _, _) in content_settings::TYPES {
            for m in ["get", "set", "clear", "getResourceIdentifiers"] {
                t.register(&["contentSettings"], &format!("contentSettings.{ty}.{m}"));
            }
        }
        for m in HISTORY_METHODS {
            t.register(&["history"], &format!("history.{m}"));
        }
        for m in BOOKMARK_METHODS {
            t.register(&["bookmarks"], &format!("bookmarks.{m}"));
        }
        t.register(&["topSites"], "topSites.get");
        for m in ["getRecentlyClosed", "restore", "getDevices"] {
            t.register(&["sessions"], &format!("sessions.{m}"));
        }
        t.register(&["search"], "search.query");
        for m in READING_METHODS {
            t.register(&["readingList"], &format!("readingList.{m}"));
        }
    }

    /// Extensions that are loaded and hold `permission`.
    fn holders_of(&self, permission: &str) -> Vec<String> {
        self.registry
            .enabled()
            .filter(|i| self.active.contains(&i.id) && crate::router::has_permission(&i.manifest.raw, permission, &self.grants.permissions_of(&i.id)))
            .map(|i| i.id.clone())
            .collect()
    }

    /// Answers or forwards a call of the data namespaces. None: the answer comes later through `tab_action_done`.
    pub(super) fn data_call(&mut self, call: &Call, method: &str, args: &[Value], manifest: &Value) -> (Option<CrxResult>, Vec<Effect>) {
        let ext = call.extension_id.as_str();
        let ns = method.split('.').next().unwrap_or("");
        let now = self.now() as f64;
        let mut fx = Vec::new();
        let access = self.access_of(ext, manifest);
        let forward = |this: &mut ExtensionHost, args: Vec<Value>, fx: &mut Vec<Effect>| {
            this.tab_calls.insert(call.id);
            fx.push(Effect::TabAction { call_id: call.id, extension_id: ext.to_string(), method: method.to_string(), args });
        };
        let result = match ns {
            "contentSettings" => {
                let active: HashSet<String> = self.registry.enabled().filter(|i| self.active.contains(&i.id)).map(|i| i.id.clone()).collect();
                finish(self.data.content.call(ext, method, args, &|id| active.contains(id)))
            }
            "readingList" => match self.data.reading.call(method, args, now) {
                Ok(reply) => {
                    for (name, a) in reply.events {
                        self.deliver("readingList", &name, a, &|_, _| true);
                    }
                    finish(Ok(reply.result))
                }
                Err(e) => CrxResult::err(e.0),
            },
            "sessions" if method == "sessions.getDevices" => CrxResult::ok(json!([])),
            "browsingData" if method == "browsingData.settings" => CrxResult::ok(browsing_data::settings()),
            "browsingData" => {
                let plan = match browsing_data::type_of_method(method) {
                    Some(t) => browsing_data::parse(method, args, Some(t)),
                    None => browsing_data::parse(method, args, None),
                };
                match plan {
                    Ok(p) => {
                        forward(self, vec![p.to_json()], &mut fx);
                        return (None, fx);
                    }
                    Err(e) => CrxResult::err(e.0),
                }
            }
            "cookies" => {
                let check = match method {
                    "cookies.get" | "cookies.remove" => cookies::parse_key_details(method, args, &access, ext).map(|_| ()),
                    "cookies.getAll" => cookies::parse_filter(args, &access, ext).map(|_| ()),
                    "cookies.set" => cookies::parse_set(args, &access, ext, now / 1000.0).map(|_| ()),
                    _ => Ok(()),
                };
                match check {
                    Ok(()) => {
                        let mut a = vec![args.first().cloned().unwrap_or(Value::Null)];
                        a.push(json!({ "ext": ext, "now": now, "access": { "permissions": access.permissions, "origins": access.origins } }));
                        forward(self, a, &mut fx);
                        return (None, fx);
                    }
                    Err(e) => CrxResult::err(e.0),
                }
            }
            // history, bookmarks, topSites, sessions, search: the app runs `data_exec::exec`.
            _ => {
                forward(self, args.to_vec(), &mut fx);
                return (None, fx);
            }
        };
        (Some(result), fx)
    }

    /// Sends `name` to the loaded extensions holding the permission of its namespace that `allow` accepts.
    fn deliver(&mut self, permission: &str, name: &str, args: Vec<Value>, allow: &dyn Fn(&ExtensionHost, &str) -> bool) {
        for id in self.holders_of(permission) {
            if allow(self, &id) {
                self.out.emit(&id, name, args.clone(), false, false);
            }
        }
    }

    /// Events the browser observed (or caused through `data_exec`): `history.onVisited`, `bookmarks.onCreated`,
    /// `sessions.onChanged`, `cookies.onChanged`... Delivered to the extensions that hold the namespace's permission;
    /// cookie changes only to those with host access to the cookie.
    pub fn data_events(&mut self, events: Vec<(String, Vec<Value>)>) -> Vec<Effect> {
        for (name, args) in events {
            let ns = name.split('.').next().unwrap_or("").to_string();
            if !is_data_namespace(&ns) {
                continue;
            }
            if ns == "cookies" {
                let url = args.first().and_then(|a| a.get("cookie")).and_then(|c| serde_json::from_value::<cookies::CookieRec>(c.clone()).ok()).map(|c| c.url()).unwrap_or_default();
                self.deliver("cookies", &name, args, &|h, id| {
                    let manifest = h.registry.get(id).map(|i| i.manifest.raw.clone()).unwrap_or(Value::Null);
                    can_access_url(&h.access_of(id, &manifest), id, &url)
                });
            } else {
                self.deliver(&ns, &name, args, &|_, _| true);
            }
        }
        self.pumped()
    }

    /// Does a loaded extension hold `permission` (the app polls the jar, history or bookmarks only when one does)?
    pub fn has_holder(&self, permission: &str) -> bool {
        !self.holders_of(permission).is_empty()
    }

    /// Which extensions can see cookie changes at all (the app polls the jar only when one does).
    pub fn wants_cookie_changes(&self) -> bool {
        !self.holders_of("cookies").is_empty()
    }

    /// The value extensions impose for a content type on a page (None: the browser default holds).
    pub fn content_setting(&self, content_type: &str, primary_url: &str, secondary_url: &str, incognito: bool) -> Option<String> {
        let active: HashSet<String> = self.registry.enabled().filter(|i| self.active.contains(&i.id)).map(|i| i.id.clone()).collect();
        self.data.content.effective(content_type, primary_url, secondary_url, incognito, "", &|id| active.contains(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tabs::{TabHost, TabInfo};

    struct NoTabs;
    impl TabHost for NoTabs {
        fn tab(&self, _: i64) -> Option<TabInfo> {
            None
        }
        fn active_tab(&self, _: Option<i64>) -> Option<TabInfo> {
            None
        }
        fn capture(&self, _: i64, _: &str, _: i64) -> Result<String, String> {
            Err("no".into())
        }
        fn insert_css(&self, _: i64, _: &str, _: &str) -> Result<String, String> {
            Err("no".into())
        }
        fn remove_css(&self, _: i64, _: &str) {}
        fn page_language(&self, _: i64) -> Result<String, String> {
            Err("no".into())
        }
        fn activate_at(&self, _: i64, _: Option<i64>) -> Option<Value> {
            None
        }
        fn read_extension_file(&self, _: &str, _: &str) -> Result<String, String> {
            Err("no".into())
        }
    }

    fn host_with(perms: &[&str], hosts: &[&str]) -> (ExtensionHost, String, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let ext_dir = dir.path().join("ext");
        std::fs::create_dir_all(&ext_dir).expect("mkdir");
        let manifest = json!({ "manifest_version": 3, "name": "T", "version": "1.0", "permissions": perms, "host_permissions": hosts, "background": { "service_worker": "sw.js" } });
        std::fs::write(ext_dir.join("manifest.json"), manifest.to_string()).expect("write");
        std::fs::write(ext_dir.join("sw.js"), "").expect("write");
        let mut h = ExtensionHost::new(HostConfig::new(dir.path().join("data")));
        let fx = h.add_unpacked(&ext_dir).expect("load");
        let id = fx.iter().find_map(|e| if let Effect::LoadExtension { id, .. } = e { Some(id.clone()) } else { None }).unwrap_or_default();
        (h, id, dir)
    }

    fn call(h: &mut ExtensionHost, id: &str, method: &str, args: Value) -> Vec<Effect> {
        h.call(Call { id: 7, extension_id: id.into(), context: ApiContext::unknown(), method: json!(method), args }, &NoTabs)
    }

    fn reply_of(fx: &[Effect]) -> Option<CrxResult> {
        fx.iter().find_map(|e| if let Effect::Reply { result, .. } = e { Some(result.clone()) } else { None })
    }

    #[test]
    fn permissions_gate_every_namespace() {
        let (mut h, id, _d) = host_with(&[], &[]);
        assert!(!id.is_empty());
        for m in ["cookies.getAll", "history.search", "bookmarks.getTree", "topSites.get", "sessions.getRecentlyClosed", "search.query", "browsingData.settings", "readingList.query", "contentSettings.images.get"] {
            let fx = call(&mut h, &id, m, json!([{}]));
            let CrxResult::Err(e) = reply_of(&fx).expect("reply") else { panic!("{m} must be denied") };
            assert!(e.starts_with("Access to extension API denied: the '"), "{m}: {e}");
        }
    }

    #[test]
    fn registered_methods_are_implemented() {
        let (h, _id, _d) = host_with(&[], &[]);
        let m = h.implemented_methods();
        for n in ["cookies.getAllCookieStores", "browsingData.removeIndexedDB", "contentSettings.popups.set", "history.deleteRange", "bookmarks.removeTree", "topSites.get", "sessions.restore", "search.query", "readingList.addEntry"] {
            assert!(m.iter().any(|x| x == n), "{n} missing");
        }
    }

    #[test]
    fn cookies_check_host_permission_before_asking_the_browser() {
        let (mut h, id, _d) = host_with(&["cookies"], &["https://example.com/*"]);
        let fx = call(&mut h, &id, "cookies.get", json!([{ "url": "https://other.org/", "name": "a" }]));
        assert_eq!(reply_of(&fx), Some(CrxResult::err("No host permissions for cookies at url: \"https://other.org/\".")));
        let fx = call(&mut h, &id, "cookies.get", json!([{ "url": "https://example.com/", "name": "a" }]));
        let Some(Effect::TabAction { method, args, .. }) = fx.iter().find(|e| matches!(e, Effect::TabAction { .. })) else { panic!("no tab action") };
        assert_eq!(method, "cookies.get");
        assert_eq!(args[1]["access"]["origins"], json!(["https://example.com/*"]));
        assert_eq!(args[1]["ext"], json!(id));
    }

    #[test]
    fn content_settings_and_reading_list_answer_in_place() {
        let (mut h, id, _d) = host_with(&["contentSettings", "readingList"], &[]);
        let fx = call(&mut h, &id, "contentSettings.popups.set", json!([{ "primaryPattern": "<all_urls>", "setting": "allow" }]));
        assert!(reply_of(&fx).is_some_and(|r| r.is_ok()));
        assert_eq!(h.content_setting("popups", "https://a.com/", "", false), Some("allow".into()));
        let fx = call(&mut h, &id, "readingList.addEntry", json!([{ "url": "https://a.com/", "title": "A", "hasBeenRead": false }]));
        assert!(reply_of(&fx).is_some_and(|r| r.is_ok()));
        assert!(fx.iter().any(|e| matches!(e, Effect::Router(RouterAction::DeliverRunning { name, .. }) if name == "readingList.onEntryAdded")));
        let fx = call(&mut h, &id, "readingList.query", json!([{}]));
        assert_eq!(reply_of(&fx).and_then(|r| if let CrxResult::Ok(Some(v)) = r { Some(v) } else { None }).map(|v| v.as_array().map(|a| a.len())), Some(Some(1)));
    }

    #[test]
    fn data_events_reach_holders_only() {
        let (mut h, id, _d) = host_with(&["history"], &[]);
        let fx = h.data_events(vec![("history.onVisited".into(), vec![json!({ "url": "https://a.com/" })]), ("bookmarks.onCreated".into(), vec![json!("1")])]);
        let names: Vec<_> = fx.iter().filter_map(|e| if let Effect::Router(RouterAction::DeliverRunning { name, extension_id, .. }) = e { Some((extension_id.clone(), name.clone())) } else { None }).collect();
        assert_eq!(names, vec![(id, "history.onVisited".to_string())]);
    }

    #[test]
    fn cookie_changes_need_host_access() {
        let (mut h, _id, _d) = host_with(&["cookies"], &["https://example.com/*"]);
        let cookie = |d: &str| cookies::CookieRec { name: "a".into(), domain: d.into(), path: "/".into(), secure: true, ..Default::default() }.to_chrome();
        let ev = |d: &str| vec![("cookies.onChanged".to_string(), vec![json!({ "removed": false, "cookie": cookie(d), "cause": "explicit" })])];
        assert!(h.data_events(ev("example.com")).iter().any(|e| matches!(e, Effect::Router(_))));
        assert!(!h.data_events(ev("other.org")).iter().any(|e| matches!(e, Effect::Router(_))));
        assert!(h.wants_cookie_changes());
    }
}
