//! Frame level load events with frame ids, for `chrome.webNavigation` (the `WebEvent`s only say main frame or not).
//! The hook runs on the CEF UI thread, right where the load handler is called.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use cef::*;

use crate::types::ViewId;

#[derive(Clone, Debug, PartialEq)]
pub enum FrameEventKind {
    /// A load started; `transition` is the page transition value (`ui::PageTransition`).
    Start { transition: u32 },
    /// The address of the frame changed (a commit, or a same-document navigation).
    Address,
    End { http_status: i32 },
    Error { code: i32, text: String },
}

#[derive(Clone, Debug)]
pub struct FrameEvent {
    pub view: ViewId,
    pub kind: FrameEventKind,
    /// CEF frame identifier.
    pub frame_id: String,
    pub parent_frame_id: Option<String>,
    pub is_main_frame: bool,
    pub url: String,
}

pub type FrameHookFn = dyn Fn(&FrameEvent) + Send + Sync;

static HOOK: RwLock<Option<Arc<FrameHookFn>>> = RwLock::new(None);
static ON: AtomicBool = AtomicBool::new(false);

/// Installs the hook; it only runs while [`set_frame_events`] is on.
pub fn set_frame_hook(f: impl Fn(&FrameEvent) + Send + Sync + 'static) {
    if let Ok(mut g) = HOOK.write() {
        *g = Some(Arc::new(f) as Arc<FrameHookFn>);
    }
}

pub fn set_frame_events(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub(crate) fn is_on() -> bool {
    ON.load(Ordering::Relaxed)
}

pub(crate) fn report(view: ViewId, frame: Option<&Frame>, url: &str, kind: FrameEventKind) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let Some(f) = frame else { return };
    let Some(hook) = HOOK.read().ok().and_then(|g| g.clone()) else { return };
    let id = |f: &Frame| CefString::from(&f.identifier()).to_string();
    hook(&FrameEvent {
        view,
        kind,
        frame_id: id(f),
        parent_frame_id: f.parent().map(|p| id(&p)),
        is_main_frame: f.is_main() == 1,
        url: crate::extension::from_nav(url),
    });
}
