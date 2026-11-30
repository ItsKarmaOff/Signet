//! Work the runtime APIs hand to the app: native messaging host processes and the store update check. The host
//! (`signet-extensions`) decides; this file runs the processes and the HTTP request on helper threads and reports
//! back through the inbox.

use std::collections::HashMap;
use std::sync::Arc;

use signet_extensions::crx::Fetcher;
use signet_extensions::host::{Effect, NativeOp, RtAnswer, RtOp};
use signet_extensions::native_messaging::process::{NativeEvent, Session};

use super::api::HttpFetcher;
use super::shared::{Inbox, Shared};
use crate::browser::Core;

/// The user's languages (settings), copied here on every tick because the host asks from any thread.
static LANGUAGES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(super) fn publish_languages(languages: &[String]) {
    if let Ok(mut l) = LANGUAGES.lock() {
        if l.as_slice() != languages {
            *l = languages.to_vec();
        }
    }
}

pub(super) fn accept_languages() -> Vec<String> {
    LANGUAGES.lock().map(|l| l.clone()).unwrap_or_default()
}

/// State of the `Rt` operations (a field of the extensions `State`).
#[derive(Default)]
pub struct RtOps {
    /// Running native hosts by port id. Dropping a session closes its stdin and, later, kills the process.
    natives: HashMap<u64, Session>,
    pub(super) auth: super::ops_auth_window::AuthWindows,
    pub(super) web: super::ops_external::WebContexts,
}

impl Core {
    /// Carries out one `Effect::Rt`.
    pub(super) fn ext_rt_op(&mut self, shared: &Arc<Shared>, op: RtOp) -> Vec<Effect> {
        match op {
            RtOp::Native(n) => self.ext_native_op(shared, n),
            RtOp::UpdateCheck { call_id, url } => {
                let s = shared.clone();
                std::thread::spawn(move || {
                    let body = HttpFetcher.get(&url).map(|b| String::from_utf8_lossy(&b).into_owned());
                    s.push(Inbox::Rt(RtAnswer::UpdateCheck { call_id, body }));
                });
            }
            RtOp::AuthStart(spec) => self.ext_auth_start(shared, spec),
            RtOp::AuthStop { flow } => self.ext_auth_stop(flow),
        }
        vec![]
    }

    fn ext_native_op(&mut self, shared: &Arc<Shared>, op: NativeOp) {
        let ops = &mut self.phase3.extensions.rt_ops;
        match op {
            NativeOp::Start { port, host, origin } => {
                let s = shared.clone();
                let sink: Arc<dyn Fn(NativeEvent) + Send + Sync> = Arc::new(move |event| s.push(Inbox::Rt(RtAnswer::Native { port, event })));
                match Session::spawn(&host, &origin, sink.clone()) {
                    Ok(session) => {
                        ops.natives.insert(port, session);
                    }
                    Err(why) => sink(NativeEvent::Exited(why)),
                }
            }
            NativeOp::Send { port, message } => {
                let failed = ops.natives.get(&port).map(|s| s.send(&message)).and_then(Result::err);
                if let Some(why) = failed {
                    ops.natives.remove(&port);
                    shared.push(Inbox::Rt(RtAnswer::Native { port, event: NativeEvent::Exited(why) }));
                }
            }
            NativeOp::Stop { port } => {
                ops.natives.remove(&port);
            }
        }
    }
}
