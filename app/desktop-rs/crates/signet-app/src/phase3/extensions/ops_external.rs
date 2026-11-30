//! `externally_connectable` for web pages: the page script, and the calls and port events between a web page's frame and
//! the host. The host (`signet-extensions::host::external`) decides what a page may do; this file only moves messages.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use signet_extensions::host::WebPageCtx;
use signet_web::{ViewId, WebEvent};

use super::bridge::{ctx_js, frame_number, Msg};
use super::shared::Shared;
use super::tabhost::snapshot;
use super::ReplyTo;
use crate::browser::Core;
use crate::phase3::hooks;

/// How long a page's script may wait for the host while the page loads.
const HOST_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

/// Frames of web pages that talk to extensions: context id to the frame that receives its events.
#[derive(Default)]
pub struct WebContexts {
    map: HashMap<String, (ViewId, String)>,
}

/// Gives the page script to the frames an extension lets connect.
pub(super) fn install(shared: &Arc<Shared>) {
    let s = shared.clone();
    hooks::add_bundle_part(210, move |f| {
        if f.is_private {
            return None;
        }
        s.host_within(HOST_WAIT)?.web_page_script(&f.url)
    });
}

impl Core {
    /// A page message from a frame that is neither an extension page nor a content script. True when it was one of ours.
    pub(super) fn ext_web_message(&mut self, shared: &Arc<Shared>, call_id: u64, view: ViewId, frame_url: &str, frame_id: &str, is_main: bool, msg: &Msg, to: ReplyTo) -> bool {
        if !(frame_url.starts_with("http://") || frame_url.starts_with("https://")) || shared.host_within(HOST_WAIT).is_none_or(|h| h.external_targets_for_url(frame_url).is_empty()) {
            return false;
        }
        let id = format!("web:{}:{}", view.0, frame_id);
        self.phase3.extensions.rt_ops.web.map.insert(id.clone(), (view, frame_id.to_string()));
        if let Some(rt) = self.phase3.extensions.rt.as_mut() {
            rt.replies.insert(call_id, to);
        }
        let page = WebPageCtx { id, url: frame_url.to_string(), tab_id: self.ext_tab_of(view), frame_id: frame_number(frame_id, is_main) };
        let snap = snapshot(self, HashMap::new());
        let args: Vec<Value> = msg.args.as_array().cloned().unwrap_or_default();
        let fx = shared.host().web_page_call(call_id, &page, &msg.method, &args, &snap);
        self.ext_apply(fx);
        true
    }

    /// An event for a web page frame (a port message or its end). True when `context_id` is one.
    pub(super) fn ext_web_event_to(&self, context_id: &str, name: &str, args: &[Value]) -> bool {
        let Some((view, frame)) = self.phase3.extensions.rt_ops.web.map.get(context_id).cloned() else { return false };
        self.ext_run_in(view, &frame, &ctx_js(name, args));
        true
    }

    /// A page navigated or closed: its pending messages and ports end.
    pub(super) fn ext_web_page_event(&mut self, shared: &Arc<Shared>, ev: &WebEvent) {
        let view = match ev {
            WebEvent::LoadStart { view, is_main_frame: true, .. } | WebEvent::Closed { view } => *view,
            _ => return,
        };
        let gone: Vec<String> = self.phase3.extensions.rt_ops.web.map.iter().filter(|(_, (v, _))| *v == view).map(|(id, _)| id.clone()).collect();
        for id in gone {
            self.phase3.extensions.rt_ops.web.map.remove(&id);
            let fx = shared.host().web_page_closed(&id);
            self.ext_apply(fx);
        }
    }
}
