//! `chrome.identity.launchWebAuthFlow`: the page of the flow and how it ends.
//!
//! An interactive flow opens its page in a tab that takes the focus (the user signs in there); a non interactive one
//! loads it in a view nobody sees. Either ends when the page goes to `https://<id>.chromiumapp.org/...` (the request is
//! blocked so nothing is sent to that address), when the page fails or finishes loading without redirecting (non
//! interactive), when the user closes the tab (interactive) or when the time is up. The host judges the outcome.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use signet_core::ids::now_ms;
use signet_core::model::OpenOptions;
use signet_extensions::host::{AuthSpec, RtAnswer, WebAuthOutcome};
use signet_web::{ProfileKind, RequestDecision, ViewId, WebEvent, WebView};

use super::shared::{Inbox, Shared};
use crate::browser::Core;
use crate::phase3::hooks;

/// What a non interactive flow may take when the extension gives no limit.
const DEFAULT_TIMEOUT_MS: i64 = 5 * 60 * 1000;
/// CEF's `ERR_ABORTED`: a navigation replaced by another one, not a failure.
const ERR_ABORTED: i32 = -3;

/// Redirect prefixes of the flows in progress, read by the request hook on a helper thread.
static PREFIXES: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

struct Flow {
    spec: AuthSpec,
    tab: Option<String>,
    view: Option<ViewId>,
    hidden: Option<WebView>,
    deadline: Option<i64>,
}

#[derive(Default)]
pub struct AuthWindows {
    flows: HashMap<u64, Flow>,
}

/// Blocks the navigation that ends a flow and reports it (the page never reaches `chromiumapp.org`).
pub(super) fn install(shared: &Arc<Shared>) {
    let s = shared.clone();
    hooks::add_request_hook(90, move |r| {
        if !r.is_main_frame {
            return None;
        }
        let flow = PREFIXES.lock().ok()?.iter().find(|(p, _)| r.url.starts_with(p.as_str())).map(|(_, f)| *f)?;
        s.push(Inbox::Rt(RtAnswer::Auth { flow, outcome: WebAuthOutcome::Redirect(r.url.clone()) }));
        Some(RequestDecision::Block)
    });
}

impl Core {
    pub(super) fn ext_auth_start(&mut self, shared: &Arc<Shared>, spec: AuthSpec) {
        let id = spec.flow;
        if let Ok(mut p) = PREFIXES.lock() {
            p.push((spec.redirect_prefix.clone(), id));
        }
        let mut flow = Flow { tab: None, view: None, hidden: None, deadline: None, spec: spec.clone() };
        if spec.interactive {
            flow.tab = Some(self.open_tab(&spec.url, OpenOptions { activate: true, after_tab_id: None, opener_id: None }));
        } else {
            let view = self.views.parent.and_then(|parent| WebView::create_background(parent, ProfileKind::persistent("default"), &spec.url).ok());
            let Some(view) = view else {
                self.phase3.extensions.rt_ops.auth.flows.insert(id, flow);
                self.ext_auth_finish(shared, id, WebAuthOutcome::LoadFailed);
                return;
            };
            flow.view = Some(view.id());
            flow.hidden = Some(view);
            flow.deadline = Some(now_ms() + spec.timeout_ms.map(|t| t as i64).unwrap_or(DEFAULT_TIMEOUT_MS));
        }
        self.phase3.extensions.rt_ops.auth.flows.insert(id, flow);
    }

    /// The host is done with the flow (answered): the page goes away.
    pub(super) fn ext_auth_stop(&mut self, flow: u64) {
        if let Ok(mut p) = PREFIXES.lock() {
            p.retain(|(_, f)| *f != flow);
        }
        let Some(f) = self.phase3.extensions.rt_ops.auth.flows.remove(&flow) else { return };
        if let Some(v) = f.hidden {
            v.close();
        }
        if let Some(tab) = f.tab {
            self.close_tab(&tab);
        }
    }

    fn ext_auth_finish(&mut self, shared: &Arc<Shared>, flow: u64, outcome: WebAuthOutcome) {
        if !self.phase3.extensions.rt_ops.auth.flows.contains_key(&flow) {
            return;
        }
        let fx = shared.host().rt_answer(RtAnswer::Auth { flow, outcome });
        self.ext_apply(fx);
        // The host answers once; if it had already, the page is still ours to close.
        self.ext_auth_stop(flow);
    }

    /// The flow that shows `view`: a hidden one by its view, an interactive one by its tab (learned on first sight).
    fn ext_auth_flow_of(&mut self, view: ViewId) -> Option<u64> {
        let tab = self.views.tab_of(view).map(String::from);
        let flows = &mut self.phase3.extensions.rt_ops.auth.flows;
        flows.iter_mut().find_map(|(id, f)| {
            if f.view == Some(view) {
                return Some(*id);
            }
            (f.view.is_none() && f.tab.is_some() && f.tab == tab).then(|| {
                f.view = Some(view);
                *id
            })
        })
    }

    /// CEF events of the page of a flow.
    pub(super) fn ext_auth_event(&mut self, shared: &Arc<Shared>, ev: &WebEvent) {
        if self.phase3.extensions.rt_ops.auth.flows.is_empty() {
            return;
        }
        let (view, outcome) = match ev {
            WebEvent::LoadStart { view, is_main_frame: true, url } | WebEvent::AddressChanged { view, is_main_frame: true, url } => (*view, Some(Step::Navigated(url.clone()))),
            WebEvent::LoadEnd { view, is_main_frame: true, url, .. } => (*view, Some(Step::Loaded(url.clone()))),
            WebEvent::LoadError { view, is_main_frame: true, url, code, .. } => (*view, Some(Step::Failed(url.clone(), *code))),
            WebEvent::Closed { view } => (*view, Some(Step::Closed)),
            _ => return,
        };
        let Some(flow) = self.ext_auth_flow_of(view) else { return };
        let Some(f) = self.phase3.extensions.rt_ops.auth.flows.get(&flow) else { return };
        let (prefix, interactive, abort_on_load) = (f.spec.redirect_prefix.clone(), f.spec.interactive, f.spec.abort_on_load);
        let verdict = match outcome {
            Some(Step::Navigated(url)) if url.starts_with(&prefix) => Some(WebAuthOutcome::Redirect(url)),
            Some(Step::Failed(url, _)) if url.starts_with(&prefix) => Some(WebAuthOutcome::Redirect(url)),
            Some(Step::Failed(_, code)) if code != ERR_ABORTED => Some(WebAuthOutcome::LoadFailed),
            Some(Step::Loaded(url)) if !interactive && abort_on_load && !url.starts_with(&prefix) => Some(WebAuthOutcome::NoRedirect),
            Some(Step::Closed) if interactive => Some(WebAuthOutcome::Closed),
            _ => None,
        };
        if let Some(v) = verdict {
            self.ext_auth_finish(shared, flow, v);
        }
    }

    /// Non interactive flows that ran out of time.
    pub(super) fn ext_auth_tick(&mut self, shared: &Arc<Shared>) {
        let now = now_ms();
        let late: Vec<u64> = self.phase3.extensions.rt_ops.auth.flows.iter().filter(|(_, f)| f.deadline.is_some_and(|d| d <= now)).map(|(id, _)| *id).collect();
        for id in late {
            self.ext_auth_finish(shared, id, WebAuthOutcome::Timeout);
        }
        // An interactive page the user closed before any event told us which view it was.
        let gone: Vec<u64> = self.phase3.extensions.rt_ops.auth.flows.iter().filter(|(_, f)| f.tab.as_ref().is_some_and(|t| !self.state().tabs.contains_key(t))).map(|(id, _)| *id).collect();
        for id in gone {
            self.ext_auth_finish(shared, id, WebAuthOutcome::Closed);
        }
    }
}

enum Step {
    Navigated(String),
    Loaded(String),
    Failed(String, i32),
    Closed,
}
