//! `ExtensionHost` side of `webRequest`, `webNavigation` and `downloads`: method table, calls, and the entry points the
//! app uses (request stages, navigation events, download reports). Child module of `host` to reach its private state.

use super::{Call, Effect, ExtensionHost};
use crate::common::{ApiError, CrxResult, Emitter};
use crate::downloads::{self, DownloadAction, Downloads, FilenameDecision};
use crate::tabs::TabHost;
use crate::urlmatch::Access;
use crate::webnavigation::WebNavigation;
use crate::webrequest::{NetDecision, NetRequest, NetStep, Stage, WebRequestHub};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// What the app must do for these three APIs.
#[derive(Debug, Clone, PartialEq)]
pub enum WebEffect {
    /// Which hooks are wanted now: bit mask of `Stage::bit` and whether navigation events matter.
    Hooks { stages: u32, navigation: bool },
    /// The merged answer of blocking listeners for a request the web layer waits on.
    Decision { key: String, decision: NetDecision },
    /// `webRequest.handlerBehaviorChanged`: drop cached responses.
    ClearCache,
    Download(DownloadAction),
    /// A download that waited for `onDeterminingFilename` may go on.
    DownloadFilename(FilenameDecision),
}

/// A frame event from the web layer.
#[derive(Debug, Clone, PartialEq)]
pub enum NavEvent {
    Before { tab: i64, frame: i64, parent: i64, url: String },
    /// `transition` is the page transition value (`ui::PageTransition`).
    Committed { tab: i64, frame: i64, parent: i64, url: String, transition: u32 },
    DomContentLoaded { tab: i64, frame: i64, parent: i64, url: String },
    Completed { tab: i64, frame: i64, parent: i64, url: String },
    Error { tab: i64, frame: i64, parent: i64, url: String, error: String },
    /// `fragment`: `onReferenceFragmentUpdated`, else `onHistoryStateUpdated`.
    SameDocument { fragment: bool, tab: i64, frame: i64, parent: i64, url: String, transition: u32 },
    Target { source_tab: i64, source_frame: i64, url: String, tab: i64 },
    Replaced { added: i64, replaced: i64 },
}

pub struct WebApis {
    pub req: WebRequestHub,
    pub nav: WebNavigation,
    pub dl: Downloads,
    last_stages: u32,
    last_nav: bool,
}

impl WebApis {
    pub fn new(emitter: Arc<dyn Emitter>, data_dir: &Path) -> Self {
        WebApis {
            req: WebRequestHub::new(emitter.clone()),
            nav: WebNavigation::new(emitter.clone()),
            dl: Downloads::new(emitter, data_dir.join("extension-downloads.json")),
            last_stages: 0,
            last_nav: false,
        }
    }
}

const REQUEST_METHODS: [&str; 4] = ["handlerBehaviorChanged", "__addListener", "__removeListener", "__blockingResponse"];
const DOWNLOAD_METHODS: [&str; 16] = [
    "download", "search", "pause", "resume", "cancel", "erase", "removeFile", "show", "showDefaultFolder", "open", "getFileIcon",
    "acceptDanger", "setShelfEnabled", "setUiOptions", "__suggest", "__filenameListener",
];

fn ok(v: Value) -> CrxResult {
    if v.is_null() { CrxResult::Ok(None) } else { CrxResult::ok(v) }
}

fn err(e: ApiError) -> CrxResult {
    CrxResult::err(e.0)
}

impl ExtensionHost {
    pub(super) fn web_register_methods(&mut self) {
        for m in REQUEST_METHODS {
            self.table.register(&["webRequest"], &format!("webRequest.{m}"));
        }
        for m in ["getFrame", "getAllFrames", "__addListener", "__removeListener"] {
            self.table.register(&["webNavigation"], &format!("webNavigation.{m}"));
        }
        for m in DOWNLOAD_METHODS {
            self.table.register(&["downloads"], &format!("downloads.{m}"));
        }
    }

    /// Methods of these namespaces, except the proxy auth ones the broker owns.
    pub(super) fn web_handles(&self, method: &str) -> bool {
        let Some((ns, name)) = method.split_once('.') else { return false };
        match ns {
            "webRequest" => REQUEST_METHODS.contains(&name),
            "webNavigation" => ["getFrame", "getAllFrames", "__addListener", "__removeListener"].contains(&name),
            "downloads" => DOWNLOAD_METHODS.contains(&name),
            _ => false,
        }
    }

    fn rank_of(&self, ext: &str) -> u32 {
        self.registry.enabled().position(|i| i.id == ext).map(|p| p as u32 + 1).unwrap_or(0)
    }

    fn held(&self, ext: &str, perm: &str) -> bool {
        match self.registry.get(ext) {
            Some(i) => crate::router::has_permission(&i.manifest.raw, perm, &self.grants.permissions_of(ext)),
            None => false,
        }
    }

    /// Emits `Hooks` when what the app must wire changed.
    pub(super) fn web_hooks(&mut self, fx: &mut Vec<Effect>) {
        let (stages, navigation) = (self.web.req.wanted(), self.web.nav.has_listeners());
        if stages != self.web.last_stages || navigation != self.web.last_nav {
            self.web.last_stages = stages;
            self.web.last_nav = navigation;
            fx.push(Effect::Web(WebEffect::Hooks { stages, navigation }));
        }
    }

    pub(super) fn web_context_gone(&mut self, ctx: &str, fx: &mut Vec<Effect>) {
        for (key, decision) in self.web.req.context_gone(ctx) {
            fx.push(Effect::Web(WebEffect::Decision { key, decision }));
        }
        self.web.nav.context_gone(ctx);
        for d in self.web.dl.context_gone(ctx) {
            fx.push(Effect::Web(WebEffect::DownloadFilename(d)));
        }
        self.web_hooks(fx);
    }

    pub(super) fn web_extension_gone(&mut self, ext: &str) {
        self.web.req.extension_gone(ext);
        self.web.nav.extension_gone(ext);
    }

    /// A call to one of the three namespaces (permission already checked by the table).
    pub(super) fn web_call(&mut self, call: &Call, method: &str, args: &[Value], tabs: &dyn TabHost, fx: &mut Vec<Effect>) -> CrxResult {
        let ext = call.extension_id.as_str();
        let a = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
        let now = self.now();
        let r = match method {
            "webRequest.__addListener" => {
                let may_block = self.held(ext, "webRequestBlocking");
                if !self.held(ext, "webRequest") {
                    return CrxResult::err("Access to extension API denied: the 'webRequest' permission is required.");
                }
                match self.web.req.add_listener(ext, &call.context.id, &a(0), may_block) {
                    Ok(()) => CrxResult::Ok(None),
                    Err(e) => err(e),
                }
            }
            "webRequest.__removeListener" => {
                for (key, decision) in self.web.req.remove_listener(&call.context.id, a(0).as_str().unwrap_or("")) {
                    fx.push(Effect::Web(WebEffect::Decision { key, decision }));
                }
                CrxResult::Ok(None)
            }
            "webRequest.__blockingResponse" => {
                let (key, id) = (a(0), a(1));
                let rank = self.rank_of(ext);
                let _ = rank;
                if let Some(decision) = self.web.req.respond(ext, &call.context.id, id.as_str().unwrap_or(""), key.as_str().unwrap_or(""), &a(2)) {
                    fx.push(Effect::Web(WebEffect::Decision { key: key.as_str().unwrap_or("").to_string(), decision }));
                }
                CrxResult::Ok(None)
            }
            "webRequest.handlerBehaviorChanged" => match self.web.req.handler_behavior_changed(ext, now) {
                Ok(()) => {
                    fx.push(Effect::Web(WebEffect::ClearCache));
                    CrxResult::Ok(None)
                }
                Err(e) => err(e),
            },
            "webNavigation.__addListener" => match self.web.nav.add_listener(ext, &call.context.id, &a(0)) {
                Ok(()) => CrxResult::Ok(None),
                Err(e) => err(e),
            },
            "webNavigation.__removeListener" => {
                self.web.nav.remove_listener(&call.context.id, a(0).as_str().unwrap_or(""));
                CrxResult::Ok(None)
            }
            "webNavigation.getFrame" | "webNavigation.getAllFrames" => {
                let d = a(0);
                let Some(tab_id) = d.get("tabId").and_then(|t| t.as_i64()) else {
                    return CrxResult::err("Invalid value for argument 1. Property 'tabId': Property is required.");
                };
                let Some(tab) = tabs.tab(tab_id) else { return CrxResult::err(format!("No tab with id: {tab_id}.")) };
                if method.ends_with("getFrame") {
                    let Some(frame) = d.get("frameId").and_then(|t| t.as_i64()) else {
                        return CrxResult::err("Invalid value for argument 1. Property 'frameId': Property is required.");
                    };
                    ok(self.web.nav.get_frame(tab_id, frame, &tab.url))
                } else {
                    ok(self.web.nav.get_all_frames(tab_id, &tab.url))
                }
            }
            m if m.starts_with("downloads.") => self.downloads_call(call, m, args, now, fx),
            _ => CrxResult::err(format!("Unknown Extension API - {method}")),
        };
        self.web_hooks(fx);
        r
    }

    fn downloads_call(&mut self, call: &Call, method: &str, args: &[Value], now: u64, fx: &mut Vec<Effect>) -> CrxResult {
        let ext = call.extension_id.as_str();
        let a = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
        let name = self.registry.get(ext).map(|i| i.manifest.raw.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string()).unwrap_or_default();
        let dl = &mut self.web.dl;
        let act = |fx: &mut Vec<Effect>, list: Vec<DownloadAction>| fx.extend(list.into_iter().map(|d| Effect::Web(WebEffect::Download(d))));
        match method {
            "downloads.download" => match dl.download(ext, &name, &a(0), now) {
                Ok((id, action)) => {
                    act(fx, vec![action]);
                    CrxResult::ok(json!(id))
                }
                Err(e) => err(e),
            },
            "downloads.search" => match dl.search(&a(0)) {
                Ok(v) => CrxResult::ok(Value::Array(v)),
                Err(e) => err(e),
            },
            "downloads.pause" => match dl.pause(&a(0)) {
                Ok(l) => {
                    act(fx, l);
                    CrxResult::Ok(None)
                }
                Err(e) => err(e),
            },
            "downloads.resume" => match dl.resume(&a(0)) {
                Ok(l) => {
                    act(fx, l);
                    CrxResult::Ok(None)
                }
                Err(e) => err(e),
            },
            "downloads.cancel" => match dl.cancel(&a(0), now) {
                Ok(l) => {
                    act(fx, l);
                    CrxResult::Ok(None)
                }
                Err(e) => err(e),
            },
            "downloads.erase" => match dl.erase(&a(0)) {
                Ok(ids) => CrxResult::ok(json!(ids)),
                Err(e) => err(e),
            },
            "downloads.removeFile" => match dl.remove_file(&a(0)) {
                Ok(()) => CrxResult::Ok(None),
                Err(e) => err(e),
            },
            "downloads.show" => match dl.path_of(&a(0)) {
                Ok(path) => {
                    act(fx, vec![DownloadAction::Show { path }]);
                    CrxResult::Ok(None)
                }
                Err(e) => err(e),
            },
            "downloads.showDefaultFolder" => {
                act(fx, vec![DownloadAction::ShowDefaultFolder]);
                CrxResult::Ok(None)
            }
            "downloads.open" => {
                if !self.held(ext, "downloads.open") {
                    return CrxResult::err(downloads::ERR_OPEN_PERMISSION);
                }
                let dl = &mut self.web.dl;
                let id = a(0);
                let r = (|| {
                    let path = dl.path_of(&id)?;
                    let it = dl.get(id.as_i64().unwrap_or(-1)).ok_or_else(|| ApiError::new(downloads::ERR_INVALID_ID))?;
                    if it.state != "complete" {
                        return Err(ApiError::new(downloads::ERR_NOT_COMPLETE));
                    }
                    if !it.exists || !Path::new(&path).exists() {
                        return Err(ApiError::new(downloads::ERR_ALREADY_DELETED));
                    }
                    Ok(path)
                })();
                match r {
                    Ok(path) => {
                        fx.push(Effect::Web(WebEffect::Download(DownloadAction::Open { path })));
                        CrxResult::Ok(None)
                    }
                    Err(e) => err(e),
                }
            }
            "downloads.getFileIcon" => {
                if let Err(e) = dl.path_of(&a(0)) {
                    return err(e);
                }
                let size = a(1).get("size").and_then(|s| s.as_u64()).unwrap_or(32);
                if size != 16 && size != 32 {
                    return CrxResult::err("Invalid value for argument 2. Property 'size': Value must be one of: [16, 32].");
                }
                CrxResult::ok(json!(downloads::file_icon(size as u32)))
            }
            "downloads.acceptDanger" => match dl.accept_danger(&a(0)) {
                Ok(()) => CrxResult::Ok(None),
                Err(e) => err(e),
            },
            "downloads.setShelfEnabled" => {
                if !self.held(ext, "downloads.shelf") {
                    return CrxResult::err(downloads::ERR_SHELF_PERMISSION);
                }
                let l = self.web.dl.flag(ext, "shelf", a(0).as_bool().unwrap_or(true));
                act_all(fx, l);
                CrxResult::Ok(None)
            }
            "downloads.setUiOptions" => {
                if !self.held(ext, "downloads.ui") {
                    return CrxResult::err(downloads::ERR_UI_PERMISSION);
                }
                let enabled = a(0).get("enabled").and_then(|e| e.as_bool());
                let Some(enabled) = enabled else { return CrxResult::err("Invalid value for argument 1. Property 'enabled': Property is required.") };
                let l = self.web.dl.flag(ext, "ui", enabled);
                act_all(fx, l);
                CrxResult::Ok(None)
            }
            "downloads.__filenameListener" => match self.web.dl.set_determiner(ext, &call.context.id, a(0).as_u64().unwrap_or(0) as usize) {
                Ok(()) => CrxResult::Ok(None),
                Err(e) => err(e),
            },
            "downloads.__suggest" => {
                let rank = self.rank_of(ext);
                match self.web.dl.suggest(ext, rank, a(0).as_i64().unwrap_or(-1), &a(1)) {
                    Ok(d) => {
                        fx.extend(d.into_iter().map(|d| Effect::Web(WebEffect::DownloadFilename(d))));
                        CrxResult::Ok(None)
                    }
                    Err(e) => err(e),
                }
            }
            _ => CrxResult::err(format!("Unknown Extension API - {method}")),
        }
    }

    // ---------------------------------------------------------------- entry points of the app

    /// Bit mask of the request stages somebody listens to (the web layer skips its hooks when 0).
    pub fn web_request_stages(&self) -> u32 {
        self.web.req.wanted()
    }

    /// One stage of a request. `Wait(key)`: the decision comes as `WebEffect::Decision` (or `web_request_timeout`).
    pub fn web_request_stage(&mut self, stage: Stage, req: &NetRequest) -> (NetStep, Vec<Effect>) {
        let mut access: HashMap<String, Access> = HashMap::new();
        for ext in self.web.req.listener_exts(stage) {
            if let Some(i) = self.registry.get(&ext) {
                let manifest = i.manifest.raw.clone();
                access.insert(ext.clone(), self.access_of(&ext, &manifest));
            }
        }
        let ranks: HashMap<String, u32> = access.keys().map(|e| (e.clone(), self.rank_of(e))).collect();
        let step = self.web.req.dispatch(stage, req, &|e| access.get(e).cloned(), &|e| ranks.get(e).copied().unwrap_or(0));
        let mut fx = Vec::new();
        self.pump(&mut fx);
        (step, fx)
    }

    /// The web layer stopped waiting: the decision with what arrived so far.
    pub fn web_request_timeout(&mut self, key: &str) -> (Option<NetDecision>, Vec<Effect>) {
        let d = self.web.req.expire(key);
        let mut fx = Vec::new();
        self.pump(&mut fx);
        (d, fx)
    }

    pub fn nav_event(&mut self, ev: NavEvent) -> Vec<Effect> {
        let now = self.now() as f64;
        let n = &mut self.web.nav;
        match ev {
            NavEvent::Before { tab, frame, parent, url } => n.before_navigate(tab, frame, parent, &url, now),
            NavEvent::Committed { tab, frame, parent, url, transition } => {
                let (t, q) = crate::webnavigation::transition_from_cef(transition, frame != 0);
                n.committed(tab, frame, parent, &url, (&t, &q), now)
            }
            NavEvent::DomContentLoaded { tab, frame, parent, url } => n.dom_content_loaded(tab, frame, parent, &url, now),
            NavEvent::Completed { tab, frame, parent, url } => n.completed(tab, frame, parent, &url, now),
            NavEvent::Error { tab, frame, parent, url, error } => n.error(tab, frame, parent, &url, &error, now),
            NavEvent::SameDocument { fragment, tab, frame, parent, url, transition } => {
                let (t, q) = crate::webnavigation::transition_from_cef(transition, frame != 0);
                n.same_document(fragment, tab, frame, parent, &url, (&t, &q), now)
            }
            NavEvent::Target { source_tab, source_frame, url, tab } => n.created_target(source_tab, source_frame, &url, tab, now),
            NavEvent::Replaced { added, replaced } => n.tab_replaced(added, replaced, now),
        }
        let mut fx = Vec::new();
        self.pump(&mut fx);
        fx
    }

    /// The browser starts a download. Returns whether it must wait for `WebEffect::DownloadFilename`.
    #[allow(clippy::too_many_arguments)]
    pub fn download_created(&mut self, engine_id: u32, url: &str, suggested: &str, mime: &str, total: i64, referrer: &str, incognito: bool) -> (bool, Vec<Effect>) {
        let now = self.now();
        let (id, _) = self.web.dl.created(engine_id, url, suggested, mime, total, referrer, now, incognito);
        let wait = self.web.dl.is_determining(id);
        let mut fx = Vec::new();
        self.pump(&mut fx);
        (wait, fx)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn download_progress(&mut self, engine_id: u32, state: &str, path: &str, received: i64, total: i64, paused: bool, speed_bps: i64, error: Option<&str>) -> Vec<Effect> {
        let now = self.now();
        self.web.dl.progress(engine_id, state, path, received, total, paused, speed_bps, error, now);
        let mut fx = Vec::new();
        self.pump(&mut fx);
        fx
    }

    /// A `downloads.download()` the browser could not start.
    pub fn download_start_failed(&mut self, id: i64, error: &str) -> Vec<Effect> {
        let now = self.now();
        self.web.dl.start_failed(id, error, now);
        let mut fx = Vec::new();
        self.pump(&mut fx);
        fx
    }

    /// Timers of the three APIs (filename listeners, history file).
    pub(super) fn web_tick(&mut self, now: u64, fx: &mut Vec<Effect>) {
        for d in self.web.dl.tick(now) {
            fx.push(Effect::Web(WebEffect::DownloadFilename(d)));
        }
        self.web.dl.flush();
    }

    pub(super) fn web_forget_tab(&mut self, tab: i64) {
        self.web.nav.forget_tab(tab);
    }
}

fn act_all(fx: &mut Vec<Effect>, list: Vec<DownloadAction>) {
    fx.extend(list.into_iter().map(|d| Effect::Web(WebEffect::Download(d))));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{ApiContext, ContextKind};
    use crate::host::HostConfig;
    use crate::webrequest;
    use crate::tabs::TabInfo;

    struct Tabs;
    impl TabHost for Tabs {
        fn tab(&self, id: i64) -> Option<TabInfo> {
            (id == 7).then(|| TabInfo { id: 7, window_id: 1, url: "https://a.test/page".into(), active: true, ..Default::default() })
        }
        fn active_tab(&self, _: Option<i64>) -> Option<TabInfo> {
            self.tab(7)
        }
        fn capture(&self, _: i64, _: &str, _: i64) -> Result<String, String> {
            Err("no".into())
        }
        fn insert_css(&self, _: i64, _: &str, _: &str) -> Result<String, String> {
            Ok("k".into())
        }
        fn remove_css(&self, _: i64, _: &str) {}
        fn page_language(&self, _: i64) -> Result<String, String> {
            Ok("en".into())
        }
        fn activate_at(&self, _: i64, _: Option<i64>) -> Option<Value> {
            None
        }
        fn read_extension_file(&self, _: &str, _: &str) -> Result<String, String> {
            Err("no".into())
        }
    }

    fn make(perms: Value) -> (tempfile::TempDir, tempfile::TempDir, ExtensionHost, String) {
        let data = tempfile::tempdir().unwrap();
        let ext = tempfile::tempdir().unwrap();
        let manifest = json!({ "manifest_version": 3, "name": "Net", "version": "1.0", "permissions": perms, "host_permissions": ["<all_urls>"], "background": { "service_worker": "sw.js" } });
        std::fs::write(ext.path().join("manifest.json"), manifest.to_string()).unwrap();
        let mut h = ExtensionHost::new(HostConfig::new(data.path()));
        let fx = h.add_unpacked(ext.path()).unwrap();
        let id = fx.iter().find_map(|e| if let Effect::LoadExtension { id, .. } = e { Some(id.clone()) } else { None }).unwrap();
        (data, ext, h, id)
    }

    fn call(h: &mut ExtensionHost, id: &str, ctx: &str, method: &str, args: Value) -> Vec<Effect> {
        let c = Call { id: 1, extension_id: id.into(), context: ApiContext { kind: ContextKind::Worker, id: ctx.into(), url: String::new() }, method: json!(method), args };
        h.call(c, &Tabs)
    }
    fn result(fx: &[Effect]) -> CrxResult {
        fx.iter().find_map(|e| if let Effect::Reply { result, .. } = e { Some(result.clone()) } else { None }).unwrap()
    }

    #[test]
    fn methods_are_registered_with_their_permissions() {
        let (_d, _e, h, _id) = make(json!([]));
        for m in ["webRequest.handlerBehaviorChanged", "webNavigation.getFrame", "downloads.search", "downloads.onCreated"] {
            assert_eq!(h.knows_method(m), m != "downloads.onCreated", "{m}");
        }
        assert!(h.knows_method("webRequest.authResponse"));
    }

    #[test]
    fn web_request_listeners_dispatch_wait_and_decide() {
        let (_d, _e, mut h, id) = make(json!(["webRequest", "webRequestBlocking"]));
        let ctx = format!("{id}:worker-1");
        let fx = call(&mut h, &id, &ctx, "webRequest.__addListener", json!([{ "event": "webRequest.onBeforeRequest", "id": "l1", "filter": { "urls": ["<all_urls>"] }, "extraInfoSpec": ["blocking"] }]));
        assert!(result(&fx).is_ok());
        assert!(fx.iter().any(|e| matches!(e, Effect::Web(WebEffect::Hooks { stages, .. }) if *stages == Stage::BeforeRequest.bit())));
        let req = NetRequest { request_id: "9".into(), url: "https://x.test/a.js".into(), method: "GET".into(), resource_type: "script".into(), tab_id: 7, ..Default::default() };
        let (step, fx) = h.web_request_stage(Stage::BeforeRequest, &req);
        let NetStep::Wait(key) = step else { panic!("blocking listener must make the request wait") };
        assert!(fx.iter().any(|e| matches!(e, Effect::Router(_))));
        let fx = call(&mut h, &id, &ctx, "webRequest.__blockingResponse", json!([key, "l1", { "cancel": true }]));
        assert!(fx.iter().any(|e| matches!(e, Effect::Web(WebEffect::Decision { decision, .. }) if decision.cancel)));
        let fx = call(&mut h, &id, &ctx, "webRequest.__removeListener", json!(["l1"]));
        assert!(fx.iter().any(|e| matches!(e, Effect::Web(WebEffect::Hooks { stages: 0, .. }))));
        assert_eq!(h.web_request_stages(), 0);
    }

    #[test]
    fn blocking_needs_the_permission_and_the_quota_applies() {
        let (_d, _e, mut h, id) = make(json!(["webRequest"]));
        let fx = call(&mut h, &id, "w", "webRequest.__addListener", json!([{ "event": "onBeforeRequest", "id": "l", "filter": { "urls": ["<all_urls>"] }, "extraInfoSpec": ["blocking"] }]));
        assert_eq!(result(&fx), CrxResult::err(webrequest::BLOCKING_DENIED));
        for _ in 0..webrequest::MAX_HANDLER_BEHAVIOR_CHANGED_CALLS_PER_10_MINUTES {
            assert!(result(&call(&mut h, &id, "w", "webRequest.handlerBehaviorChanged", json!([]))).is_ok());
        }
        assert!(matches!(result(&call(&mut h, &id, "w", "webRequest.handlerBehaviorChanged", json!([]))), CrxResult::Err(m) if m.contains("quota")));
    }

    #[test]
    fn web_navigation_calls_and_events() {
        let (_d, _e, mut h, id) = make(json!(["webNavigation"]));
        let ctx = format!("{id}:worker-1");
        call(&mut h, &id, &ctx, "webNavigation.__addListener", json!([{ "event": "onCommitted", "id": "n", "filter": { "url": [{ "hostEquals": "a.test" }] } }]));
        let fx = h.nav_event(NavEvent::Committed { tab: 7, frame: 0, parent: -1, url: "https://a.test/page".into(), transition: 1 });
        assert!(fx.iter().any(|e| matches!(e, Effect::Router(crate::router::RouterAction::DeliverRunning { name, .. }) if name == "webNavigation.onCommitted")));
        let fx = call(&mut h, &id, &ctx, "webNavigation.getAllFrames", json!([{ "tabId": 7 }]));
        assert!(matches!(result(&fx), CrxResult::Ok(Some(v)) if v[0]["url"] == "https://a.test/page"));
        let fx = call(&mut h, &id, &ctx, "webNavigation.getFrame", json!([{ "tabId": 7, "frameId": 3 }]));
        assert_eq!(result(&fx), CrxResult::Ok(None));
        let fx = call(&mut h, &id, &ctx, "webNavigation.getFrame", json!([{ "tabId": 99, "frameId": 0 }]));
        assert_eq!(result(&fx), CrxResult::err("No tab with id: 99."));
    }

    #[test]
    fn downloads_calls_end_to_end() {
        let (_d, _e, mut h, id) = make(json!(["downloads"]));
        let fx = call(&mut h, &id, "w", "downloads.download", json!([{ "url": "https://a.test/f.zip" }]));
        assert_eq!(result(&fx), CrxResult::ok(json!(0)));
        assert!(fx.iter().any(|e| matches!(e, Effect::Web(WebEffect::Download(DownloadAction::Start { id: 0, .. })))));
        let (wait, fx) = h.download_created(3, "https://a.test/f.zip", "/dl/f.zip", "application/zip", 10, "", false);
        assert!(!wait);
        assert!(fx.iter().any(|e| matches!(e, Effect::Router(crate::router::RouterAction::DeliverRunning { name, .. }) if name == "downloads.onCreated")));
        let fx = call(&mut h, &id, "w", "downloads.search", json!([{ "id": 0 }]));
        assert!(matches!(result(&fx), CrxResult::Ok(Some(v)) if v[0]["byExtensionId"] == json!(id) && v[0]["filename"] == "/dl/f.zip"));
        assert_eq!(result(&call(&mut h, &id, "w", "downloads.open", json!([0]))), CrxResult::err(downloads::ERR_OPEN_PERMISSION));
        assert_eq!(result(&call(&mut h, &id, "w", "downloads.setShelfEnabled", json!([false]))), CrxResult::err(downloads::ERR_SHELF_PERMISSION));
        assert_eq!(result(&call(&mut h, &id, "w", "downloads.setUiOptions", json!([{ "enabled": false }]))), CrxResult::err(downloads::ERR_UI_PERMISSION));
        let fx = call(&mut h, &id, "w", "downloads.pause", json!([0]));
        assert!(fx.iter().any(|e| matches!(e, Effect::Web(WebEffect::Download(DownloadAction::Pause { engine_id: 3 })))));
        let fx = call(&mut h, &id, "w", "downloads.getFileIcon", json!([0, { "size": 16 }]));
        assert!(matches!(result(&fx), CrxResult::Ok(Some(v)) if v.as_str().is_some_and(|s| s.starts_with("data:image/png"))));
        assert_eq!(result(&call(&mut h, &id, "w", "downloads.acceptDanger", json!([0]))), CrxResult::err(downloads::ERR_NOT_DANGEROUS));
        let fx = call(&mut h, &id, "w", "downloads.erase", json!([{}]));
        assert_eq!(result(&fx), CrxResult::ok(json!([0])));
    }

    #[test]
    fn filename_determination_flows_through_suggest() {
        let (_d, _e, mut h, id) = make(json!(["downloads"]));
        let ctx = format!("{id}:worker-1");
        assert!(result(&call(&mut h, &id, &ctx, "downloads.__filenameListener", json!([1]))).is_ok());
        let (wait, _) = h.download_created(8, "https://a.test/f", "/dl/f", "", 1, "", false);
        assert!(wait);
        let fx = call(&mut h, &id, &ctx, "downloads.__suggest", json!([0, { "filename": "sub/new.txt" }]));
        assert!(fx.iter().any(|e| matches!(e, Effect::Web(WebEffect::DownloadFilename(d)) if d.filename.as_deref() == Some("sub/new.txt") && d.engine_id == 8)));
    }
}
