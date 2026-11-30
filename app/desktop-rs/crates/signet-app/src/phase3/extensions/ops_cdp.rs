//! `chrome.debugger` and `chrome.pageCapture` in the app: the protocol traffic of `BrowserOp::Cdp`, the events of tapped views,
//! and the warning shown while an extension debugs ("<extension> started debugging this browser", with a Cancel button).
//!
//! The warning is a native notification with an action button: Signet's toast is built for undo announcements only, so a
//! second mechanism would have meant new UI types. Pressing Cancel detaches every target of that extension
//! (`onDetach` with `canceled_by_user`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use signet_extensions::api::debugger::{CdpOp, DebugTarget, DebuggerEffect, DetachReason};
use signet_extensions::host::Effect;
use signet_extensions::notifications::{NotificationSpec, Urgency};
use signet_web::{ViewId, WebView};

use super::os::notify::{self, Report};
use super::shared::{Inbox, Shared};
use super::tabhost::snapshot;
use crate::browser::Core;

/// Notification handles of the warnings live far above the ones of `chrome.notifications`.
const BANNER_BASE: u64 = 1 << 62;
static NEXT_BANNER: AtomicU64 = AtomicU64::new(BANNER_BASE);
/// Extension id to the handle of its warning.
static BANNERS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

fn banners<R>(f: impl FnOnce(&mut HashMap<String, u64>) -> R) -> Option<R> {
    BANNERS.lock().ok().map(|mut g| f(g.get_or_insert_with(HashMap::new)))
}

/// The answer of a call that finished later: through the inbox, like the other asynchronous operations.
fn finish(shared: &Arc<Shared>, call_id: u64, result: Result<Value, String>) {
    shared.push(Inbox::Data { call: Some((call_id, result)), events: vec![] });
}

/// The `result` of a protocol answer (a JSON object), `{}` when empty.
fn parse_result(text: &str) -> Value {
    serde_json::from_str::<Value>(text).ok().filter(|v| v.is_object()).unwrap_or_else(|| json!({}))
}

impl Core {
    /// Tab number to the view that shows it.
    fn cdp_tab_views(&mut self, shared: &Arc<Shared>) -> HashMap<i64, ViewId> {
        let dirs = shared.loaded.read().map(|m| m.iter().map(|(k, v)| (k.clone(), v.dir.clone())).collect()).unwrap_or_default();
        snapshot(self, dirs).views
    }

    fn cdp_view(&mut self, shared: &Arc<Shared>, target: &DebugTarget) -> Option<WebView> {
        match target {
            DebugTarget::Tab(id) => self.cdp_tab_views(shared).get(id).and_then(|v| WebView::from_id(*v)),
            DebugTarget::Extension(ext) => self.phase3.extensions.rt.as_ref().and_then(|r| r.bg.get(ext).copied()),
        }
    }

    /// Carries out one protocol operation; the answer comes through the inbox (or at once for the ones that need no engine).
    pub(super) fn ext_cdp_op(&mut self, shared: &Arc<Shared>, call_id: u64, op: CdpOp) -> Vec<Effect> {
        match op {
            CdpOp::Attach { target } => {
                let result = match self.cdp_view(shared, &target) {
                    Some(view) => {
                        view.devtools_tap(true);
                        Ok(Value::Null)
                    }
                    None => Err(match &target {
                        DebugTarget::Tab(id) => format!("No tab with given id {id}."),
                        DebugTarget::Extension(_) => "No target with given id found.".into(),
                    }),
                };
                shared.host().browser_done(call_id, result)
            }
            CdpOp::Send { target, session, method, params } => {
                let Some(view) = self.cdp_view(shared, &target) else { return shared.host().browser_done(call_id, Err("Detached while handling command.".into())) };
                let s = shared.clone();
                view.execute_devtools_session(session.as_deref(), &method, &params.to_string(), move |r| finish(&s, call_id, r.map(|t| parse_result(&t))));
                vec![]
            }
            CdpOp::Mhtml { tab_id } => {
                let Some(view) = self.cdp_view(shared, &DebugTarget::Tab(tab_id)) else { return shared.host().browser_done(call_id, Err(format!("No tab with id: {tab_id}."))) };
                let s = shared.clone();
                view.execute_devtools_method("Page.captureSnapshot", r#"{"format":"mhtml"}"#, move |r| {
                    let result = r.and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string())).and_then(|v| v["data"].as_str().map(|d| json!(d)).ok_or_else(|| "The page could not be saved as MHTML.".to_string()));
                    finish(&s, call_id, result);
                });
                vec![]
            }
            CdpOp::TargetIds { tabs, extension } => {
                let views = self.cdp_tab_views(shared);
                let mut wanted: Vec<Option<WebView>> = tabs.iter().map(|t| views.get(t).and_then(|v| WebView::from_id(*v))).collect();
                if let Some(ext) = &extension {
                    wanted.push(self.phase3.extensions.rt.as_ref().and_then(|r| r.bg.get(ext).copied()));
                }
                let total = wanted.len();
                let ids: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(vec![Value::Null; total]));
                let left = Rc::new(RefCell::new(wanted.iter().filter(|v| v.is_some()).count()));
                if *left.borrow() == 0 {
                    return shared.host().browser_done(call_id, Ok(Value::Array(vec![Value::Null; total])));
                }
                for (i, view) in wanted.into_iter().enumerate() {
                    let Some(view) = view else { continue };
                    let (s, ids, left) = (shared.clone(), ids.clone(), left.clone());
                    view.execute_devtools_method("Target.getTargetInfo", "{}", move |r| {
                        let id = r.ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v["targetInfo"]["targetId"].as_str().map(|s| json!(s)));
                        if let Some(id) = id {
                            ids.borrow_mut()[i] = id;
                        }
                        *left.borrow_mut() -= 1;
                        if *left.borrow() == 0 {
                            finish(&s, call_id, Ok(Value::Array(ids.borrow().clone())));
                        }
                    });
                }
                vec![]
            }
        }
    }

    /// Stop tapping a released target, show or hide the warning.
    pub(super) fn ext_debugger_effect(&mut self, shared: &Arc<Shared>, effect: DebuggerEffect) {
        match effect {
            DebuggerEffect::Release { target } => {
                if let Some(view) = self.cdp_view(shared, &target) {
                    view.devtools_tap(false);
                }
            }
            DebuggerEffect::Banner { extension_id, name, targets } => {
                if targets == 0 {
                    if let Some(handle) = banners(|b| b.remove(&extension_id)).flatten() {
                        notify::close(handle);
                    }
                    return;
                }
                if banners(|b| b.contains_key(&extension_id)).unwrap_or(true) {
                    return;
                }
                let handle = NEXT_BANNER.fetch_add(1, Ordering::Relaxed);
                banners(|b| b.insert(extension_id, handle));
                notify::show(
                    handle,
                    NotificationSpec {
                        title: "Signet".into(),
                        subtitle: String::new(),
                        body: format!("{name} started debugging this browser"),
                        silent: Some(true),
                        icon: None,
                        image: None,
                        progress: None,
                        urgency: Urgency::Normal,
                        never_timeout: true,
                        actions: vec![signet_core::i18n::t("dialog.cancel")],
                    },
                );
            }
        }
    }

    /// A protocol event of a tapped view goes to the extension that debugs it.
    pub(super) fn ext_debugger_event(&mut self, shared: &Arc<Shared>, view: ViewId, session: Option<String>, method: &str, params: &str) {
        let target = match self.ext_tab_of(view) {
            Some(tab) => DebugTarget::Tab(tab),
            None => match self.phase3.extensions.rt.as_ref().and_then(|r| r.bg.iter().find(|(_, v)| v.id() == view).map(|(k, _)| k.clone())) {
                Some(ext) => DebugTarget::Extension(ext),
                None => return,
            },
        };
        let params = serde_json::from_str::<Value>(params).ok().filter(|v| v.is_object()).unwrap_or_else(|| json!({}));
        let fx = shared.host().debugger_event(&target, session, method, params);
        self.ext_apply(fx);
    }

    /// A background page that was being debugged closed.
    pub(super) fn ext_debugger_view_closed(&mut self, shared: &Arc<Shared>, view: ViewId) {
        let Some(ext) = self.phase3.extensions.rt.as_ref().and_then(|r| r.bg.iter().find(|(_, v)| v.id() == view).map(|(k, _)| k.clone())) else { return };
        let fx = shared.host().debugger_detach_target(&DebugTarget::Extension(ext), DetachReason::TargetClosed);
        self.ext_apply(fx);
    }

    /// What the user did with a warning. True when the report was about one.
    pub(super) fn ext_debugger_report(&mut self, shared: &Arc<Shared>, report: &Report) -> bool {
        let handle = match report {
            Report::Clicked(h) | Report::Button(h, _) | Report::Closed(h) => *h,
            Report::Permission(_) => return false,
        };
        if handle < BANNER_BASE {
            return false;
        }
        let ext = banners(|b| b.iter().find(|(_, h)| **h == handle).map(|(e, _)| e.clone())).flatten();
        match (report, ext) {
            (Report::Button(..), Some(ext)) => {
                let fx = shared.host().debugger_cancel(&ext);
                self.ext_apply(fx);
            }
            (Report::Closed(_), Some(ext)) => {
                banners(|b| b.remove(&ext));
            }
            _ => {}
        }
        true
    }
}
