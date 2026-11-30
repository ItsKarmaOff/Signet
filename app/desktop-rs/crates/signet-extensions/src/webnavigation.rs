//! `chrome.webNavigation`: frame tracking, `UrlFilter` event filters, every event, `getFrame` and `getAllFrames`.
//!
//! The web layer reports what happens to frames; the model keeps the frame tree of each tab and sends the events to the
//! listeners whose filter matches. Without a listener nothing is built or sent.

use crate::common::{ApiError, ApiResult, Emitter};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use url::Url;

pub const ADD_LISTENER: &str = "webNavigation.__addListener";
pub const REMOVE_LISTENER: &str = "webNavigation.__removeListener";

pub const EVENTS: [&str; 9] = [
    "onBeforeNavigate", "onCommitted", "onDOMContentLoaded", "onCompleted", "onErrorOccurred", "onCreatedNavigationTarget",
    "onReferenceFragmentUpdated", "onTabReplaced", "onHistoryStateUpdated",
];

/// Chrome's `transitionType` and `transitionQualifiers` for a page transition value (`ui::PageTransition`).
pub fn transition_from_cef(raw: u32, sub_frame: bool) -> (String, Vec<String>) {
    let core = match raw & 0xFF {
        0 => "link",
        1 => "typed",
        2 => "auto_bookmark",
        3 => "auto_subframe",
        4 => "manual_subframe",
        5 => "generated",
        6 => "auto_toplevel",
        7 => "form_submit",
        8 => "reload",
        9 => "keyword",
        10 => "keyword_generated",
        _ => "link",
    };
    let core = if sub_frame && core == "link" { "manual_subframe" } else { core };
    let mut q = vec![];
    for (bit, name) in [(0x4000_0000u32, "client_redirect"), (0x8000_0000, "server_redirect"), (0x0100_0000, "forward_back"), (0x0200_0000, "from_address_bar")] {
        if raw & bit != 0 {
            q.push(name.to_string());
        }
    }
    (core.to_string(), q)
}

/// One entry of the `url` filter list.
#[derive(Debug, Clone, Default)]
pub struct UrlFilter {
    spec: Map<String, Value>,
    url_matches: Option<Regex>,
    origin_and_path_matches: Option<Regex>,
}

const STRING_KEYS: [&str; 15] = [
    "hostContains", "hostEquals", "hostPrefix", "hostSuffix", "pathContains", "pathEquals", "pathPrefix", "pathSuffix",
    "queryContains", "queryEquals", "queryPrefix", "querySuffix", "urlContains", "urlEquals", "urlPrefix",
];

impl UrlFilter {
    pub fn parse(v: &Value) -> ApiResult<UrlFilter> {
        let Some(o) = v.as_object() else { return Err(ApiError::new("Invalid value for argument 2. Property 'url': Expected an array of objects.")) };
        let mut f = UrlFilter { spec: o.clone(), ..Default::default() };
        let bad = |k: &str| ApiError::new(format!("Invalid value for argument 2. Property 'url': Property '{k}': Invalid value."));
        for (k, val) in o {
            match k.as_str() {
                "urlMatches" | "originAndPathMatches" => {
                    let re = val.as_str().and_then(|s| Regex::new(s).ok()).ok_or_else(|| bad(k))?;
                    if k == "urlMatches" { f.url_matches = Some(re) } else { f.origin_and_path_matches = Some(re) }
                }
                "schemes" => {
                    if !val.as_array().is_some_and(|a| a.iter().all(|s| s.is_string())) {
                        return Err(bad(k));
                    }
                }
                "ports" => {
                    let ok = val.as_array().is_some_and(|a| a.iter().all(|p| p.is_u64() || p.as_array().is_some_and(|r| r.len() == 2 && r.iter().all(|n| n.is_u64()))));
                    if !ok {
                        return Err(bad(k));
                    }
                }
                "urlSuffix" => {
                    if !val.is_string() {
                        return Err(bad(k));
                    }
                }
                k if STRING_KEYS.contains(&k) => {
                    if !val.is_string() {
                        return Err(bad(k));
                    }
                }
                other => return Err(ApiError::new(format!("Invalid value for argument 2. Property 'url': Unexpected property: '{other}'."))),
            }
        }
        Ok(f)
    }

    pub fn matches(&self, raw: &str) -> bool {
        let Ok(u) = Url::parse(raw) else { return false };
        let s = |k: &str| self.spec.get(k).and_then(|v| v.as_str());
        let host = u.host_str().unwrap_or("");
        let path = u.path();
        let query = u.query().unwrap_or("");
        let checks: [(&str, &str, fn(&str, &str) -> bool); 15] = [
            ("hostContains", host, |a, b| a.contains(b)),
            ("hostEquals", host, |a, b| a == b),
            ("hostPrefix", host, |a, b| a.starts_with(b)),
            ("hostSuffix", host, |a, b| a.ends_with(b)),
            ("pathContains", path, |a, b| a.contains(b)),
            ("pathEquals", path, |a, b| a == b),
            ("pathPrefix", path, |a, b| a.starts_with(b)),
            ("pathSuffix", path, |a, b| a.ends_with(b)),
            ("queryContains", query, |a, b| a.contains(b)),
            ("queryEquals", query, |a, b| a == b),
            ("queryPrefix", query, |a, b| a.starts_with(b)),
            ("querySuffix", query, |a, b| a.ends_with(b)),
            ("urlContains", raw, |a, b| a.contains(b)),
            ("urlEquals", raw, |a, b| a == b),
            ("urlPrefix", raw, |a, b| a.starts_with(b)),
        ];
        for (k, subject, f) in checks {
            if let Some(want) = s(k) {
                if !f(subject, want) {
                    return false;
                }
            }
        }
        if s("urlSuffix").is_some_and(|w| !raw.ends_with(w)) {
            return false;
        }
        if self.url_matches.as_ref().is_some_and(|re| !re.is_match(raw)) {
            return false;
        }
        if let Some(re) = &self.origin_and_path_matches {
            let mut base = u.clone();
            base.set_query(None);
            base.set_fragment(None);
            if !re.is_match(base.as_str()) {
                return false;
            }
        }
        if let Some(list) = self.spec.get("schemes").and_then(|v| v.as_array()) {
            if !list.iter().any(|x| x.as_str() == Some(u.scheme())) {
                return false;
            }
        }
        if let Some(list) = self.spec.get("ports").and_then(|v| v.as_array()) {
            let port = u.port_or_known_default().map(u64::from).unwrap_or(0);
            let hit = list.iter().any(|p| match p.as_array() {
                Some(r) => r[0].as_u64().zip(r[1].as_u64()).is_some_and(|(a, b)| a <= port && port <= b),
                None => p.as_u64() == Some(port),
            });
            if !hit {
                return false;
            }
        }
        true
    }
}

struct Listener {
    ext: String,
    ctx: String,
    id: String,
    event: String,
    filters: Vec<UrlFilter>,
}

#[derive(Debug, Clone)]
pub struct FrameState {
    pub frame_id: i64,
    pub parent_frame_id: i64,
    pub url: String,
    pub error_occurred: bool,
    pub document_id: String,
}

pub struct WebNavigation {
    emitter: Arc<dyn Emitter>,
    listeners: Vec<Listener>,
    tabs: BTreeMap<i64, BTreeMap<i64, FrameState>>,
    doc_counter: u64,
}

impl WebNavigation {
    pub fn new(emitter: Arc<dyn Emitter>) -> Self {
        WebNavigation { emitter, listeners: vec![], tabs: BTreeMap::new(), doc_counter: 0 }
    }

    pub fn has_listeners(&self) -> bool {
        !self.listeners.is_empty()
    }

    pub fn add_listener(&mut self, ext: &str, ctx: &str, arg: &Value) -> ApiResult<()> {
        let event = arg.get("event").and_then(|e| e.as_str()).unwrap_or("");
        let short = event.strip_prefix("webNavigation.").unwrap_or(event);
        if !EVENTS.contains(&short) {
            return Err(ApiError::new(format!("Unknown webNavigation event: {event}")));
        }
        let id = arg.get("id").and_then(|e| e.as_str()).ok_or_else(|| ApiError::new("Invalid listener id."))?.to_string();
        let mut filters = vec![];
        if let Some(f) = arg.get("filter").filter(|f| !f.is_null()) {
            if let Some(list) = f.get("url") {
                let list = list.as_array().ok_or_else(|| ApiError::new("Invalid value for argument 2. Property 'url': Expected an array."))?;
                for u in list {
                    filters.push(UrlFilter::parse(u)?);
                }
            }
        }
        self.listeners.retain(|l| !(l.ctx == ctx && l.id == id));
        self.listeners.push(Listener { ext: ext.to_string(), ctx: ctx.to_string(), id, event: short.to_string(), filters });
        Ok(())
    }

    pub fn remove_listener(&mut self, ctx: &str, id: &str) {
        self.listeners.retain(|l| !(l.ctx == ctx && l.id == id));
    }

    pub fn context_gone(&mut self, ctx: &str) {
        self.listeners.retain(|l| l.ctx != ctx);
    }

    pub fn extension_gone(&mut self, ext: &str) {
        self.listeners.retain(|l| l.ext != ext);
    }

    pub fn forget_tab(&mut self, tab: i64) {
        self.tabs.remove(&tab);
    }

    fn doc_id(&mut self) -> String {
        self.doc_counter += 1;
        format!("{:032X}", self.doc_counter)
    }

    fn send(&self, event: &str, url: &str, details: Value) {
        for l in self.listeners.iter().filter(|l| l.event == event) {
            if !l.filters.is_empty() && !l.filters.iter().any(|f| f.matches(url)) {
                continue;
            }
            self.emitter.emit(&l.ext, &format!("webNavigation.{event}"), vec![json!(l.id), details.clone()], false, false);
        }
    }

    fn frame_details(&self, tab: i64, frame: i64, parent: i64, url: &str, now: f64) -> Map<String, Value> {
        let mut d = Map::new();
        d.insert("tabId".into(), json!(tab));
        d.insert("url".into(), json!(url));
        d.insert("processId".into(), json!(-1));
        d.insert("frameId".into(), json!(frame));
        d.insert("parentFrameId".into(), json!(parent));
        d.insert("timeStamp".into(), json!(now));
        d.insert("frameType".into(), json!(if frame == 0 { "outermost_frame" } else { "sub_frame" }));
        d.insert("documentLifecycle".into(), json!("active"));
        if let Some(f) = self.tabs.get(&tab).and_then(|t| t.get(&frame)) {
            d.insert("documentId".into(), json!(f.document_id));
        }
        if parent >= 0 {
            if let Some(p) = self.tabs.get(&tab).and_then(|t| t.get(&parent)) {
                d.insert("parentDocumentId".into(), json!(p.document_id));
            }
        }
        d
    }

    pub fn before_navigate(&mut self, tab: i64, frame: i64, parent: i64, url: &str, now: f64) {
        if !self.has_listeners() {
            return;
        }
        let mut d = self.frame_details(tab, frame, parent, url, now);
        d.remove("documentId");
        self.send("onBeforeNavigate", url, Value::Object(d));
    }

    /// A frame committed a new document. A main frame commit drops the frames of the old page.
    pub fn committed(&mut self, tab: i64, frame: i64, parent: i64, url: &str, transition: (&str, &[String]), now: f64) {
        let doc = self.doc_id();
        let frames = self.tabs.entry(tab).or_default();
        if frame == 0 {
            frames.clear();
        }
        frames.insert(frame, FrameState { frame_id: frame, parent_frame_id: parent, url: url.to_string(), error_occurred: false, document_id: doc });
        if !self.has_listeners() {
            return;
        }
        let mut d = self.frame_details(tab, frame, parent, url, now);
        d.insert("transitionType".into(), json!(transition.0));
        d.insert("transitionQualifiers".into(), json!(transition.1));
        self.send("onCommitted", url, Value::Object(d));
    }

    pub fn dom_content_loaded(&mut self, tab: i64, frame: i64, parent: i64, url: &str, now: f64) {
        let d = self.frame_details(tab, frame, parent, url, now);
        self.send("onDOMContentLoaded", url, Value::Object(d));
    }

    pub fn completed(&mut self, tab: i64, frame: i64, parent: i64, url: &str, now: f64) {
        let d = self.frame_details(tab, frame, parent, url, now);
        self.send("onCompleted", url, Value::Object(d));
    }

    pub fn error(&mut self, tab: i64, frame: i64, parent: i64, url: &str, error: &str, now: f64) {
        let frames = self.tabs.entry(tab).or_default();
        let doc = format!("{:032X}", self.doc_counter + 1);
        let f = frames.entry(frame).or_insert_with(|| FrameState { frame_id: frame, parent_frame_id: parent, url: url.to_string(), error_occurred: true, document_id: doc });
        f.error_occurred = true;
        f.url = url.to_string();
        let mut d = self.frame_details(tab, frame, parent, url, now);
        d.insert("error".into(), json!(error));
        self.send("onErrorOccurred", url, Value::Object(d));
    }

    /// `onReferenceFragmentUpdated` or `onHistoryStateUpdated`.
    pub fn same_document(&mut self, fragment: bool, tab: i64, frame: i64, parent: i64, url: &str, transition: (&str, &[String]), now: f64) {
        if let Some(f) = self.tabs.get_mut(&tab).and_then(|t| t.get_mut(&frame)) {
            f.url = url.to_string();
        }
        let mut d = self.frame_details(tab, frame, parent, url, now);
        d.insert("transitionType".into(), json!(transition.0));
        d.insert("transitionQualifiers".into(), json!(transition.1));
        self.send(if fragment { "onReferenceFragmentUpdated" } else { "onHistoryStateUpdated" }, url, Value::Object(d));
    }

    pub fn created_target(&mut self, source_tab: i64, source_frame: i64, url: &str, tab: i64, now: f64) {
        let d = json!({ "sourceTabId": source_tab, "sourceProcessId": -1, "sourceFrameId": source_frame, "url": url, "tabId": tab, "timeStamp": now });
        self.send("onCreatedNavigationTarget", url, d);
    }

    pub fn tab_replaced(&mut self, added: i64, replaced: i64, now: f64) {
        if let Some(f) = self.tabs.remove(&replaced) {
            self.tabs.insert(added, f);
        }
        self.send("onTabReplaced", "", json!({ "replacedTabId": replaced, "tabId": added, "timeStamp": now }));
    }

    fn frame_json(f: &FrameState, with_ids: bool) -> Value {
        let mut v = json!({
            "errorOccurred": f.error_occurred, "url": f.url, "parentFrameId": f.parent_frame_id, "documentId": f.document_id,
            "documentLifecycle": "active", "frameType": if f.frame_id == 0 { "outermost_frame" } else { "sub_frame" },
        });
        if with_ids {
            v["frameId"] = json!(f.frame_id);
            v["processId"] = json!(-1);
        }
        v
    }

    /// `getFrame`: null when the frame is unknown. `fallback_url` is the tab's URL (the main frame before any event).
    pub fn get_frame(&self, tab: i64, frame: i64, fallback_url: &str) -> Value {
        match self.tabs.get(&tab).and_then(|t| t.get(&frame)) {
            Some(f) => Self::frame_json(f, false),
            None if frame == 0 => Self::frame_json(&FrameState { frame_id: 0, parent_frame_id: -1, url: fallback_url.into(), error_occurred: false, document_id: format!("{:032X}", 0) }, false),
            None => Value::Null,
        }
    }

    pub fn get_all_frames(&self, tab: i64, fallback_url: &str) -> Value {
        let mut list: Vec<Value> = self.tabs.get(&tab).map(|t| t.values().map(|f| Self::frame_json(f, true)).collect()).unwrap_or_default();
        if list.is_empty() {
            list.push(Self::frame_json(&FrameState { frame_id: 0, parent_frame_id: -1, url: fallback_url.into(), error_occurred: false, document_id: format!("{:032X}", 0) }, true));
        }
        Value::Array(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Outbox;

    fn setup() -> (WebNavigation, Arc<Outbox>) {
        let out = Arc::new(Outbox::new());
        (WebNavigation::new(out.clone()), out)
    }
    fn listen(n: &mut WebNavigation, ev: &str, filter: Value) {
        n.add_listener("e", "e:c", &json!({ "event": ev, "id": format!("{ev}1"), "filter": filter })).unwrap();
    }

    #[test]
    fn url_filters_cover_every_condition() {
        let f = |v: Value| UrlFilter::parse(&v).unwrap();
        assert!(f(json!({ "hostSuffix": "a.test", "pathPrefix": "/x", "schemes": ["https"] })).matches("https://www.a.test/xy?q=1"));
        assert!(!f(json!({ "schemes": ["http"] })).matches("https://a.test/"));
        assert!(f(json!({ "ports": [443, [8000, 8100]] })).matches("https://a.test/"));
        assert!(f(json!({ "ports": [[8000, 8100]] })).matches("http://a.test:8080/"));
        assert!(!f(json!({ "ports": [80] })).matches("https://a.test/"));
        assert!(f(json!({ "queryContains": "q=" })).matches("https://a.test/?q=1"));
        assert!(f(json!({ "urlMatches": "^https://a\\.test/\\d+$" })).matches("https://a.test/12"));
        assert!(f(json!({ "originAndPathMatches": "^https://a\\.test/p$" })).matches("https://a.test/p?x=1#h"));
        assert!(f(json!({ "urlSuffix": ".pdf", "hostEquals": "a.test" })).matches("https://a.test/f.pdf"));
        assert!(UrlFilter::parse(&json!({ "bogus": 1 })).is_err());
        assert!(UrlFilter::parse(&json!({ "urlMatches": "(" })).is_err());
    }

    #[test]
    fn transitions_are_named_like_chrome() {
        assert_eq!(transition_from_cef(1, false), ("typed".into(), vec![]));
        assert_eq!(transition_from_cef(0x0200_0001, false), ("typed".into(), vec!["from_address_bar".into()]));
        assert_eq!(transition_from_cef(0x8000_0000 | 6, false).1, vec!["server_redirect".to_string()]);
        assert_eq!(transition_from_cef(0, true).0, "manual_subframe");
        assert_eq!(transition_from_cef(8, false).0, "reload");
    }

    #[test]
    fn events_reach_only_matching_listeners() {
        let (mut n, out) = setup();
        listen(&mut n, "onCommitted", json!({ "url": [{ "hostEquals": "a.test" }] }));
        listen(&mut n, "onCompleted", json!({}));
        n.before_navigate(1, 0, -1, "https://a.test/", 1.0);
        n.committed(1, 0, -1, "https://a.test/", ("link", &[]), 2.0);
        n.committed(1, 0, -1, "https://b.test/", ("link", &[]), 3.0);
        n.completed(1, 0, -1, "https://b.test/", 4.0);
        let ev = out.drain();
        assert_eq!(ev.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["webNavigation.onCommitted", "webNavigation.onCompleted"]);
        let d = &ev[0].args[1];
        assert_eq!((d["tabId"].clone(), d["frameId"].clone(), d["parentFrameId"].clone(), d["transitionType"].clone(), d["frameType"].clone()), (json!(1), json!(0), json!(-1), json!("link"), json!("outermost_frame")));
        assert!(d["documentId"].is_string());
    }

    #[test]
    fn frames_are_tracked_and_queried() {
        let (mut n, _) = setup();
        n.committed(3, 0, -1, "https://a.test/", ("link", &[]), 1.0);
        n.committed(3, 7, 0, "https://ads.test/f", ("auto_subframe", &[]), 1.0);
        n.error(3, 9, 0, "https://bad.test/", "net::ERR_ABORTED", 1.0);
        let all = n.get_all_frames(3, "");
        assert_eq!(all.as_array().map(|a| a.len()), Some(3));
        let f = n.get_frame(3, 7, "");
        assert_eq!((f["parentFrameId"].clone(), f["frameType"].clone(), f["url"].clone()), (json!(0), json!("sub_frame"), json!("https://ads.test/f")));
        assert_eq!(n.get_frame(3, 9, "")["errorOccurred"], true);
        assert!(n.get_frame(3, 99, "").is_null());
        assert_eq!(n.get_frame(5, 0, "https://t.test/")["url"], "https://t.test/");
        n.committed(3, 0, -1, "https://c.test/", ("link", &[]), 2.0);
        assert_eq!(n.get_all_frames(3, "").as_array().map(|a| a.len()), Some(1));
        n.forget_tab(3);
        assert_eq!(n.get_all_frames(3, "https://x/").as_array().map(|a| a.len()), Some(1));
    }

    #[test]
    fn same_document_navigations_target_tabs_and_errors() {
        let (mut n, out) = setup();
        for ev in ["onReferenceFragmentUpdated", "onHistoryStateUpdated", "onErrorOccurred", "onCreatedNavigationTarget", "onTabReplaced"] {
            listen(&mut n, ev, json!({}));
        }
        n.committed(1, 0, -1, "https://a.test/", ("link", &[]), 1.0);
        n.same_document(true, 1, 0, -1, "https://a.test/#x", ("link", &[]), 2.0);
        n.same_document(false, 1, 0, -1, "https://a.test/p", ("link", &[]), 2.0);
        n.error(1, 0, -1, "https://a.test/p", "net::ERR_X", 3.0);
        n.created_target(1, 0, "https://new.test/", 2, 4.0);
        n.tab_replaced(8, 1, 5.0);
        let ev = out.drain();
        assert_eq!(ev.len(), 5);
        assert_eq!(ev[2].args[1]["error"], "net::ERR_X");
        assert_eq!(ev[3].args[1]["sourceTabId"], 1);
        assert_eq!(ev[4].args[1], json!({ "replacedTabId": 1, "tabId": 8, "timeStamp": 5.0 }));
        assert_eq!(n.get_all_frames(8, "").as_array().map(|a| a.len()), Some(1));
    }

    #[test]
    fn unknown_events_and_contexts_leaving() {
        let (mut n, out) = setup();
        assert!(n.add_listener("e", "e:c", &json!({ "event": "onNope", "id": "1" })).is_err());
        listen(&mut n, "onCompleted", json!({}));
        n.context_gone("e:c");
        n.completed(1, 0, -1, "https://a.test/", 1.0);
        assert!(out.drain().is_empty() && !n.has_listeners());
    }
}
