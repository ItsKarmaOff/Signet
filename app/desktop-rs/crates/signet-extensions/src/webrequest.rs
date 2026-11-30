//! `chrome.webRequest`: listener registry, filters, event details, blocking responses and their merge.
//!
//! The web layer reports each stage of a request as a [`NetRequest`]; the hub finds the listeners that match (filter,
//! host permission), sends them the event and, for blocking listeners, waits for their answers (see [`WebRequestHub`]).
//! Nothing here runs unless an extension registered a listener: [`WebRequestHub::wanted`] is the cheap check.

use crate::common::{ApiError, ApiResult, Emitter};
use crate::urlmatch::{can_access_url, Access, MatchPattern};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub const MAX_HANDLER_BEHAVIOR_CHANGED_CALLS_PER_10_MINUTES: usize = 20;
const QUOTA_WINDOW_MS: u64 = 600_000;
/// How long the web layer waits for blocking listeners before letting the request go on.
pub const BLOCKING_TIMEOUT_MS: u64 = 5_000;

pub const ADD_LISTENER: &str = "webRequest.__addListener";
pub const REMOVE_LISTENER: &str = "webRequest.__removeListener";
pub const BLOCKING_RESPONSE: &str = "webRequest.__blockingResponse";
pub const HANDLER_BEHAVIOR_CHANGED: &str = "webRequest.handlerBehaviorChanged";

pub const RESOURCE_TYPES: [&str; 14] = [
    "main_frame", "sub_frame", "stylesheet", "script", "image", "font", "object", "xmlhttprequest", "ping", "csp_report", "media",
    "websocket", "webbundle", "other",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    BeforeRequest,
    BeforeSendHeaders,
    SendHeaders,
    HeadersReceived,
    ResponseStarted,
    BeforeRedirect,
    Completed,
    ErrorOccurred,
}

impl Stage {
    pub const ALL: [Stage; 8] = [
        Stage::BeforeRequest, Stage::BeforeSendHeaders, Stage::SendHeaders, Stage::HeadersReceived, Stage::ResponseStarted,
        Stage::BeforeRedirect, Stage::Completed, Stage::ErrorOccurred,
    ];

    pub fn event(self) -> &'static str {
        match self {
            Stage::BeforeRequest => "webRequest.onBeforeRequest",
            Stage::BeforeSendHeaders => "webRequest.onBeforeSendHeaders",
            Stage::SendHeaders => "webRequest.onSendHeaders",
            Stage::HeadersReceived => "webRequest.onHeadersReceived",
            Stage::ResponseStarted => "webRequest.onResponseStarted",
            Stage::BeforeRedirect => "webRequest.onBeforeRedirect",
            Stage::Completed => "webRequest.onCompleted",
            Stage::ErrorOccurred => "webRequest.onErrorOccurred",
        }
    }

    /// `onBeforeRequest` or `webRequest.onBeforeRequest`. `onAuthRequired` is handled by the proxy auth broker.
    pub fn from_event(name: &str) -> Option<Stage> {
        let short = name.strip_prefix("webRequest.").unwrap_or(name);
        Stage::ALL.into_iter().find(|s| s.event().ends_with(&format!(".{short}")))
    }

    pub fn can_block(self) -> bool {
        matches!(self, Stage::BeforeRequest | Stage::BeforeSendHeaders | Stage::HeadersReceived)
    }

    pub fn bit(self) -> u32 {
        1 << (Stage::ALL.iter().position(|s| *s == self).unwrap_or(0) as u32)
    }

    /// The `extraInfoSpec` values the event accepts.
    pub fn allowed_spec(self) -> &'static [&'static str] {
        match self {
            Stage::BeforeRequest => &["blocking", "requestBody", "extraHeaders"],
            Stage::BeforeSendHeaders => &["requestHeaders", "blocking", "extraHeaders"],
            Stage::SendHeaders => &["requestHeaders", "extraHeaders"],
            Stage::HeadersReceived => &["blocking", "responseHeaders", "extraHeaders"],
            Stage::ResponseStarted | Stage::BeforeRedirect | Stage::Completed => &["responseHeaders", "extraHeaders"],
            Stage::ErrorOccurred => &["extraHeaders"],
        }
    }
}

/// What the page-side installer needs to validate `addListener` calls synchronously.
pub fn plan() -> Value {
    let stages: Map<String, Value> = Stage::ALL.iter().map(|s| (s.event().trim_start_matches("webRequest.").to_string(), json!(s.allowed_spec()))).collect();
    json!({ "stages": stages, "types": RESOURCE_TYPES, "blockingDenied": BLOCKING_DENIED })
}

/// One body element of an upload.
#[derive(Debug, Clone, PartialEq)]
pub enum BodyPart {
    Bytes(Vec<u8>),
    File(String),
}

/// A request at one stage, as the web layer saw it. `tab_id` and `window_id` are -1 when the request has no tab.
#[derive(Debug, Clone, Default)]
pub struct NetRequest {
    pub request_id: String,
    pub url: String,
    pub method: String,
    /// webRequest resource type (`main_frame`, `xmlhttprequest`...).
    pub resource_type: String,
    pub tab_id: i64,
    pub window_id: i64,
    pub frame_id: i64,
    pub parent_frame_id: i64,
    pub initiator: Option<String>,
    pub time_stamp: f64,
    pub request_headers: Vec<(String, String)>,
    pub response_headers: Vec<(String, String)>,
    pub status_code: i64,
    pub status_line: String,
    pub ip: Option<String>,
    pub from_cache: bool,
    pub redirect_url: Option<String>,
    pub error: Option<String>,
    pub body: Vec<BodyPart>,
    pub document_id: Option<String>,
}

/// Chrome's resource type name for the names the web layer uses.
pub fn resource_type_name(engine: &str) -> &'static str {
    RESOURCE_TYPES.iter().copied().find(|t| *t == engine).unwrap_or("other")
}

/// Request headers an extension only sees with `extraHeaders`.
pub fn is_restricted_request_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("proxy-")
        || n.starts_with("sec-")
        || matches!(
            n.as_str(),
            "accept-charset" | "accept-encoding" | "access-control-request-headers" | "access-control-request-method" | "connection"
                | "content-length" | "cookie" | "host" | "keep-alive" | "origin" | "referer" | "te" | "trailer"
                | "transfer-encoding" | "upgrade" | "via"
        )
}

pub fn is_restricted_response_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("set-cookie")
}

/// What `extraInfoSpec` asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Spec {
    pub blocking: bool,
    pub request_headers: bool,
    pub response_headers: bool,
    pub extra_headers: bool,
    pub request_body: bool,
}

pub const BLOCKING_DENIED: &str = "You do not have permission to use blocking webRequest listeners. Be sure to declare the webRequestBlocking permission in your manifest.";

pub fn parse_spec(stage: Stage, raw: &Value, may_block: bool) -> ApiResult<Spec> {
    let mut spec = Spec::default();
    let list: Vec<&Value> = match raw {
        Value::Null => vec![],
        Value::Array(a) => a.iter().collect(),
        _ => return Err(ApiError::new("Invalid value for argument 3. Expected an array.")),
    };
    for (i, v) in list.iter().enumerate() {
        let name = v.as_str().unwrap_or("");
        if !stage.allowed_spec().contains(&name) {
            return Err(ApiError::new(format!("Invalid value for argument 3. Error at index {i}: Value must be one of: [{}], had value {}.", stage.allowed_spec().join(", "), v)));
        }
        match name {
            "blocking" => spec.blocking = true,
            "requestHeaders" => spec.request_headers = true,
            "responseHeaders" => spec.response_headers = true,
            "extraHeaders" => spec.extra_headers = true,
            _ => spec.request_body = true,
        }
    }
    if spec.blocking && !may_block {
        return Err(ApiError::new(BLOCKING_DENIED));
    }
    Ok(spec)
}

/// `RequestFilter`: url patterns (required), types, tabId, windowId.
#[derive(Debug, Clone, Default)]
pub struct RequestFilter {
    patterns: Vec<MatchPattern>,
    types: Option<HashSet<String>>,
    tab_id: Option<i64>,
    window_id: Option<i64>,
}

impl RequestFilter {
    pub fn parse(v: &Value) -> ApiResult<RequestFilter> {
        let Some(obj) = v.as_object() else { return Err(ApiError::new("Invalid value for argument 2. Expected an object.")) };
        let Some(urls) = obj.get("urls").and_then(|u| u.as_array()) else {
            return Err(ApiError::new("Invalid value for argument 2. Property 'urls': Property is required."));
        };
        let mut f = RequestFilter::default();
        for (i, u) in urls.iter().enumerate() {
            let s = u.as_str().unwrap_or("");
            match MatchPattern::parse(s) {
                Some(p) => f.patterns.push(p),
                None => return Err(ApiError::new(format!("Invalid value for argument 2. Property 'urls': Error at index {i}: Invalid url pattern '{s}'"))),
            }
        }
        if let Some(types) = obj.get("types").and_then(|t| t.as_array()) {
            let mut set = HashSet::new();
            for (i, t) in types.iter().enumerate() {
                let s = t.as_str().unwrap_or("");
                if !RESOURCE_TYPES.contains(&s) {
                    return Err(ApiError::new(format!("Invalid value for argument 2. Property 'types': Error at index {i}: Value must be one of: [{}], had value {t}.", RESOURCE_TYPES.join(", "))));
                }
                set.insert(s.to_string());
            }
            f.types = Some(set);
        }
        f.tab_id = obj.get("tabId").and_then(|t| t.as_i64());
        f.window_id = obj.get("windowId").and_then(|t| t.as_i64());
        Ok(f)
    }

    pub fn matches(&self, r: &NetRequest) -> bool {
        if self.tab_id.is_some_and(|t| t != r.tab_id) || self.window_id.is_some_and(|w| w != r.window_id) {
            return false;
        }
        if self.types.as_ref().is_some_and(|t| !t.contains(&r.resource_type)) {
            return false;
        }
        self.patterns.iter().any(|p| p.matches(&r.url))
    }
}

fn headers_json(h: &[(String, String)], extra: bool, restricted: fn(&str) -> bool) -> Value {
    Value::Array(h.iter().filter(|(k, _)| extra || !restricted(k)).map(|(k, v)| json!({ "name": k, "value": v })).collect())
}

fn body_json(parts: &[BodyPart], content_type: &str) -> Value {
    let ct = content_type.to_ascii_lowercase();
    if ct.starts_with("application/x-www-form-urlencoded") {
        let mut form: Map<String, Value> = Map::new();
        for p in parts {
            if let BodyPart::Bytes(b) = p {
                for (k, v) in url::form_urlencoded::parse(b) {
                    let e = form.entry(k.into_owned()).or_insert_with(|| json!([]));
                    if let Some(a) = e.as_array_mut() {
                        a.push(json!(v));
                    }
                }
            }
        }
        return json!({ "formData": form });
    }
    let raw: Vec<Value> = parts
        .iter()
        .map(|p| match p {
            BodyPart::Bytes(b) => json!({ "bytes": { "__b64": base64::engine::general_purpose::STANDARD.encode(b) } }),
            BodyPart::File(f) => json!({ "file": f }),
        })
        .collect();
    json!({ "raw": raw })
}

/// Event details of a request for a listener with `spec`.
pub fn details(stage: Stage, r: &NetRequest, spec: &Spec) -> Value {
    let mut d = Map::new();
    d.insert("requestId".into(), json!(r.request_id));
    d.insert("url".into(), json!(r.url));
    d.insert("method".into(), json!(r.method));
    d.insert("frameId".into(), json!(r.frame_id));
    d.insert("parentFrameId".into(), json!(r.parent_frame_id));
    d.insert("tabId".into(), json!(r.tab_id));
    d.insert("type".into(), json!(r.resource_type));
    d.insert("timeStamp".into(), json!(r.time_stamp));
    if let Some(i) = &r.initiator {
        d.insert("initiator".into(), json!(i));
    }
    if let Some(id) = &r.document_id {
        d.insert("documentId".into(), json!(id));
    }
    d.insert("documentLifecycle".into(), json!("active"));
    d.insert("frameType".into(), json!(if r.parent_frame_id < 0 && r.frame_id == 0 { "outermost_frame" } else { "sub_frame" }));
    let response = |d: &mut Map<String, Value>| {
        d.insert("statusCode".into(), json!(r.status_code));
        d.insert("statusLine".into(), json!(r.status_line));
        if spec.response_headers {
            d.insert("responseHeaders".into(), headers_json(&r.response_headers, spec.extra_headers, is_restricted_response_header));
        }
    };
    let origin = |d: &mut Map<String, Value>| {
        if let Some(ip) = &r.ip {
            d.insert("ip".into(), json!(ip));
        }
        d.insert("fromCache".into(), json!(r.from_cache));
    };
    match stage {
        Stage::BeforeRequest => {
            if spec.request_body && !r.body.is_empty() {
                let ct = r.request_headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type")).map(|(_, v)| v.as_str()).unwrap_or("");
                d.insert("requestBody".into(), body_json(&r.body, ct));
            }
        }
        Stage::BeforeSendHeaders | Stage::SendHeaders => {
            if spec.request_headers {
                d.insert("requestHeaders".into(), headers_json(&r.request_headers, spec.extra_headers, is_restricted_request_header));
            }
        }
        Stage::HeadersReceived => response(&mut d),
        Stage::ResponseStarted | Stage::Completed => {
            origin(&mut d);
            response(&mut d);
        }
        Stage::BeforeRedirect => {
            origin(&mut d);
            response(&mut d);
            d.insert("redirectUrl".into(), json!(r.redirect_url.clone().unwrap_or_default()));
        }
        Stage::ErrorOccurred => {
            origin(&mut d);
            d.insert("error".into(), json!(r.error.clone().unwrap_or_else(|| "net::ERR_FAILED".into())));
        }
    }
    Value::Object(d)
}

#[derive(Debug, Clone)]
struct Listener {
    ext: String,
    ctx: String,
    id: String,
    stage: Stage,
    filter: RequestFilter,
    spec: Spec,
}

/// What blocking listeners decided, merged.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetDecision {
    pub cancel: bool,
    pub redirect_url: Option<String>,
    pub request_headers: Option<Vec<(String, String)>>,
    pub response_headers: Option<Vec<(String, String)>>,
}

impl NetDecision {
    pub fn is_noop(&self) -> bool {
        *self == NetDecision::default()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum NetStep {
    /// Nothing to wait for.
    Continue,
    /// Blocking listeners were asked; the decision arrives with this key.
    Wait(String),
}

#[derive(Debug, Clone)]
struct Answer {
    ext: String,
    rank: u32,
    cancel: bool,
    redirect: Option<String>,
    headers: Option<Vec<(String, String)>>,
}

struct Pending {
    stage: Stage,
    req: NetRequest,
    expected: HashSet<(String, String)>,
    answers: Vec<Answer>,
    ranks: HashMap<String, u32>,
}

pub struct WebRequestHub {
    emitter: Arc<dyn Emitter>,
    listeners: Vec<Listener>,
    pending: HashMap<String, Pending>,
    next_key: u64,
    quota: HashMap<String, Vec<u64>>,
}

fn parse_headers(v: &Value) -> Option<Vec<(String, String)>> {
    let list = v.as_array()?;
    let mut out = Vec::new();
    for h in list {
        let name = h.get("name")?.as_str()?.to_string();
        let value = match (h.get("value").and_then(|x| x.as_str()), h.get("binaryValue").and_then(|x| x.as_array())) {
            (Some(s), _) => s.to_string(),
            (None, Some(b)) => String::from_utf8_lossy(&b.iter().filter_map(|n| n.as_u64().map(|n| n as u8)).collect::<Vec<u8>>()).into_owned(),
            _ => return None,
        };
        out.push((name, value));
    }
    Some(out)
}

/// Applies the changes `new` makes to `original` on top of `current` (names are case insensitive).
fn merge_headers(original: &[(String, String)], new: &[(String, String)], current: &mut Vec<(String, String)>) {
    let has = |l: &[(String, String)], k: &str| l.iter().any(|(n, _)| n.eq_ignore_ascii_case(k));
    for (k, _) in original {
        if !has(new, k) {
            current.retain(|(n, _)| !n.eq_ignore_ascii_case(k));
        }
    }
    for (k, v) in new {
        if !original.iter().any(|(ok, ov)| ok.eq_ignore_ascii_case(k) && ov == v) {
            current.retain(|(n, _)| !n.eq_ignore_ascii_case(k));
        }
    }
    for (k, v) in new {
        if !original.iter().any(|(ok, ov)| ok.eq_ignore_ascii_case(k) && ov == v) {
            current.push((k.clone(), v.clone()));
        }
    }
}

impl WebRequestHub {
    pub fn new(emitter: Arc<dyn Emitter>) -> Self {
        WebRequestHub { emitter, listeners: vec![], pending: HashMap::new(), next_key: 0, quota: HashMap::new() }
    }

    /// Bit mask of the stages somebody listens to (0: the web layer can skip every hook).
    pub fn wanted(&self) -> u32 {
        self.listeners.iter().fold(0, |m, l| m | l.stage.bit())
    }

    /// Extensions with a listener for `stage` (the host computes their access before dispatching).
    pub fn listener_exts(&self, stage: Stage) -> Vec<String> {
        let mut v: Vec<String> = self.listeners.iter().filter(|l| l.stage == stage).map(|l| l.ext.clone()).collect();
        v.sort();
        v.dedup();
        v
    }

    pub fn listener_count(&self) -> usize {
        self.listeners.len()
    }

    /// `webRequest.__addListener([{ event, id, filter, extraInfoSpec }])` from a context.
    pub fn add_listener(&mut self, ext: &str, ctx: &str, arg: &Value, may_block: bool) -> ApiResult<()> {
        let event = arg.get("event").and_then(|e| e.as_str()).unwrap_or("");
        let stage = Stage::from_event(event).ok_or_else(|| ApiError::new(format!("Unknown webRequest event: {event}")))?;
        let id = arg.get("id").and_then(|e| e.as_str()).ok_or_else(|| ApiError::new("Invalid listener id."))?.to_string();
        let filter = RequestFilter::parse(arg.get("filter").unwrap_or(&Value::Null))?;
        let spec = parse_spec(stage, arg.get("extraInfoSpec").unwrap_or(&Value::Null), may_block)?;
        self.listeners.retain(|l| !(l.ctx == ctx && l.id == id));
        self.listeners.push(Listener { ext: ext.to_string(), ctx: ctx.to_string(), id, stage, filter, spec });
        Ok(())
    }

    pub fn remove_listener(&mut self, ctx: &str, id: &str) -> Vec<(String, NetDecision)> {
        self.listeners.retain(|l| !(l.ctx == ctx && l.id == id));
        self.forget_expected(|c, i| c == ctx && i == id)
    }

    /// A context went away: its listeners will never answer.
    pub fn context_gone(&mut self, ctx: &str) -> Vec<(String, NetDecision)> {
        self.listeners.retain(|l| l.ctx != ctx);
        self.forget_expected(|c, _| c == ctx)
    }

    pub fn extension_gone(&mut self, ext: &str) {
        self.listeners.retain(|l| l.ext != ext);
        for p in self.pending.values_mut() {
            p.expected.retain(|(c, _)| !c.starts_with(&format!("{ext}:")));
        }
    }

    fn forget_expected(&mut self, gone: impl Fn(&str, &str) -> bool) -> Vec<(String, NetDecision)> {
        let keys: Vec<String> = self.pending.keys().cloned().collect();
        let mut out = vec![];
        for k in keys {
            let done = match self.pending.get_mut(&k) {
                Some(p) => {
                    p.expected.retain(|(c, i)| !gone(c, i));
                    p.expected.is_empty()
                }
                None => false,
            };
            if done {
                if let Some(d) = self.finish(&k) {
                    out.push((k, d));
                }
            }
        }
        out
    }

    /// Sends `stage` of `req` to the matching listeners. `access` gives an extension's host access; `rank` orders extensions
    /// (a larger number wins conflicts, like a later install in Chrome).
    pub fn dispatch(&mut self, stage: Stage, req: &NetRequest, access: &dyn Fn(&str) -> Option<Access>, rank: &dyn Fn(&str) -> u32) -> NetStep {
        let mut expected = HashSet::new();
        let mut ranks = HashMap::new();
        let key = format!("signet-net-{}", self.next_key + 1);
        let mut sent = vec![];
        for l in self.listeners.iter().filter(|l| l.stage == stage) {
            if !l.filter.matches(req) || !access(&l.ext).is_some_and(|a| can_access_url(&a, &l.ext, &req.url)) {
                continue;
            }
            let block = l.spec.blocking && stage.can_block();
            let mut args = vec![json!(l.id), details(stage, req, &l.spec)];
            if block {
                args.push(json!(key));
                expected.insert((l.ctx.clone(), l.id.clone()));
                ranks.insert(l.ext.clone(), rank(&l.ext));
            }
            sent.push((l.ext.clone(), args));
        }
        for (ext, args) in sent {
            self.emitter.emit(&ext, stage.event(), args, false, false);
        }
        if expected.is_empty() {
            return NetStep::Continue;
        }
        self.next_key += 1;
        self.pending.insert(key.clone(), Pending { stage, req: req.clone(), expected, answers: vec![], ranks });
        NetStep::Wait(key)
    }

    /// A listener's answer (`null` or `{}` for none). Returns the merged decision once every listener answered.
    pub fn respond(&mut self, ext: &str, ctx: &str, id: &str, key: &str, response: &Value) -> Option<NetDecision> {
        let p = self.pending.get_mut(key)?;
        if !p.expected.remove(&(ctx.to_string(), id.to_string())) {
            return None;
        }
        let stage = p.stage;
        let get = |k: &str| response.get(k);
        let cancel = get("cancel").and_then(|c| c.as_bool()).unwrap_or(false);
        let redirect = get("redirectUrl").and_then(|u| u.as_str()).filter(|u| stage != Stage::BeforeSendHeaders && url::Url::parse(u).is_ok()).map(String::from);
        let headers = match stage {
            Stage::BeforeSendHeaders => get("requestHeaders").and_then(parse_headers),
            Stage::HeadersReceived => get("responseHeaders").and_then(parse_headers),
            _ => None,
        };
        let rank = p.ranks.get(ext).copied().unwrap_or(0);
        if cancel || redirect.is_some() || headers.is_some() {
            p.answers.push(Answer { ext: ext.to_string(), rank, cancel, redirect, headers });
        }
        if p.expected.is_empty() { self.finish(key) } else { None }
    }

    /// Gives up waiting: merges what arrived.
    pub fn expire(&mut self, key: &str) -> Option<NetDecision> {
        self.finish(key)
    }

    fn finish(&mut self, key: &str) -> Option<NetDecision> {
        let mut p = self.pending.remove(key)?;
        p.answers.sort_by_key(|a| a.rank);
        let mut d = NetDecision::default();
        let mut ignored: Vec<(String, &str)> = vec![];
        d.cancel = p.answers.iter().any(|a| a.cancel);
        let action = if p.stage == Stage::BeforeSendHeaders { "request_headers" } else { "response_headers" };
        if d.cancel {
            for a in p.answers.iter().filter(|a| !a.cancel) {
                if a.redirect.is_some() {
                    ignored.push((a.ext.clone(), "redirect"));
                }
                if a.headers.is_some() {
                    ignored.push((a.ext.clone(), action));
                }
            }
        } else {
            let winner = p.answers.iter().rev().find(|a| a.redirect.is_some()).cloned();
            if let Some(w) = &winner {
                d.redirect_url = w.redirect.clone();
                for a in p.answers.iter().filter(|a| a.redirect.is_some() && a.ext != w.ext) {
                    ignored.push((a.ext.clone(), "redirect"));
                }
            }
            let original = if p.stage == Stage::BeforeSendHeaders { &p.req.request_headers } else { &p.req.response_headers };
            let mut current = original.clone();
            let mut touched: HashMap<String, String> = HashMap::new();
            let mut any = false;
            for a in &p.answers {
                let Some(h) = &a.headers else { continue };
                any = true;
                merge_headers(original, h, &mut current);
                for (k, v) in h.iter().filter(|(k, v)| !original.iter().any(|(ok, ov)| ok.eq_ignore_ascii_case(k) && ov == v)) {
                    let name = k.to_ascii_lowercase();
                    if let Some(prev) = touched.insert(name, a.ext.clone()) {
                        if prev != a.ext && !ignored.iter().any(|(e, _)| *e == prev) {
                            let _ = v;
                            ignored.push((prev, action));
                        }
                    }
                }
            }
            if any {
                if p.stage == Stage::BeforeSendHeaders { d.request_headers = Some(current) } else { d.response_headers = Some(current) }
            }
        }
        for (ext, what) in ignored {
            self.emitter.emit(&ext, "webRequest.onActionIgnored", vec![json!({ "action": what, "requestId": p.req.request_id })], false, false);
        }
        if let Some(to) = &d.redirect_url {
            // Chrome reports an extension redirect as an internal 307.
            let mut r = p.req.clone();
            r.status_code = 307;
            r.status_line = "HTTP/1.1 307 Internal Redirect".into();
            r.redirect_url = Some(to.clone());
            let access = |_: &str| Some(Access { permissions: vec![], origins: vec!["<all_urls>".into()] });
            // The redirect event goes to listeners of the extensions that were asked (they hold host access already).
            let _ = self.dispatch(Stage::BeforeRedirect, &r, &access, &|_| 0);
        }
        Some(d)
    }

    /// `handlerBehaviorChanged`: true when the call is within the quota.
    pub fn handler_behavior_changed(&mut self, ext: &str, now_ms: u64) -> ApiResult<()> {
        let calls = self.quota.entry(ext.to_string()).or_default();
        calls.retain(|t| now_ms.saturating_sub(*t) < QUOTA_WINDOW_MS);
        if calls.len() >= MAX_HANDLER_BEHAVIOR_CHANGED_CALLS_PER_10_MINUTES {
            return Err(ApiError::new("This request exceeds the MAX_HANDLER_BEHAVIOR_CHANGED_CALLS_PER_10_MINUTES quota."));
        }
        calls.push(now_ms);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Outbox;

    fn req(url: &str, ty: &str, tab: i64) -> NetRequest {
        NetRequest {
            request_id: "1".into(), url: url.into(), method: "GET".into(), resource_type: ty.into(), tab_id: tab, window_id: 1,
            frame_id: 0, parent_frame_id: -1, time_stamp: 5.0,
            request_headers: vec![("User-Agent".into(), "x".into()), ("Cookie".into(), "a=b".into())],
            response_headers: vec![("Content-Type".into(), "text/html".into()), ("Set-Cookie".into(), "z=1".into())],
            status_code: 200, status_line: "HTTP/1.1 200 OK".into(), ..Default::default()
        }
    }
    fn all(_: &str) -> Option<Access> {
        Some(Access { permissions: vec![], origins: vec!["<all_urls>".into()] })
    }
    fn setup() -> (WebRequestHub, Arc<Outbox>) {
        let out = Arc::new(Outbox::new());
        (WebRequestHub::new(out.clone()), out)
    }
    fn add(h: &mut WebRequestHub, ext: &str, ctx: &str, id: &str, ev: &str, filter: Value, spec: Value) -> ApiResult<()> {
        h.add_listener(ext, ctx, &json!({ "event": ev, "id": id, "filter": filter, "extraInfoSpec": spec }), true)
    }

    #[test]
    fn stages_map_names_and_allowed_specs() {
        assert_eq!(Stage::from_event("onBeforeRequest"), Some(Stage::BeforeRequest));
        assert_eq!(Stage::from_event("webRequest.onCompleted"), Some(Stage::Completed));
        assert_eq!(Stage::from_event("webRequest.onAuthRequired"), None);
        assert!(Stage::HeadersReceived.can_block() && !Stage::Completed.can_block());
        assert!(parse_spec(Stage::SendHeaders, &json!(["blocking"]), true).is_err());
        assert_eq!(parse_spec(Stage::BeforeRequest, &json!(["blocking"]), false).unwrap_err().0, BLOCKING_DENIED);
        assert!(parse_spec(Stage::BeforeRequest, &json!(["blocking", "requestBody"]), true).unwrap().request_body);
    }

    #[test]
    fn filters_check_urls_types_tab_and_window() {
        let f = RequestFilter::parse(&json!({ "urls": ["*://*.a.test/*"], "types": ["script"], "tabId": 3, "windowId": 1 })).unwrap();
        assert!(f.matches(&req("https://x.a.test/p.js", "script", 3)));
        assert!(!f.matches(&req("https://x.a.test/p.js", "image", 3)));
        assert!(!f.matches(&req("https://x.a.test/p.js", "script", 4)));
        assert!(!f.matches(&req("https://b.test/p.js", "script", 3)));
        assert!(RequestFilter::parse(&json!({})).is_err());
        assert!(RequestFilter::parse(&json!({ "urls": ["nope"] })).unwrap_err().0.contains("Invalid url pattern 'nope'"));
        assert!(RequestFilter::parse(&json!({ "urls": ["<all_urls>"], "types": ["bad"] })).is_err());
    }

    #[test]
    fn details_hide_restricted_headers_without_extra_headers() {
        let r = req("https://a.test/", "xmlhttprequest", 1);
        let plain = Spec { request_headers: true, response_headers: true, ..Default::default() };
        let d = details(Stage::BeforeSendHeaders, &r, &plain);
        assert_eq!(d["requestHeaders"], json!([{ "name": "User-Agent", "value": "x" }]));
        let extra = Spec { request_headers: true, extra_headers: true, ..Default::default() };
        assert_eq!(details(Stage::SendHeaders, &r, &extra)["requestHeaders"].as_array().map(|a| a.len()), Some(2));
        assert_eq!(details(Stage::HeadersReceived, &r, &plain)["responseHeaders"].as_array().map(|a| a.len()), Some(1));
        assert!(details(Stage::BeforeRequest, &r, &plain).get("requestHeaders").is_none());
        assert_eq!(details(Stage::ErrorOccurred, &r, &plain)["error"], "net::ERR_FAILED");
        assert_eq!(d["frameType"], "outermost_frame");
    }

    #[test]
    fn request_bodies_come_as_form_data_or_raw() {
        let mut r = req("https://a.test/", "xmlhttprequest", 1);
        r.method = "POST".into();
        r.request_headers = vec![("Content-Type".into(), "application/x-www-form-urlencoded".into())];
        r.body = vec![BodyPart::Bytes(b"a=1&a=2&b=x%20y".to_vec())];
        let spec = Spec { request_body: true, ..Default::default() };
        assert_eq!(details(Stage::BeforeRequest, &r, &spec)["requestBody"]["formData"], json!({ "a": ["1", "2"], "b": ["x y"] }));
        r.request_headers.clear();
        r.body = vec![BodyPart::Bytes(vec![1, 2]), BodyPart::File("/tmp/f".into())];
        let raw = details(Stage::BeforeRequest, &r, &spec)["requestBody"]["raw"].clone();
        assert_eq!(raw[0]["bytes"]["__b64"], "AQI=");
        assert_eq!(raw[1]["file"], "/tmp/f");
    }

    #[test]
    fn observers_get_events_per_listener_and_blocking_waits() {
        let (mut h, out) = setup();
        add(&mut h, "e1", "e1:c", "a", "webRequest.onBeforeRequest", json!({ "urls": ["<all_urls>"] }), json!([])).unwrap();
        add(&mut h, "e2", "e2:c", "b", "webRequest.onBeforeRequest", json!({ "urls": ["*://other.test/*"] }), json!([])).unwrap();
        assert_eq!(h.wanted(), Stage::BeforeRequest.bit());
        let step = h.dispatch(Stage::BeforeRequest, &req("https://a.test/", "script", 1), &all, &|_| 0);
        assert_eq!(step, NetStep::Continue);
        let ev = out.drain();
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].extension_id.as_str(), ev[0].name.as_str(), ev[0].args[0].clone(), ev[0].args.len()), ("e1", "webRequest.onBeforeRequest", json!("a"), 2));
        add(&mut h, "e1", "e1:c", "c", "webRequest.onBeforeRequest", json!({ "urls": ["<all_urls>"] }), json!(["blocking"])).unwrap();
        let NetStep::Wait(key) = h.dispatch(Stage::BeforeRequest, &req("https://a.test/", "script", 1), &all, &|_| 0) else { panic!("should wait") };
        assert_eq!(out.drain().last().map(|e| e.args.len()), Some(3));
        let d = h.respond("e1", "e1:c", "c", &key, &json!({ "cancel": true })).unwrap();
        assert!(d.cancel);
    }

    #[test]
    fn host_access_is_required() {
        let (mut h, out) = setup();
        add(&mut h, "e1", "e1:c", "a", "webRequest.onCompleted", json!({ "urls": ["<all_urls>"] }), json!([])).unwrap();
        let none = |_: &str| Some(Access::default());
        h.dispatch(Stage::Completed, &req("https://a.test/", "script", 1), &none, &|_| 0);
        assert!(out.drain().is_empty());
    }

    #[test]
    fn merge_follows_precedence_and_reports_ignored_actions() {
        let (mut h, out) = setup();
        for (ext, rank) in [("low", 1), ("high", 2)] {
            add(&mut h, ext, &format!("{ext}:c"), "x", "webRequest.onBeforeRequest", json!({ "urls": ["<all_urls>"] }), json!(["blocking"])).unwrap();
            let _ = rank;
        }
        let rank = |e: &str| if e == "high" { 2 } else { 1 };
        let NetStep::Wait(key) = h.dispatch(Stage::BeforeRequest, &req("https://a.test/", "script", 1), &all, &rank) else { panic!() };
        out.drain();
        assert!(h.respond("low", "low:c", "x", &key, &json!({ "redirectUrl": "https://low.test/" })).is_none());
        let d = h.respond("high", "high:c", "x", &key, &json!({ "redirectUrl": "https://high.test/" })).unwrap();
        assert_eq!(d.redirect_url.as_deref(), Some("https://high.test/"));
        let ev = out.drain();
        assert!(ev.iter().any(|e| e.extension_id == "low" && e.name == "webRequest.onActionIgnored" && e.args[0]["action"] == "redirect"));
    }

    #[test]
    fn header_changes_merge_and_cancel_wins() {
        let (mut h, _out) = setup();
        add(&mut h, "e1", "e1:c", "x", "webRequest.onBeforeSendHeaders", json!({ "urls": ["<all_urls>"] }), json!(["blocking", "requestHeaders", "extraHeaders"])).unwrap();
        let r = req("https://a.test/", "script", 1);
        let NetStep::Wait(key) = h.dispatch(Stage::BeforeSendHeaders, &r, &all, &|_| 0) else { panic!() };
        let d = h.respond("e1", "e1:c", "x", &key, &json!({ "requestHeaders": [{ "name": "User-Agent", "value": "y" }, { "name": "X-New", "value": "1" }] })).unwrap();
        let hs = d.request_headers.unwrap();
        assert!(hs.contains(&("User-Agent".into(), "y".into())) && hs.contains(&("X-New".into(), "1".into())));
        assert!(!hs.iter().any(|(k, _)| k == "Cookie"));
        let NetStep::Wait(key) = h.dispatch(Stage::BeforeSendHeaders, &r, &all, &|_| 0) else { panic!() };
        assert!(h.respond("e1", "e1:c", "x", &key, &json!({ "cancel": true, "requestHeaders": [] })).unwrap().cancel);
    }

    #[test]
    fn a_context_that_goes_away_settles_the_request() {
        let (mut h, _out) = setup();
        add(&mut h, "e1", "e1:c", "x", "webRequest.onBeforeRequest", json!({ "urls": ["<all_urls>"] }), json!(["blocking"])).unwrap();
        let NetStep::Wait(key) = h.dispatch(Stage::BeforeRequest, &req("https://a.test/", "script", 1), &all, &|_| 0) else { panic!() };
        let done = h.context_gone("e1:c");
        assert_eq!(done, vec![(key.clone(), NetDecision::default())]);
        assert_eq!(h.wanted(), 0);
        assert!(h.expire(&key).is_none());
    }

    #[test]
    fn handler_behavior_changed_is_rate_limited() {
        let (mut h, _) = setup();
        for _ in 0..MAX_HANDLER_BEHAVIOR_CHANGED_CALLS_PER_10_MINUTES {
            assert!(h.handler_behavior_changed("e", 1000).is_ok());
        }
        assert!(h.handler_behavior_changed("e", 1000).unwrap_err().0.contains("MAX_HANDLER_BEHAVIOR_CHANGED_CALLS_PER_10_MINUTES"));
        assert!(h.handler_behavior_changed("other", 1000).is_ok());
        assert!(h.handler_behavior_changed("e", 1000 + QUOTA_WINDOW_MS + 1).is_ok());
    }
}
