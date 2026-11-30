//! Network stages for `chrome.webRequest`: the resource request handler reports each stage of a request to one hook.
//!
//! Nothing is built unless the app asked for the stage ([`set_net_stages`]): the hot path of every request is one atomic load.
//! The hook runs on the CEF IO thread (like the request filter): it may wait for blocking listeners, but only briefly.
//!
//! What CEF allows: request headers can be changed (before the network stack adds its own), a request can be cancelled or
//! redirected before it is sent, a response can only be redirected (not rewritten), so blocking `onHeadersReceived`
//! answers other than a redirect have no effect.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};

use cef::*;

use crate::types::{ResourceType, ViewId};

/// Stages in the order of `signet_extensions::webrequest::Stage::ALL` (the bit of a stage is the same in both).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetStage {
    BeforeRequest,
    BeforeSendHeaders,
    SendHeaders,
    HeadersReceived,
    ResponseStarted,
    BeforeRedirect,
    Completed,
    ErrorOccurred,
}

impl NetStage {
    pub fn bit(self) -> u32 {
        1 << (self as u32)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum NetBody {
    Bytes(Vec<u8>),
    File(String),
}

/// One stage of one request.
#[derive(Clone, Debug)]
pub struct NetEvent {
    pub stage: NetStage,
    pub view: ViewId,
    pub request_id: u64,
    pub url: String,
    pub method: String,
    pub resource_type: ResourceType,
    pub initiator: String,
    /// CEF frame identifier, empty when the request has no frame.
    pub frame_id: String,
    pub is_main_frame: bool,
    pub parent_frame_id: Option<String>,
    pub request_headers: Vec<(String, String)>,
    pub response_headers: Vec<(String, String)>,
    pub status: i32,
    pub status_line: String,
    pub redirect_url: Option<String>,
    /// `net::ERR_*` for [`NetStage::ErrorOccurred`].
    pub error: Option<String>,
    pub body: Vec<NetBody>,
}

/// What the hook decided.
#[derive(Clone, Debug, PartialEq)]
pub enum NetAnswer {
    Continue,
    Cancel,
    Redirect(String),
    /// Replace the request headers (only meaningful before the request is sent).
    RequestHeaders(Vec<(String, String)>),
}

pub type NetHookFn = dyn Fn(&NetEvent) -> NetAnswer + Send + Sync;

static HOOK: RwLock<Option<Arc<NetHookFn>>> = RwLock::new(None);
static STAGES: AtomicU32 = AtomicU32::new(0);

/// Installs the hook that receives the stages enabled with [`set_net_stages`].
pub fn set_net_hook(f: impl Fn(&NetEvent) -> NetAnswer + Send + Sync + 'static) {
    if let Ok(mut g) = HOOK.write() {
        *g = Some(Arc::new(f) as Arc<NetHookFn>);
    }
}

/// Which stages the hook wants (bit mask of [`NetStage::bit`]); 0 turns everything off.
pub fn set_net_stages(mask: u32) {
    STAGES.store(mask, Ordering::Relaxed);
}

pub(crate) fn wants(stage: NetStage) -> bool {
    STAGES.load(Ordering::Relaxed) & stage.bit() != 0
}

pub(crate) fn any_wanted() -> bool {
    STAGES.load(Ordering::Relaxed) != 0
}

fn call(ev: &NetEvent) -> NetAnswer {
    match HOOK.read().ok().and_then(|g| g.clone()) {
        Some(f) => f(ev),
        None => NetAnswer::Continue,
    }
}

impl ResourceType {
    /// Name used by `chrome.webRequest` (`main_frame`, `xmlhttprequest`...).
    pub fn web_request_name(&self) -> &'static str {
        match self {
            Self::MainFrame => "main_frame",
            Self::SubFrame => "sub_frame",
            Self::Stylesheet => "stylesheet",
            Self::Script => "script",
            Self::Image | Self::Favicon => "image",
            Self::Font => "font",
            Self::Object | Self::PluginResource => "object",
            Self::Media => "media",
            Self::Xhr => "xmlhttprequest",
            Self::Ping => "ping",
            Self::CspReport => "csp_report",
            Self::SubResource | Self::Worker | Self::SharedWorker | Self::ServiceWorker | Self::Prefetch | Self::Other => "other",
        }
    }
}

/// Chrome's name of a network error code (`net::ERR_NAME_NOT_RESOLVED`).
pub fn net_error_name(code: i32) -> String {
    let name = match code {
        -2 => "FAILED",
        -3 => "ABORTED",
        -4 => "INVALID_ARGUMENT",
        -6 => "FILE_NOT_FOUND",
        -7 => "TIMED_OUT",
        -10 => "ACCESS_DENIED",
        -20 => "BLOCKED_BY_CLIENT",
        -21 => "NETWORK_CHANGED",
        -22 => "BLOCKED_BY_ADMINISTRATOR",
        -100 => "CONNECTION_CLOSED",
        -101 => "CONNECTION_RESET",
        -102 => "CONNECTION_REFUSED",
        -103 => "CONNECTION_ABORTED",
        -104 => "CONNECTION_FAILED",
        -105 => "NAME_NOT_RESOLVED",
        -106 => "INTERNET_DISCONNECTED",
        -107 => "SSL_PROTOCOL_ERROR",
        -109 => "ADDRESS_UNREACHABLE",
        -118 => "CONNECTION_TIMED_OUT",
        -137 => "NAME_RESOLUTION_FAILED",
        -200 => "CERT_COMMON_NAME_INVALID",
        -201 => "CERT_DATE_INVALID",
        -202 => "CERT_AUTHORITY_INVALID",
        -324 => "EMPTY_RESPONSE",
        -310 => "TOO_MANY_REDIRECTS",
        _ => "FAILED",
    };
    format!("net::ERR_{name}")
}

fn s(u: &CefStringUserfree) -> String {
    CefString::from(u).to_string()
}

fn request_headers(r: &Request) -> Vec<(String, String)> {
    let mut map = CefStringMultimap::new();
    r.header_map(Some(&mut map));
    map.into_iter().flat_map(|(k, vs)| vs.into_iter().map(move |v| (k.clone(), v))).collect()
}

fn response_headers(r: &Response) -> Vec<(String, String)> {
    let mut map = CefStringMultimap::new();
    r.header_map(Some(&mut map));
    map.into_iter().flat_map(|(k, vs)| vs.into_iter().map(move |v| (k.clone(), v))).collect()
}

const MAX_BODY: usize = 1 << 20;

fn body_of(r: &Request) -> Vec<NetBody> {
    let Some(post) = r.post_data() else { return vec![] };
    let mut els: Vec<Option<PostDataElement>> = Vec::new();
    post.elements(Some(&mut els));
    let mut out = Vec::new();
    let mut total = 0usize;
    for el in els.into_iter().flatten() {
        if *el.get_type().as_ref() == sys::cef_postdataelement_type_t::PDE_TYPE_FILE {
            out.push(NetBody::File(s(&el.file())));
        } else if *el.get_type().as_ref() == sys::cef_postdataelement_type_t::PDE_TYPE_BYTES {
            let n = el.bytes_count().min(MAX_BODY.saturating_sub(total));
            let mut buf = vec![0u8; n];
            if n > 0 {
                el.bytes(n, buf.as_mut_ptr());
            }
            total += n;
            out.push(NetBody::Bytes(buf));
        }
    }
    out
}

fn base(stage: NetStage, view: ViewId, initiator: &str, frame: Option<&Frame>, request: &Request) -> NetEvent {
    let rt = ResourceType::from_raw(request.resource_type().as_ref().clone() as i32);
    NetEvent {
        stage,
        view,
        request_id: request.identifier(),
        url: crate::extension::from_nav(&s(&request.url())),
        method: s(&request.method()),
        resource_type: rt,
        initiator: crate::extension::from_nav(initiator),
        frame_id: frame.map(|f| s(&f.identifier())).unwrap_or_default(),
        is_main_frame: rt == ResourceType::MainFrame || frame.is_some_and(|f| f.is_main() == 1),
        parent_frame_id: frame.and_then(|f| f.parent()).map(|p| s(&p.identifier())),
        request_headers: vec![],
        response_headers: vec![],
        status: 0,
        status_line: String::new(),
        redirect_url: None,
        error: None,
        body: vec![],
    }
}

fn apply_request_headers(request: &Request, headers: &[(String, String)]) {
    let mut map = CefStringMultimap::new();
    for (k, v) in headers {
        map.append(k, v);
    }
    request.set_header_map(Some(&mut map));
}

/// Stages before the request is sent. Returns `Cancel` or `Redirect` when a listener decided so; header changes are applied
/// to `request` here.
pub(crate) fn before_request(view: ViewId, initiator: &str, frame: Option<&Frame>, request: &Request) -> Option<NetAnswer> {
    let want = [NetStage::BeforeRequest, NetStage::BeforeSendHeaders, NetStage::SendHeaders].into_iter().any(wants);
    if !want {
        return None;
    }
    let headers = request_headers(request);
    if wants(NetStage::BeforeRequest) {
        let mut ev = base(NetStage::BeforeRequest, view, initiator, frame, request);
        ev.request_headers = headers.clone();
        ev.body = body_of(request);
        match call(&ev) {
            a @ (NetAnswer::Cancel | NetAnswer::Redirect(_)) => return Some(a),
            _ => {}
        }
    }
    let mut headers = headers;
    if wants(NetStage::BeforeSendHeaders) {
        let mut ev = base(NetStage::BeforeSendHeaders, view, initiator, frame, request);
        ev.request_headers = headers.clone();
        match call(&ev) {
            NetAnswer::Cancel => return Some(NetAnswer::Cancel),
            NetAnswer::RequestHeaders(h) => {
                apply_request_headers(request, &h);
                headers = h;
            }
            _ => {}
        }
    }
    if wants(NetStage::SendHeaders) {
        let mut ev = base(NetStage::SendHeaders, view, initiator, frame, request);
        ev.request_headers = headers;
        call(&ev);
    }
    None
}

/// A response arrived (every resource type). Returns a URL to load instead when a blocking `onHeadersReceived` redirects.
pub(crate) fn response(view: ViewId, initiator: &str, frame: Option<&Frame>, request: &Request, response: &Response) -> Option<String> {
    let want = [NetStage::HeadersReceived, NetStage::ResponseStarted].into_iter().any(wants);
    if !want {
        return None;
    }
    let mut ev = base(NetStage::HeadersReceived, view, initiator, frame, request);
    ev.request_headers = request_headers(request);
    ev.response_headers = response_headers(response);
    ev.status = response.status();
    ev.status_line = format!("HTTP/1.1 {} {}", ev.status, s(&response.status_text())).trim_end().to_string();
    if wants(NetStage::HeadersReceived) {
        if let NetAnswer::Redirect(to) = call(&ev) {
            return Some(to);
        }
    }
    if wants(NetStage::ResponseStarted) {
        ev.stage = NetStage::ResponseStarted;
        call(&ev);
    }
    None
}

pub(crate) fn redirect(view: ViewId, initiator: &str, frame: Option<&Frame>, request: &Request, response: &Response, new_url: &str) {
    if !wants(NetStage::BeforeRedirect) {
        return;
    }
    let mut ev = base(NetStage::BeforeRedirect, view, initiator, frame, request);
    ev.request_headers = request_headers(request);
    ev.response_headers = response_headers(response);
    ev.status = response.status();
    ev.status_line = format!("HTTP/1.1 {} {}", ev.status, s(&response.status_text())).trim_end().to_string();
    ev.redirect_url = Some(crate::extension::from_nav(new_url));
    call(&ev);
}

/// The load ended: `Completed` or, with a network error, `ErrorOccurred`.
pub(crate) fn complete(view: ViewId, initiator: &str, frame: Option<&Frame>, request: &Request, response: Option<&Response>, ok: bool) {
    let stage = if ok { NetStage::Completed } else { NetStage::ErrorOccurred };
    if !wants(stage) {
        return;
    }
    let mut ev = base(stage, view, initiator, frame, request);
    if let Some(r) = response {
        ev.response_headers = response_headers(r);
        ev.status = r.status();
        ev.status_line = format!("HTTP/1.1 {} {}", ev.status, s(&r.status_text())).trim_end().to_string();
        if !ok {
            ev.error = Some(net_error_name(r.error().as_ref().clone() as i32));
        }
    } else if !ok {
        ev.error = Some(net_error_name(-2));
    }
    call(&ev);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_bits_follow_the_declaration_order() {
        assert_eq!(NetStage::BeforeRequest.bit(), 1);
        assert_eq!(NetStage::SendHeaders.bit(), 4);
        assert_eq!(NetStage::ErrorOccurred.bit(), 128);
    }

    #[test]
    fn resource_types_use_webrequest_names() {
        assert_eq!(ResourceType::Xhr.web_request_name(), "xmlhttprequest");
        assert_eq!(ResourceType::Favicon.web_request_name(), "image");
        assert_eq!(ResourceType::ServiceWorker.web_request_name(), "other");
        assert_eq!(ResourceType::CspReport.web_request_name(), "csp_report");
    }

    #[test]
    fn network_errors_are_named_like_chrome() {
        assert_eq!(net_error_name(-105), "net::ERR_NAME_NOT_RESOLVED");
        assert_eq!(net_error_name(-3), "net::ERR_ABORTED");
        assert_eq!(net_error_name(-99999), "net::ERR_FAILED");
    }
}
