//! `externally_connectable` for web pages: a page whose address matches an extension's `matches` can send it messages
//! (`chrome.runtime.sendMessage(extensionId, ...)`, `connect`), answered by its `onMessageExternal` and
//! `onConnectExternal`. The page gets only those two functions; every call is checked here against the address of the
//! frame the browser saw, never against what the page says.

use super::{Effect, ExtensionHost};
use crate::api::errors;
use crate::common::CrxResult;
use crate::messaging::{Kind, MsgContext, Target};
use crate::tabs::TabHost;
use crate::urlmatch::MatchPattern;
use serde_json::{json, Value};

/// The page script (the bridge, then `chrome.runtime.sendMessage` and `connect`).
pub const WEB_PAGE_JS: &str = include_str!("../../assets/web-page-runtime.js");

/// Second level domains that are really public suffixes: `*.co.uk` would name every British site.
const SHARED_SUFFIXES: [&str; 14] = ["co.uk", "org.uk", "ac.uk", "com.au", "net.au", "co.jp", "co.nz", "co.in", "co.za", "com.br", "com.cn", "com.mx", "com.tr", "co.kr"];

/// Chrome refuses patterns that cover whole top level domains: the host needs a registrable domain, and only the
/// schemes `http` and `https` (or `*`) are allowed. `<all_urls>` is never accepted.
pub fn pattern_allowed(pattern: &str) -> bool {
    if pattern == "<all_urls>" || MatchPattern::parse(pattern).is_none() {
        return false;
    }
    let Some((scheme, rest)) = pattern.split_once("://") else { return false };
    if !matches!(scheme, "http" | "https" | "*") {
        return false;
    }
    let host = rest.split('/').next().unwrap_or("").split(':').next().unwrap_or("");
    let host = host.trim_start_matches("*.").to_ascii_lowercase();
    !host.is_empty() && !host.contains('*') && host.contains('.') && !SHARED_SUFFIXES.contains(&host.as_str())
}

/// May a page at `url` talk to the extension of `manifest`?
pub fn page_may_connect(manifest: &Value, url: &str) -> bool {
    manifest
        .get("externally_connectable")
        .and_then(|e| e.get("matches"))
        .and_then(|m| m.as_array())
        .is_some_and(|list| list.iter().filter_map(|p| p.as_str()).filter(|p| pattern_allowed(p)).filter_map(MatchPattern::parse).any(|p| p.matches(url)))
}

/// The frame of a web page that talks to extensions.
pub struct WebPageCtx {
    /// Unique while the frame lives; the app picks it and uses it to route events back (it starts with `web:`).
    pub id: String,
    pub url: String,
    pub tab_id: Option<i64>,
    pub frame_id: i64,
}

impl ExtensionHost {
    /// Enabled, loaded extensions a page at `url` may connect to.
    pub fn external_targets_for_url(&self, url: &str) -> Vec<String> {
        self.registry.enabled().filter(|i| self.active.contains(&i.id) && page_may_connect(&i.manifest.raw, url)).map(|i| i.id.clone()).collect()
    }

    /// The script to give a web page at `url`, if some extension lets it connect. `None` otherwise: the page sees no `chrome.runtime`.
    pub fn web_page_script(&self, url: &str) -> Option<String> {
        if !matches!(url.split(':').next(), Some("http" | "https")) || self.external_targets_for_url(url).is_empty() {
            return None;
        }
        Some(format!("{}\n;\n{}", crate::assets::BRIDGE_JS, WEB_PAGE_JS))
    }

    /// A call from a web page: only `sendMessage` and `connect` to an extension that lets this page in, and the port calls
    /// that follow. The reply for `call_id` comes as an effect (now, or when the extension answered).
    pub fn web_page_call(&mut self, call_id: u64, page: &WebPageCtx, method: &str, args: &[Value], tabs: &dyn TabHost) -> Vec<Effect> {
        let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let fail = |e: &str| vec![Effect::Reply { call_id, result: CrxResult::err(e) }];
        let mut fx = Vec::new();
        match method {
            "runtime.sendMessage" | "runtime.connect" => {
                let Some(target) = a(0).as_str().filter(|t| self.page_allowed_for(t, &page.url)) else { return fail(errors::RECEIVER_MISSING) };
                self.open_web_page_context(page);
                if method == "runtime.sendMessage" {
                    let d = self.messaging.send(&page.id, call_id, a(1).clone(), Target::External(target.to_string()));
                    self.deliver_with_tabs(d, tabs, &mut fx);
                } else {
                    let name = a(1).get("name").and_then(|n| n.as_str()).unwrap_or("");
                    match self.messaging.connect(&page.id, name, Target::External(target.to_string())) {
                        Ok((port, d)) => {
                            self.deliver_with_tabs(d, tabs, &mut fx);
                            fx.push(Effect::Reply { call_id, result: CrxResult::ok(json!(port)) });
                        }
                        Err(e) => return fail(&e),
                    }
                }
            }
            "runtime.__portPost" | "runtime.__portClose" => {
                let port = a(0).as_u64().unwrap_or(0);
                let d = if method == "runtime.__portPost" { self.messaging.post(&page.id, port, a(1).clone()) } else { self.messaging.close_port(port, &page.id) };
                self.deliveries(d, &mut fx);
                fx.push(Effect::Reply { call_id, result: CrxResult::Ok(None) });
            }
            _ => return fail(&errors::not_available(method)),
        }
        self.pump(&mut fx);
        fx
    }

    fn page_allowed_for(&self, target: &str, url: &str) -> bool {
        self.registry.get(target).is_some_and(|i| i.enabled && self.active.contains(&i.id) && page_may_connect(&i.manifest.raw, url))
    }

    fn open_web_page_context(&mut self, page: &WebPageCtx) {
        if self.messaging.context(&page.id).is_none_or(|c| c.url != page.url) {
            self.messaging.open_context(MsgContext { id: page.id.clone(), kind: Kind::WebPage, extension_id: String::new(), tab_id: page.tab_id, frame_id: page.frame_id, url: page.url.clone() });
        }
    }

    /// The frame (or its tab) went away: its pending messages and ports end.
    pub fn web_page_closed(&mut self, context_id: &str) -> Vec<Effect> {
        let mut fx = Vec::new();
        let d = self.messaging.close_context(context_id);
        self.deliveries(d, &mut fx);
        fx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostConfig;
    use crate::messaging::Delivery;

    #[test]
    fn broad_patterns_are_refused() {
        for ok in ["https://example.com/*", "*://*.example.com/*", "http://app.example.org/path/*", "https://*.example.co.uk/*"] {
            assert!(pattern_allowed(ok), "{ok}");
        }
        for bad in ["<all_urls>", "*://*/*", "https://*/*", "*://*.com/*", "https://com/*", "*://*.co.uk/*", "file:///*", "ftp://example.com/*", "chrome-extension://x/*", "nonsense"] {
            assert!(!pattern_allowed(bad), "{bad}");
        }
    }

    #[test]
    fn a_page_matches_only_what_the_extension_declared() {
        let m = json!({ "externally_connectable": { "matches": ["https://*.example.com/*", "*://*/*"] } });
        assert!(page_may_connect(&m, "https://app.example.com/login"));
        assert!(page_may_connect(&m, "https://example.com/"));
        assert!(!page_may_connect(&m, "https://evil.test/"), "the too broad pattern is ignored");
        assert!(!page_may_connect(&json!({}), "https://app.example.com/"));
        assert!(!page_may_connect(&json!({ "externally_connectable": { "ids": ["*"] } }), "https://app.example.com/"));
    }

    fn setup(connectable: Value) -> (tempfile::TempDir, ExtensionHost, String) {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let dir = d.path().join("ext");
        std::fs::create_dir_all(&dir).expect("dir");
        let m = json!({ "manifest_version": 3, "name": "E", "version": "1.0", "externally_connectable": connectable });
        std::fs::write(dir.join("manifest.json"), m.to_string()).expect("manifest");
        h.add_unpacked(&dir).expect("add");
        let id = crate::id::id_from_path(&dir);
        h.messaging.open_context(MsgContext { id: "worker".into(), kind: Kind::Worker, extension_id: id.clone(), tab_id: None, frame_id: 0, url: format!("chrome-extension://{id}/sw.js") });
        (d, h, id)
    }

    struct NoTabs;
    impl TabHost for NoTabs {
        fn tab(&self, id: i64) -> Option<crate::tabs::TabInfo> {
            (id == 4).then(|| crate::tabs::TabInfo { id: 4, window_id: 1, url: "https://app.example.com/".into(), ..Default::default() })
        }
        fn active_tab(&self, _: Option<i64>) -> Option<crate::tabs::TabInfo> {
            None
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

    fn page() -> WebPageCtx {
        WebPageCtx { id: "web:1:0".into(), url: "https://app.example.com/login".into(), tab_id: Some(4), frame_id: 0 }
    }

    #[test]
    fn the_page_script_goes_only_to_pages_an_extension_accepts() {
        let (_d, h, id) = setup(json!({ "matches": ["https://*.example.com/*"] }));
        assert!(h.web_page_script("https://app.example.com/").is_some_and(|s| s.contains("called from a webpage")));
        assert!(h.web_page_script("https://other.test/").is_none());
        assert!(h.web_page_script("file:///tmp/a.html").is_none());
        assert_eq!(h.external_targets_for_url("https://app.example.com/"), vec![id]);
    }

    #[test]
    fn a_message_reaches_on_message_external_with_a_web_sender_and_the_answer_comes_back() {
        let (_d, mut h, id) = setup(json!({ "matches": ["https://*.example.com/*"] }));
        let fx = h.web_page_call(11, &page(), "runtime.sendMessage", &[json!(id), json!({ "hi": 1 }), Value::Null], &NoTabs);
        let Some(Effect::ToContext { context_id, name, args }) = fx.iter().find(|e| matches!(e, Effect::ToContext { .. })) else { panic!("not delivered: {fx:?}") };
        assert_eq!((context_id.as_str(), name.as_str()), ("worker", "runtime.onMessageExternal"));
        assert_eq!(args[0], json!({ "hi": 1 }));
        let sender = &args[1];
        assert!(sender.get("id").is_none(), "a web page has no extension id");
        assert_eq!(sender["url"], "https://app.example.com/login");
        assert_eq!(sender["origin"], "https://app.example.com");
        assert_eq!(sender["tab"]["id"], 4);
        assert_eq!(sender["frameId"], 0);
        assert!(sender.get("tabId").is_none(), "tabId is not part of MessageSender");
        let token = args[2].as_u64().expect("token");
        let d = h.messaging.reply("worker", token, true, true, json!("pong"));
        assert_eq!(d, vec![Delivery::Reply { call_id: 11, result: Ok(json!("pong")) }]);
    }

    #[test]
    fn pages_and_extensions_that_do_not_match_get_the_receiving_end_error() {
        let (_d, mut h, id) = setup(json!({ "matches": ["https://*.example.com/*"] }));
        let elsewhere = WebPageCtx { url: "https://evil.test/".into(), ..page() };
        for (ctx, target) in [(&elsewhere, id.clone()), (&page(), "z".repeat(32)), (&page(), "not an id".into())] {
            let fx = h.web_page_call(1, ctx, "runtime.sendMessage", &[json!(target), json!(1), Value::Null], &NoTabs);
            assert_eq!(fx, vec![Effect::Reply { call_id: 1, result: CrxResult::err(crate::messaging::NO_RECEIVER) }]);
        }
        // Nothing else of the API is reachable from a page.
        let fx = h.web_page_call(2, &page(), "tabs.query", &[json!({})], &NoTabs);
        assert!(matches!(&fx[0], Effect::Reply { result: CrxResult::Err(m), .. } if m.contains("not available")));
    }

    #[test]
    fn a_page_port_is_accepted_relayed_and_closed() {
        let (_d, mut h, id) = setup(json!({ "matches": ["https://*.example.com/*"] }));
        let fx = h.web_page_call(5, &page(), "runtime.connect", &[json!(id), json!({ "name": "chat" })], &NoTabs);
        let Some(Effect::ToContext { name, args, .. }) = fx.iter().find(|e| matches!(e, Effect::ToContext { .. })) else { panic!("no connect") };
        assert_eq!(name, "runtime.onConnectExternal");
        assert_eq!(args[0]["name"], "chat");
        let port = args[0]["portId"].as_u64().expect("port");
        assert!(fx.contains(&Effect::Reply { call_id: 5, result: CrxResult::ok(json!(port)) }));
        h.messaging.accept_port("worker", port);
        let fx = h.web_page_call(6, &page(), "runtime.__portPost", &[json!(port), json!("up")], &NoTabs);
        assert!(fx.contains(&Effect::ToContext { context_id: "worker".into(), name: format!("port.onMessage:{port}"), args: vec![json!("up")] }));
        let fx = h.web_page_closed("web:1:0");
        assert!(fx.iter().any(|e| matches!(e, Effect::ToContext { context_id, name, .. } if context_id == "worker" && name.starts_with("port.onDisconnect"))));
    }
}
