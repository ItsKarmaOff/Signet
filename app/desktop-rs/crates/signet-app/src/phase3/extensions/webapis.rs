//! `chrome.webRequest`, `chrome.webNavigation` and `chrome.downloads`: the glue between signet-web's hooks and the host.
//!
//! - Requests: `signet_web::set_net_hook` runs on the CEF IO thread. It asks the host (short lock), waits for blocking
//!   listeners on a channel (at most `BLOCKING_TIMEOUT_MS`) and hands the effects to the main thread, which delivers the
//!   events to the extension pages. The hook only runs while a listener exists (`WebEffect::Hooks`).
//! - Navigation: `signet_web::set_frame_hook` forwards frame events to the main thread, which tells the host.
//! - Downloads: the browser's own download path reports to the host; extension calls come back as `WebEffect`s.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use signet_core::ids::now_ms;
use signet_extensions::host::{Effect, NavEvent, WebEffect};
use signet_extensions::downloads::DownloadAction;
use signet_extensions::navigation::{error_string, is_fragment_change};
use signet_extensions::webrequest::{BodyPart, NetDecision, NetRequest, NetStep, Stage, BLOCKING_TIMEOUT_MS};
use signet_web::{DownloadProgress, DownloadRequest, DownloadState, FrameEvent, FrameEventKind, NetAnswer, NetBody, NetEvent, ViewId};

use super::bridge::frame_number;
use super::shared::Shared;
use crate::app::platform;
use crate::browser::Core;

pub enum WebItem {
    Effects(Vec<Effect>),
    Frame(FrameEvent),
}

#[derive(Default)]
pub struct FrameTrack {
    main: HashMap<ViewId, String>,
    last_url: HashMap<(ViewId, String), String>,
    /// Frames whose load started and whose commit has not been seen: the page transition.
    awaiting: HashMap<(ViewId, String), u32>,
    errored: HashSet<(ViewId, String)>,
}

/// An extension's `downloads.download()` waiting for the browser to report it: url to (item id, filename, conflict).
type PendingStart = HashMap<String, (i64, Option<String>, String)>;

#[derive(Default)]
pub struct WebShared {
    waiters: Mutex<HashMap<String, mpsc::Sender<NetDecision>>>,
    inbox: Mutex<Vec<WebItem>>,
    frames: Mutex<FrameTrack>,
    starts: Mutex<PendingStart>,
}

impl WebShared {
    fn push(&self, item: WebItem) {
        if let Ok(mut i) = self.inbox.lock() {
            i.push(item);
        }
        signet_web::post_wake(1);
    }

    fn take(&self) -> Vec<WebItem> {
        self.inbox.lock().map(|mut i| std::mem::take(&mut *i)).unwrap_or_default()
    }

    fn effects(&self, fx: Vec<Effect>) {
        if !fx.is_empty() {
            self.push(WebItem::Effects(fx));
        }
    }
}

pub fn install(shared: &Arc<Shared>) {
    let s = shared.clone();
    signet_web::set_net_hook(move |ev| super::ops_headers::dnr_net_event(&s, ev, net_event(&s, ev)));
    let s = shared.clone();
    signet_web::set_frame_hook(move |ev| s.web.push(WebItem::Frame(ev.clone())));
}

// ---------------------------------------------------------------------------------------------------------- requests

fn is_observable(url: &str) -> bool {
    ["http://", "https://", "ws://", "wss://", "ftp://", "file://"].iter().any(|p| url.starts_with(p))
}

fn build(s: &Shared, ev: &NetEvent) -> NetRequest {
    let tab = s.view_tab.read().ok().and_then(|m| m.get(&ev.view).copied());
    let frame = frame_number(&ev.frame_id, ev.is_main_frame);
    let parent = if ev.is_main_frame {
        -1
    } else {
        let main = s.web.frames.lock().ok().and_then(|f| f.main.get(&ev.view).cloned());
        match (&ev.parent_frame_id, main) {
            (Some(p), Some(m)) if *p != m => frame_number(p, false),
            _ => 0,
        }
    };
    let ws = ev.url.starts_with("ws://") || ev.url.starts_with("wss://");
    NetRequest {
        request_id: ev.request_id.to_string(),
        url: ev.url.clone(),
        method: ev.method.clone(),
        resource_type: if ws { "websocket".into() } else { ev.resource_type.web_request_name().into() },
        tab_id: tab.unwrap_or(-1),
        window_id: if tab.is_some() { 1 } else { -1 },
        frame_id: frame,
        parent_frame_id: parent,
        initiator: Some(ev.initiator.clone()).filter(|i| !i.is_empty()),
        time_stamp: now_ms() as f64,
        request_headers: ev.request_headers.clone(),
        response_headers: ev.response_headers.clone(),
        status_code: i64::from(ev.status),
        status_line: ev.status_line.clone(),
        ip: None,
        from_cache: false,
        redirect_url: ev.redirect_url.clone(),
        error: ev.error.clone(),
        body: ev.body.iter().map(|b| match b {
            NetBody::Bytes(v) => BodyPart::Bytes(v.clone()),
            NetBody::File(f) => BodyPart::File(f.clone()),
        }).collect(),
        document_id: None,
    }
}

/// Runs on the CEF IO thread.
fn net_event(s: &Shared, ev: &NetEvent) -> NetAnswer {
    if !is_observable(&ev.url) {
        return NetAnswer::Continue;
    }
    let stage = Stage::ALL[ev.stage as usize];
    let mut req = build(s, ev);
    let Some(mut host) = s.host_within(Duration::from_millis(20)) else { return NetAnswer::Continue };
    // A proxy failure is also `proxy.onProxyError`.
    if let (Some(error), true) = (ev.error.as_deref(), matches!(stage, Stage::ErrorOccurred)) {
        let fx = host.proxy_error(error, &ev.url);
        if !fx.is_empty() {
            s.web.effects(fx);
        }
    }
    let (step, fx) = host.web_request_stage(stage, &req);
    drop(host);
    let key = match step {
        NetStep::Continue => {
            s.web.effects(fx);
            return NetAnswer::Continue;
        }
        NetStep::Wait(key) => key,
    };
    let (tx, rx) = mpsc::channel();
    if let Ok(mut w) = s.web.waiters.lock() {
        w.insert(key.clone(), tx);
    }
    s.web.effects(fx);
    let decision = match rx.recv_timeout(Duration::from_millis(BLOCKING_TIMEOUT_MS)) {
        Ok(d) => d,
        Err(_) => {
            if let Ok(mut w) = s.web.waiters.lock() {
                w.remove(&key);
            }
            let Some(mut host) = s.host_within(Duration::from_millis(50)) else { return NetAnswer::Continue };
            let (d, fx) = host.web_request_timeout(&key);
            drop(host);
            s.web.effects(fx);
            d.unwrap_or_default()
        }
    };
    if decision.cancel && stage != Stage::HeadersReceived {
        // Chrome reports a cancelled request as an error.
        req.error = Some("net::ERR_BLOCKED_BY_CLIENT".into());
        if let Some(mut host) = s.host_within(Duration::from_millis(20)) {
            let (_, fx) = host.web_request_stage(Stage::ErrorOccurred, &req);
            drop(host);
            s.web.effects(fx);
        }
        return NetAnswer::Cancel;
    }
    if let Some(to) = decision.redirect_url {
        return NetAnswer::Redirect(to);
    }
    match decision.request_headers {
        Some(h) if stage == Stage::BeforeSendHeaders => NetAnswer::RequestHeaders(h),
        _ => NetAnswer::Continue,
    }
}

// ---------------------------------------------------------------------------------------------------------- main thread

impl Core {
    /// Takes what the helper threads queued (effects, frame events).
    pub(super) fn ext_drain_web(&mut self, shared: &Arc<Shared>) {
        super::isolation::tick(shared);
        for item in shared.web.take() {
            match item {
                WebItem::Effects(fx) => self.ext_apply(fx),
                WebItem::Frame(ev) => self.ext_frame_event(shared, ev),
            }
        }
    }

    pub(super) fn ext_forget_view_frames(&mut self, shared: &Arc<Shared>, view: ViewId) {
        if let Ok(mut f) = shared.web.frames.lock() {
            f.main.remove(&view);
            f.last_url.retain(|(v, _), _| *v != view);
            f.awaiting.retain(|(v, _), _| *v != view);
            f.errored.retain(|(v, _)| *v != view);
        }
    }

    fn ext_frame_event(&mut self, shared: &Arc<Shared>, ev: FrameEvent) {
        let Some(tab) = self.ext_tab_of(ev.view) else { return };
        let frame = frame_number(&ev.frame_id, ev.is_main_frame);
        let key = (ev.view, ev.frame_id.clone());
        let mut events = Vec::new();
        {
            let Ok(mut ft) = shared.web.frames.lock() else { return };
            if ev.is_main_frame {
                ft.main.insert(ev.view, ev.frame_id.clone());
            }
            let parent = if ev.is_main_frame {
                -1
            } else {
                match (&ev.parent_frame_id, ft.main.get(&ev.view)) {
                    (Some(p), Some(m)) if p != m => frame_number(p, false),
                    _ => 0,
                }
            };
            let url = ev.url.clone();
            match ev.kind {
                FrameEventKind::Start { transition } => {
                    ft.awaiting.insert(key.clone(), transition);
                    ft.errored.remove(&key);
                    events.push(NavEvent::Before { tab, frame, parent, url });
                }
                FrameEventKind::Address => {
                    let previous = ft.last_url.insert(key.clone(), url.clone());
                    if let Some(transition) = ft.awaiting.remove(&key) {
                        events.push(NavEvent::Committed { tab, frame, parent, url, transition });
                    } else if is_fragment_change(previous.as_deref(), &url) {
                        events.push(NavEvent::SameDocument { fragment: true, tab, frame, parent, url, transition: 0 });
                    } else if previous.as_deref().is_some_and(|p| p != url) {
                        events.push(NavEvent::SameDocument { fragment: false, tab, frame, parent, url, transition: 0 });
                    }
                }
                FrameEventKind::End { .. } => {
                    ft.awaiting.remove(&key);
                    if !ft.errored.remove(&key) {
                        events.push(NavEvent::DomContentLoaded { tab, frame, parent, url: url.clone() });
                        events.push(NavEvent::Completed { tab, frame, parent, url });
                    }
                }
                FrameEventKind::Error { code, text } => {
                    ft.awaiting.remove(&key);
                    ft.errored.insert(key);
                    events.push(NavEvent::Error { tab, frame, parent, url, error: error_string(i64::from(code), &text) });
                }
            }
        }
        for e in events {
            let fx = shared.host().nav_event(e);
            self.ext_apply(fx);
        }
    }

    // ------------------------------------------------------------------ effects

    pub(super) fn ext_web_effect(&mut self, shared: &Arc<Shared>, w: WebEffect) -> Vec<Effect> {
        match w {
            WebEffect::Hooks { stages, navigation } => {
                shared.web_stages.store(stages, std::sync::atomic::Ordering::Relaxed);
                shared.apply_stages();
                signet_web::set_frame_events(navigation);
            }
            WebEffect::Decision { key, decision } => {
                let tx = shared.web.waiters.lock().ok().and_then(|mut m| m.remove(&key));
                if let Some(tx) = tx {
                    let _ = tx.send(decision);
                }
            }
            WebEffect::ClearCache => self.log("extensions: webRequest.handlerBehaviorChanged (the cache is kept)".to_string()),
            WebEffect::DownloadFilename(d) => {
                let Some(mut req) = self.phase3.extensions.dl_wait.remove(&d.engine_id) else { return vec![] };
                if let Some(name) = d.filename {
                    let target = self.download_dir().join(&name);
                    if let Some(parent) = target.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if d.conflict == "overwrite" {
                        let _ = std::fs::remove_file(&target);
                    }
                    req.suggested_name = name;
                }
                self.phase3.extensions.dl_passed.insert(req.id);
                self.on_download_starting(req);
            }
            WebEffect::Download(a) => return self.ext_download_action(shared, a),
        }
        vec![]
    }

    fn ext_download_action(&mut self, shared: &Arc<Shared>, a: DownloadAction) -> Vec<Effect> {
        match a {
            DownloadAction::Start { id, url, filename, conflict, .. } => {
                let view = self.target_view(None);
                match view {
                    Some(v) => {
                        if let Ok(mut s) = shared.web.starts.lock() {
                            s.insert(url.clone(), (id, filename, conflict));
                        }
                        v.start_download(&url);
                    }
                    None => return shared.host().download_start_failed(id, "NETWORK_FAILED"),
                }
            }
            DownloadAction::Pause { engine_id } => signet_web::pause_download(engine_id),
            DownloadAction::Resume { engine_id } => signet_web::resume_download(engine_id),
            DownloadAction::Cancel { engine_id } => signet_web::cancel_download(engine_id),
            DownloadAction::Show { path } => platform::reveal(&path),
            DownloadAction::Open { path } => platform::open_external(&path),
            DownloadAction::ShowDefaultFolder => platform::open_external(&self.download_dir().to_string_lossy()),
            DownloadAction::UiOptions { .. } => {}
        }
        vec![]
    }

    /// Called by the core before it picks a file name: tells the host about the download and, when extensions name files,
    /// holds the request until they answered. Returns the request when the core may go on.
    pub(crate) fn ext_download_gate(&mut self, mut req: DownloadRequest) -> Option<DownloadRequest> {
        let Some(shared) = self.ext_shared() else { return Some(req) };
        if self.phase3.extensions.dl_passed.remove(&req.id) {
            return Some(req);
        }
        let started = shared.web.starts.lock().ok().and_then(|mut s| s.remove(&req.url));
        if let Some((_, Some(name), _)) = &started {
            req.suggested_name = name.clone();
        }
        let (wait, fx) = shared.host().download_created(req.id, &req.url, &req.suggested_name, &req.mime_type, req.total_bytes, "", false);
        self.ext_apply(fx);
        if wait {
            self.phase3.extensions.dl_wait.insert(req.id, req);
            return None;
        }
        Some(req)
    }

    pub(super) fn ext_download_progress(&mut self, shared: &Arc<Shared>, p: &DownloadProgress) {
        let (state, error) = match p.state {
            DownloadState::InProgress => ("in_progress", None),
            DownloadState::Complete => ("complete", None),
            DownloadState::Canceled => ("interrupted", Some("USER_CANCELED")),
            DownloadState::Interrupted => ("interrupted", Some("NETWORK_FAILED")),
        };
        let fx = shared.host().download_progress(p.id, state, &p.path, p.received_bytes, p.total_bytes, p.paused, p.speed_bps, error);
        self.ext_apply(fx);
    }
}
