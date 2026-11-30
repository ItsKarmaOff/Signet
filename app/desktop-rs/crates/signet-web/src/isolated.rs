//! Isolated JavaScript worlds, for scripts that must not share globals with a page (extension content scripts).
//!
//! CEF has no API for them, so they come from the DevTools protocol (see `isolated_core.rs` for the protocol side): each
//! world is a V8 context of its own in the frame, sharing only the DOM, and the page cannot reach it. A function is bound
//! in the world and only there (`Runtime.addBinding` with `executionContextName`), so the world can talk to the app and the
//! page cannot.
//!
//! The app gives three hooks ([`set_isolated_hooks`]):
//! - `plan(frame)`: which worlds a new document gets, with the program that starts each one;
//! - `base(frame, world)`: the program that starts a world that is asked for on demand;
//! - `message(msg)`: what a call from a world becomes. Returning `(channel, payload)` makes a [`WebEvent::PageMessage`].
//!
//! Code goes into a world through [`WebView::execute_js_in`]: a program that starts with `/*@world:NAME*/` runs in that
//! world of the targeted frames. Frame ids here are DevTools frame ids (see [`WebView::isolated_frames`]), not CEF ids.
//! Everything runs on the main thread; the hooks too.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use cef::*;

use crate::isolated_core::{Act, Driver, PlanFrame, Tag};
use crate::runtime::{push_event, with_state};
use crate::types::*;
use crate::view::{host_of, WebView};
use crate::view_ext::FrameDescription;

/// A frame a hook is asked about.
#[derive(Clone, Debug)]
pub struct IsolatedFrame {
    pub view: ViewId,
    /// DevTools frame id.
    pub frame_id: String,
    pub parent_frame_id: Option<String>,
    pub url: String,
    pub is_main_frame: bool,
}

/// A world a document gets: its name and the program that starts it (runs once, in the world).
#[derive(Clone, Debug)]
pub struct IsolatedWorld {
    pub name: String,
    pub source: String,
}

/// A call from a world through its binding.
#[derive(Clone, Debug)]
pub struct IsolatedMessage {
    pub view: ViewId,
    pub frame_id: String,
    pub frame_url: String,
    pub is_main_frame: bool,
    pub world: String,
    pub channel: String,
    pub payload: String,
}

type PlanFn = dyn Fn(&IsolatedFrame) -> Vec<IsolatedWorld> + Send + Sync;
type BaseFn = dyn Fn(&IsolatedFrame, &str) -> Option<String> + Send + Sync;
type MessageFn = dyn Fn(&IsolatedMessage) -> Option<(String, String)> + Send + Sync;

struct Hooks {
    plan: Box<PlanFn>,
    base: Box<BaseFn>,
    message: Box<MessageFn>,
}

static HOOKS: RwLock<Option<Arc<Hooks>>> = RwLock::new(None);
static ENABLED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static DRIVERS: RefCell<HashMap<ViewId, Driver>> = RefCell::new(HashMap::new());
}

/// Installs the hooks (see the module documentation). They run on the main thread.
pub fn set_isolated_hooks(
    plan: impl Fn(&IsolatedFrame) -> Vec<IsolatedWorld> + Send + Sync + 'static,
    base: impl Fn(&IsolatedFrame, &str) -> Option<String> + Send + Sync + 'static,
    message: impl Fn(&IsolatedMessage) -> Option<(String, String)> + Send + Sync + 'static,
) {
    if let Ok(mut g) = HOOKS.write() {
        *g = Some(Arc::new(Hooks { plan: Box::new(plan), base: Box::new(base), message: Box::new(message) }));
    }
}

/// Turns worlds on for every non private view, now and for the views created later. It attaches the DevTools agent to
/// each view, so the app calls it only when something needs worlds (an extension is installed). There is no way back
/// until the app restarts. Main thread.
pub fn set_isolated_enabled(on: bool) {
    crate::runtime::assert_main_thread();
    ENABLED.store(on, Ordering::Relaxed);
    if !on {
        return;
    }
    let views: Vec<ViewId> = with_state(|st| st.views.keys().copied().collect()).unwrap_or_default();
    for v in views {
        if let Some(h) = host_of(v) {
            on_attached(v, &h);
        }
    }
}

fn hooks() -> Option<Arc<Hooks>> {
    HOOKS.read().ok().and_then(|g| g.clone())
}

fn with_driver<R>(view: ViewId, f: impl FnOnce(&mut Driver) -> R) -> Option<R> {
    DRIVERS.with(|d| d.try_borrow_mut().ok().and_then(|mut d| d.get_mut(&view).map(f)))
}

fn is_private(view: ViewId) -> bool {
    with_state(|st| st.views.get(&view).is_some_and(|e| e.profile.starts_with("m:"))).unwrap_or(true)
}

/// A browser was attached to a view: start the worlds there when they are on.
pub(crate) fn on_attached(view: ViewId, _host: &BrowserHost) {
    if !ENABLED.load(Ordering::Relaxed) || hooks().is_none() || is_private(view) {
        return;
    }
    let fresh = DRIVERS.with(|d| {
        let Ok(mut d) = d.try_borrow_mut() else { return None };
        if d.contains_key(&view) {
            return None;
        }
        let mut driver = Driver::default();
        let acts = driver.start();
        d.insert(view, driver);
        Some(acts)
    });
    if let Some(acts) = fresh {
        apply(view, acts);
    }
}

/// The view is gone.
pub(crate) fn forget(view: ViewId) {
    DRIVERS.with(|d| {
        if let Ok(mut d) = d.try_borrow_mut() {
            d.remove(&view);
        }
    });
}

/// Protocol events the machine wants.
pub(crate) fn wants(method: &str) -> bool {
    matches!(
        method,
        "Page.frameNavigated" | "Page.frameDetached" | "Runtime.executionContextDestroyed" | "Runtime.bindingCalled" | "Target.attachedToTarget" | "Target.detachedFromTarget"
    )
}

/// An event from the DevTools observer. Queued: observers must not send commands (see `cdp::run_ready`).
pub(crate) fn on_raw_event(view: ViewId, method: &str, bytes: &[u8]) {
    if !DRIVERS.with(|d| d.try_borrow().map(|d| d.contains_key(&view)).unwrap_or(false)) {
        return;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else { return };
    let session = v["sessionId"].as_str().map(String::from);
    let (method, params) = (method.to_string(), v["params"].clone());
    let job: crate::cdp::Done = Box::new(move |_| {
        let acts = with_driver(view, |d| d.event(&session, &method, &params)).unwrap_or_default();
        apply(view, acts);
    });
    with_state(|st| st.cdp_ready.push((job, Ok(String::new()))));
}

fn on_result(view: ViewId, tag: Tag, r: Result<String, String>) {
    let v = r.map(|s| serde_json::from_str(&s).unwrap_or(serde_json::Value::Null));
    let acts = with_driver(view, |d| d.result(tag, v)).unwrap_or_default();
    apply(view, acts);
}

fn frame_of(view: ViewId, p: &PlanFrame) -> IsolatedFrame {
    IsolatedFrame { view, frame_id: p.frame_id.clone(), parent_frame_id: p.parent_id.clone(), url: p.url.clone(), is_main_frame: p.is_main }
}

fn debug(msg: &str) {
    if std::env::var_os("SIGNET_WEB_DEBUG").is_some() {
        eprintln!("[signet-web] isolated: {msg}");
    }
}

/// Carries out what the machine asked for.
fn apply(view: ViewId, acts: Vec<Act>) {
    let Some(host) = host_of(view) else { return };
    for act in acts {
        match act {
            Act::Send { session, method, params, tag } => {
                let done: crate::cdp::Done = Box::new(move |r| on_result(view, tag, r));
                crate::cdp::send_session(&host, view, session.as_deref(), method, &params.to_string(), done);
            }
            Act::Plan(p) => {
                let Some(h) = hooks() else { continue };
                let worlds: Vec<(String, String)> = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (h.plan)(&frame_of(view, &p)))).unwrap_or_default().into_iter().map(|w| (w.name, w.source)).collect();
                if worlds.is_empty() {
                    continue;
                }
                let more = with_driver(view, |d| d.plan_done(&p.frame_id, worlds)).unwrap_or_default();
                apply(view, more);
            }
            Act::Message { frame_id, frame_url, is_main, world, payload } => {
                let Some(h) = hooks() else { continue };
                // The world sends `["channel","payload"]`.
                let Ok(serde_json::Value::Array(pair)) = serde_json::from_str::<serde_json::Value>(&payload) else { continue };
                let (Some(channel), Some(body)) = (pair.first().and_then(|c| c.as_str()), pair.get(1).and_then(|c| c.as_str())) else { continue };
                let msg = IsolatedMessage { view, frame_id: frame_id.clone(), frame_url: crate::extension::from_nav(&frame_url), is_main_frame: is_main, world, channel: channel.to_string(), payload: body.to_string() };
                let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (h.message)(&msg))).ok().flatten();
                if let Some((channel, payload)) = out {
                    let top_url = with_driver(view, |d| d.main_frame().and_then(|m| d.frames().into_iter().find(|f| f.0 == m).map(|f| f.2))).flatten().unwrap_or_default();
                    push_event(WebEvent::PageMessage { view, frame_url: msg.frame_url, is_main_frame: is_main, channel, payload, frame_id, top_url: crate::extension::from_nav(&top_url) });
                }
            }
            Act::Log(s) => debug(&s),
        }
    }
}

/// Runs `code` in world `world` of the frames `target` names. Returns how many frames it went to. A world that does not
/// exist yet is created with the `base` hook's program first.
pub(crate) fn run_in_world(view: ViewId, target: &FrameTarget, world: &str, code: &str) -> usize {
    let frames = with_driver(view, |d| d.frames()).unwrap_or_default();
    let ids: Vec<String> = match target {
        FrameTarget::Main | FrameTarget::Focused => with_driver(view, |d| d.main_frame()).flatten().into_iter().collect(),
        FrameTarget::Id(id) => frames.iter().filter(|f| &f.0 == id).map(|f| f.0.clone()).collect(),
        FrameTarget::Url(u) => frames.iter().filter(|f| &f.2 == u).take(1).map(|f| f.0.clone()).collect(),
        FrameTarget::All => frames.iter().map(|f| f.0.clone()).collect(),
    };
    let h = hooks();
    let mut n = 0;
    for id in ids {
        let Some((_, parent, url, is_main)) = frames.iter().find(|f| f.0 == id).cloned() else { continue };
        let frame = IsolatedFrame { view, frame_id: id.clone(), parent_frame_id: parent, url, is_main_frame: is_main };
        let base = h.as_ref().and_then(|h| (h.base)(&frame, world));
        let acts = with_driver(view, |d| d.run(&id, world, code, base)).unwrap_or_default();
        if !acts.is_empty() {
            n += 1;
        }
        apply(view, acts);
    }
    n
}

impl WebView {
    /// The frames the isolated worlds know, main first. Their ids are DevTools frame ids, the ones that
    /// [`WebView::execute_js_in`] takes for programs routed to a world. Empty when worlds are off for this view.
    pub fn isolated_frames(&self) -> Vec<FrameDescription> {
        with_driver(self.id(), |d| d.frames()).unwrap_or_default().into_iter().map(|(id, _, url, is_main)| FrameDescription { id, url: crate::extension::from_nav(&url), name: String::new(), is_main }).collect()
    }

    /// True when worlds run in this view.
    pub fn has_isolated_worlds(&self) -> bool {
        with_driver(self.id(), |_| ()).is_some()
    }
}
