//! `chrome.debugger`: an extension drives the DevTools protocol of a tab (or of its own background page).
//!
//! The host keeps the bookkeeping (who is attached to what, which domains and child sessions the extension enabled) and
//! the app carries the protocol traffic out as `BrowserOp::Cdp`. The extension is a separate client from Signet's own
//! isolated-worlds machine, which shares the same engine connection (`signet-web/src/cdp.rs`): nothing the extension does
//! may switch off what the machine needs, and the extension only sees events of the domains it enabled itself.
//!
//! Guards that keep the machine alive (the connection is shared, so a command would hit both clients):
//! - `Page.disable`, `Runtime.disable` and `Target.setAutoAttach` with `autoAttach: false` on the page session are
//!   answered here and never sent;
//! - `Target.setAutoAttach` on the page session always goes out as `flatten: true, waitForDebuggerOnStart: false`.
//!
//! Known limit: events of a child session are forwarded only when it was announced by an auto-attach the extension asked for.

use super::browser::{BrowserOp, Pending};
use super::{ApiNamespace, CallCx, Reply};
use crate::common::Emitter;
use crate::host::{Effect, ExtensionHost};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

/// What an extension attached to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DebugTarget {
    Tab(i64),
    /// The background page of an extension (only its own).
    Extension(String),
}

impl DebugTarget {
    /// `{ tabId }` or `{ extensionId }`, the `Debuggee` of the events.
    pub fn debuggee(&self) -> Value {
        match self {
            DebugTarget::Tab(id) => json!({ "tabId": id }),
            DebugTarget::Extension(id) => json!({ "extensionId": id }),
        }
    }

    /// The words of Chrome's errors: "the tab with id: 5".
    fn describe(&self) -> String {
        match self {
            DebugTarget::Tab(id) => format!("tab with id: {id}"),
            DebugTarget::Extension(id) => format!("extension with id: {id}"),
        }
    }
}

/// Why an extension was detached (`chrome.debugger.DetachReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachReason {
    TargetClosed,
    CanceledByUser,
    /// The user opened the DevTools window of the tab (the app may report it).
    ReplacedWithDevtools,
}

impl DetachReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DetachReason::TargetClosed => "target_closed",
            DetachReason::CanceledByUser => "canceled_by_user",
            DetachReason::ReplacedWithDevtools => "replaced_with_devtools",
        }
    }
}

/// Protocol work for the app (the engine speaks CDP on the main thread, asynchronously).
#[derive(Debug, Clone, PartialEq)]
pub enum CdpOp {
    /// Start forwarding the target's protocol events to the host.
    Attach { target: DebugTarget },
    /// `Page.captureSnapshot` as MHTML: answered with the text.
    Mhtml { tab_id: i64 },
    /// One command; answered with the CDP `result` object.
    Send { target: DebugTarget, session: Option<String>, method: String, params: Value },
    /// The DevTools target ids of these tabs (and of the background page of `extension`), in the same order; `null` when unknown.
    TargetIds { tabs: Vec<i64>, extension: Option<String> },
}

/// What the app has to do besides answering a call.
#[derive(Debug, Clone, PartialEq)]
pub enum DebuggerEffect {
    /// Stop forwarding the events of a target (detached).
    Release { target: DebugTarget },
    /// The warning is up for `extension_id` while it debugs `targets` targets (0: take it down).
    Banner { extension_id: String, name: String, targets: usize },
}

/// How `browser_done` turns the app's answer of a debugger call into a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugPending {
    /// Attached optimistically: an error undoes it.
    Attach { extension_id: String, target: DebugTarget },
    /// The partial target list; the answer holds the ids to merge in.
    Targets { items: Vec<Value> },
}

/// Per-session record of what the extension turned on.
#[derive(Debug, Default)]
struct Session {
    domains: HashSet<String>,
    auto_attach: bool,
    discover: bool,
}

#[derive(Debug)]
struct Attachment {
    extension_id: String,
    /// The page session (`None`) and the child sessions the extension learned about.
    sessions: HashMap<Option<String>, Session>,
}

#[derive(Debug, Default)]
pub struct State {
    attached: HashMap<DebugTarget, Attachment>,
    /// Ids given by the last `getTargets`, to attach by `targetId`.
    target_ids: HashMap<String, DebugTarget>,
    fx: Vec<Effect>,
}

impl State {
    pub(crate) fn take_fx(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.fx)
    }

    fn count_of(&self, ext: &str) -> usize {
        self.attached.values().filter(|a| a.extension_id == ext).count()
    }
}

/// Versions of the protocol Chrome accepts for `requiredVersion`.
fn version_supported(v: &str) -> bool {
    v == "tot" || v == "0.1" || matches!(v.strip_prefix("1."), Some(n) if matches!(n, "0" | "1" | "2" | "3"))
}

/// Why `url` may not be debugged by `ext`, with Chrome's text.
pub fn restricted(url: &str, ext: &str) -> Option<&'static str> {
    let lower = url.to_ascii_lowercase();
    if ["chrome://", "chrome-untrusted://", "devtools://", "chrome-search://", "signet://"].iter().any(|p| lower.starts_with(p)) {
        return Some("Cannot access a chrome:// URL");
    }
    if let Some(rest) = lower.strip_prefix("chrome-extension://") {
        if rest.split('/').next() != Some(&ext.to_ascii_lowercase()) {
            return Some("Cannot access a chrome-extension:// URL of different extension");
        }
        return None;
    }
    let after_scheme = lower.split_once("://").map(|(_, r)| r).unwrap_or("");
    let (host, path) = after_scheme.split_once('/').unwrap_or((after_scheme, ""));
    if host == "chromewebstore.google.com" || (host == "chrome.google.com" && path.starts_with("webstore")) {
        return Some("Cannot attach to this target.");
    }
    None
}

/// The domain of a protocol method (`Network.enable` is `Network`).
fn domain_of(method: &str) -> &str {
    method.split_once('.').map(|(d, _)| d).unwrap_or(method)
}

/// What to do with a command of the extension.
#[derive(Debug, PartialEq)]
enum Plan {
    /// Answer `result` without sending it (it would hurt Signet's own use of the connection).
    Swallow(Value),
    Send(Value),
}

/// Applies the guards, and records what the command turns on or off.
fn plan_command(session: &mut Session, page_level: bool, method: &str, params: &Value) -> Plan {
    let domain = domain_of(method);
    let verb = method.rsplit('.').next().unwrap_or("");
    match (domain, verb) {
        ("Target", "setAutoAttach") => {
            let on = params.get("autoAttach").and_then(|a| a.as_bool()).unwrap_or(false);
            session.auto_attach = on;
            if !page_level {
                return Plan::Send(params.clone());
            }
            if !on {
                return Plan::Swallow(json!({}));
            }
            let mut p = params.as_object().cloned().unwrap_or_default();
            p.insert("flatten".into(), true.into());
            p.insert("waitForDebuggerOnStart".into(), false.into());
            return Plan::Send(Value::Object(p));
        }
        ("Target", "setDiscoverTargets") => session.discover = params.get("discover").and_then(|d| d.as_bool()).unwrap_or(false),
        ("Page" | "Runtime", "disable") if page_level => {
            session.domains.remove(domain);
            return Plan::Swallow(json!({}));
        }
        (_, "enable") => {
            session.domains.insert(domain.to_string());
        }
        (_, "disable") => {
            session.domains.remove(domain);
        }
        // Domains whose events start without an `enable`.
        ("Tracing", "start") | ("Storage", "trackCacheStorageForOrigin" | "trackIndexedDBForOrigin" | "trackIndexedDBForStorageKey" | "trackCacheStorageForStorageKey") => {
            session.domains.insert(domain.to_string());
        }
        _ => {}
    }
    Plan::Send(params.clone())
}

pub struct Debugger;

const NAMESPACE_METHODS: [&str; 4] = ["attach", "detach", "sendCommand", "getTargets"];

/// The `Debuggee` or `DebuggerSession` of a call: which target, and which child session.
fn parse_target(v: &Value, ext: &str, ids: &HashMap<String, DebugTarget>) -> Result<(DebugTarget, Option<String>), String> {
    let session = v.get("sessionId").and_then(|s| s.as_str()).map(String::from);
    let tab = v.get("tabId").and_then(|t| t.as_i64());
    let extension = v.get("extensionId").and_then(|e| e.as_str());
    let target_id = v.get("targetId").and_then(|t| t.as_str());
    let target = match (tab, extension, target_id) {
        (Some(t), _, _) => DebugTarget::Tab(t),
        (None, Some(e), _) => DebugTarget::Extension(e.to_string()),
        (None, None, Some(t)) => ids.get(t).cloned().ok_or("No target with given id found.")?,
        _ => return Err("Invalid target.".into()),
    };
    // Chrome lets an extension debug its own background page only.
    if let DebugTarget::Extension(e) = &target {
        if e != ext {
            return Err("Cannot attach to this target.".into());
        }
    }
    Ok((target, session))
}

impl ApiNamespace for Debugger {
    fn name(&self) -> &'static str {
        "debugger"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        NAMESPACE_METHODS.iter().map(|m| format!("debugger.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let ext = cx.ext;
        match method {
            "debugger.attach" => {
                let (target, _) = match parse_target(a(0), ext, &host.debugger.target_ids) {
                    Ok(t) => t,
                    Err(e) => return Reply::err(e),
                };
                let version = a(1).as_str().unwrap_or("");
                if !version_supported(version) {
                    return Reply::err(format!("Requested protocol version is not supported: {version}."));
                }
                match &target {
                    DebugTarget::Tab(id) => {
                        let Some(tab) = cx.tabs.tab(*id) else { return Reply::err(format!("No tab with given id {id}.")) };
                        if let Some(why) = restricted(&tab.url, ext) {
                            return Reply::err(why);
                        }
                    }
                    DebugTarget::Extension(e) => {
                        if !host.active.contains(e) {
                            return Reply::err("No target with given id found.");
                        }
                    }
                }
                if host.debugger.attached.contains_key(&target) {
                    return Reply::err(format!("Another debugger is already attached to the {}.", target.describe()));
                }
                let mut sessions = HashMap::new();
                sessions.insert(None, Session::default());
                host.debugger.attached.insert(target.clone(), Attachment { extension_id: ext.to_string(), sessions });
                host.debugger_banner(ext);
                let pending = Pending::Debugger(DebugPending::Attach { extension_id: ext.to_string(), target: target.clone() });
                host.browser(cx, fx, pending, BrowserOp::Cdp(CdpOp::Attach { target }))
            }
            "debugger.detach" => {
                let (target, _) = match parse_target(a(0), ext, &host.debugger.target_ids) {
                    Ok(t) => t,
                    Err(e) => return Reply::err(e),
                };
                if host.debugger.attached.get(&target).map(|t| t.extension_id.as_str()) != Some(ext) {
                    return Reply::err(format!("Debugger is not attached to the {}.", target.describe()));
                }
                // Chrome does not raise `onDetach` for a detach the extension asked for.
                host.debugger_release(&target);
                Reply::ok()
            }
            "debugger.sendCommand" => {
                let (target, session) = match parse_target(a(0), ext, &host.debugger.target_ids) {
                    Ok(t) => t,
                    Err(e) => return Reply::err(e),
                };
                let Some(m) = a(1).as_str().filter(|m| !m.is_empty()) else { return Reply::err("Invalid method.") };
                let Some(att) = host.debugger.attached.get_mut(&target).filter(|t| t.extension_id == ext) else {
                    return Reply::err(format!("Debugger is not attached to the {}.", target.describe()));
                };
                let page_level = session.is_none();
                let Some(state) = att.sessions.get_mut(&session) else { return Reply::err("Session with given id not found.") };
                let params = if a(2).is_object() { a(2).clone() } else { Value::Object(Map::new()) };
                match plan_command(state, page_level, m, &params) {
                    Plan::Swallow(v) => Reply::json(v),
                    Plan::Send(params) => host.browser(cx, fx, Pending::Plain, BrowserOp::Cdp(CdpOp::Send { target, session, method: m.to_string(), params })),
                }
            }
            _ => {
                // getTargets: the pages of the browser and the extension's own background page.
                let tabs: Vec<_> = cx.tabs.all_tab_ids().into_iter().filter_map(|id| cx.tabs.tab(id)).collect();
                let mut items: Vec<Value> = tabs
                    .iter()
                    .map(|t| {
                        let mut o = json!({ "type": "page", "tabId": t.id, "title": t.title, "url": t.url, "attached": host.debugger.attached.contains_key(&DebugTarget::Tab(t.id)) });
                        if let Some(f) = &t.fav_icon_url {
                            o["faviconUrl"] = json!(f);
                        }
                        o
                    })
                    .collect();
                let own = host.debugger.attached.contains_key(&DebugTarget::Extension(ext.to_string()));
                let extension = host.registry.get(ext).filter(|_| host.active.contains(ext)).map(|i| (i.id.clone(), i.name.clone()));
                if let Some((id, name)) = &extension {
                    items.push(json!({ "type": "background_page", "extensionId": id, "title": name, "url": format!("chrome-extension://{id}/"), "attached": own }));
                }
                let op = CdpOp::TargetIds { tabs: tabs.iter().map(|t| t.id).collect(), extension: extension.map(|(id, _)| id) };
                host.browser(cx, fx, Pending::Debugger(DebugPending::Targets { items }), BrowserOp::Cdp(op))
            }
        }
    }
}

impl ExtensionHost {
    /// The warning "X started debugging this browser" follows how many targets `ext` debugs.
    fn debugger_banner(&mut self, ext: &str) {
        let name = self.registry.get(ext).map(|i| i.name.clone()).unwrap_or_else(|| ext.to_string());
        let targets = self.debugger.count_of(ext);
        self.debugger.fx.push(Effect::Debugger(DebuggerEffect::Banner { extension_id: ext.to_string(), name, targets }));
    }

    /// Forgets an attachment: the app stops forwarding events and the warning is updated. Returns the extension.
    fn debugger_release(&mut self, target: &DebugTarget) -> Option<String> {
        let att = self.debugger.attached.remove(target)?;
        self.debugger.fx.push(Effect::Debugger(DebuggerEffect::Release { target: target.clone() }));
        self.debugger_banner(&att.extension_id);
        Some(att.extension_id)
    }

    /// Detaches with a reason the extension hears about (`onDetach`).
    pub fn debugger_detach_target(&mut self, target: &DebugTarget, reason: DetachReason) -> Vec<Effect> {
        if let Some(ext) = self.debugger_release(target) {
            self.out.emit(&ext, "debugger.onDetach", vec![target.debuggee(), json!(reason.as_str())], true, false);
        }
        self.pumped()
    }

    /// The tab is gone.
    pub(crate) fn debugger_tab_gone(&mut self, tab_id: i64) {
        let target = DebugTarget::Tab(tab_id);
        if let Some(ext) = self.debugger_release(&target) {
            self.out.emit(&ext, "debugger.onDetach", vec![target.debuggee(), json!(DetachReason::TargetClosed.as_str())], true, false);
        }
    }

    /// The extension was unloaded: its attachments go without a notification.
    pub(crate) fn debugger_extension_gone(&mut self, ext: &str) {
        let targets: Vec<DebugTarget> = self.debugger.attached.iter().filter(|(t, a)| a.extension_id == ext || **t == DebugTarget::Extension(ext.to_string())).map(|(t, _)| t.clone()).collect();
        for t in targets {
            let owner = self.debugger.attached.get(&t).map(|a| a.extension_id.clone());
            self.debugger_release(&t);
            // Someone else debugging the unloaded extension's page hears that it closed.
            if let Some(o) = owner.filter(|o| o != ext) {
                self.out.emit(&o, "debugger.onDetach", vec![t.debuggee(), json!(DetachReason::TargetClosed.as_str())], true, false);
            }
        }
    }

    /// The user pressed Cancel on the warning of `ext`: every attachment ends with `canceled_by_user`.
    pub fn debugger_cancel(&mut self, ext: &str) -> Vec<Effect> {
        let targets: Vec<DebugTarget> = self.debugger.attached.iter().filter(|(_, a)| a.extension_id == ext).map(|(t, _)| t.clone()).collect();
        let mut fx = Vec::new();
        for t in targets {
            fx.extend(self.debugger_detach_target(&t, DetachReason::CanceledByUser));
        }
        fx
    }

    /// A protocol event of a target the app taps. Only what the extension enabled reaches it.
    pub fn debugger_event(&mut self, target: &DebugTarget, session: Option<String>, method: &str, params: Value) -> Vec<Effect> {
        if !self.route_debugger_event(target, session, method, params) {
            return vec![];
        }
        self.pumped()
    }

    /// Queues the event for the extension when it wants it.
    fn route_debugger_event(&mut self, target: &DebugTarget, session: Option<String>, method: &str, params: Value) -> bool {
        let Some(att) = self.debugger.attached.get_mut(target) else { return false };
        let Some(state) = att.sessions.get(&session) else { return false };
        let domain = domain_of(method);
        let wanted = state.domains.contains(domain) || domain == "Inspector" || (domain == "Target" && (state.auto_attach || state.discover));
        let auto_attach = state.auto_attach;
        if !wanted {
            return false;
        }
        // A child session the extension asked to be told about becomes usable, and goes when it detaches.
        match method {
            "Target.attachedToTarget" if auto_attach => {
                if let Some(sid) = params.get("sessionId").and_then(|s| s.as_str()) {
                    att.sessions.entry(Some(sid.to_string())).or_default();
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(sid) = params.get("sessionId").and_then(|s| s.as_str()) {
                    att.sessions.remove(&Some(sid.to_string()));
                }
            }
            _ => {}
        }
        let ext = att.extension_id.clone();
        let mut source = target.debuggee();
        if let Some(s) = &session {
            source["sessionId"] = json!(s);
        }
        self.out.emit(&ext, "debugger.onEvent", vec![source, json!(method), params], true, false);
        true
    }

    /// The app's answer to a debugger call.
    pub(crate) fn debugger_done(&mut self, pending: DebugPending, result: Result<Value, String>) -> crate::common::CrxResult {
        use crate::common::CrxResult;
        match (pending, result) {
            (DebugPending::Attach { extension_id, target }, Err(e)) => {
                // The attachment did not happen: undo it quietly.
                if self.debugger.attached.get(&target).is_some_and(|a| a.extension_id == extension_id) {
                    self.debugger_release(&target);
                }
                CrxResult::err(e)
            }
            (DebugPending::Attach { .. }, Ok(_)) => CrxResult::Ok(None),
            (DebugPending::Targets { .. }, Err(e)) => CrxResult::err(e),
            (DebugPending::Targets { mut items }, Ok(ids)) => {
                let ids = ids.as_array().cloned().unwrap_or_default();
                self.debugger.target_ids.clear();
                for (i, item) in items.iter_mut().enumerate() {
                    let target = match (item.get("tabId").and_then(|t| t.as_i64()), item.get("extensionId").and_then(|e| e.as_str())) {
                        (Some(t), _) => DebugTarget::Tab(t),
                        (None, Some(e)) => DebugTarget::Extension(e.to_string()),
                        _ => continue,
                    };
                    let id = ids.get(i).and_then(|v| v.as_str()).map(String::from).unwrap_or_else(|| match &target {
                        DebugTarget::Tab(t) => format!("tab-{t}"),
                        DebugTarget::Extension(e) => format!("extension-{e}"),
                    });
                    item["id"] = json!(id);
                    self.debugger.target_ids.insert(id, target);
                }
                CrxResult::ok(Value::Array(items))
            }
        }
    }
}

#[cfg(test)]
mod tests;
