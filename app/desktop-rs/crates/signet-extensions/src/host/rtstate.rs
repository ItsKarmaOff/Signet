//! State of the runtime, native messaging, identity and management APIs, kept apart from the older fields of the host,
//! and the vocabulary between the host and the app for the work only the app can do (processes, HTTP, windows).

use super::native::{NativeOp, NativeState};
use crate::common::JsonStore;
use crate::context_kind::PageType;
use crate::native_messaging::process::NativeEvent;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// What the app must do for the host.
#[derive(Debug, Clone, PartialEq)]
pub enum RtOp {
    Native(NativeOp),
    /// GET `url` (the store's update check) and answer with [`RtAnswer::UpdateCheck`].
    UpdateCheck { call_id: u64, url: String },
    /// Open the page of `identity.launchWebAuthFlow` and answer with [`RtAnswer::Auth`].
    AuthStart(AuthSpec),
    /// The flow is over (answered or cancelled): close its page.
    AuthStop { flow: u64 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuthSpec {
    pub flow: u64,
    pub extension_id: String,
    pub url: String,
    pub interactive: bool,
    /// A navigation whose URL starts with this ends the flow (`https://<id>.chromiumapp.org/`).
    pub redirect_prefix: String,
    /// Non interactive only: give up as soon as the page finished loading without redirecting.
    pub abort_on_load: bool,
    /// Non interactive only: give up after this long.
    pub timeout_ms: Option<u64>,
}

/// How a web auth flow ended, as the app saw it.
#[derive(Debug, Clone, PartialEq)]
pub enum WebAuthOutcome {
    /// The page went to the redirect URL (the full URL).
    Redirect(String),
    /// The user closed the page.
    Closed,
    /// The page failed to load.
    LoadFailed,
    /// Non interactive: the page loaded and did not redirect.
    NoRedirect,
    /// Non interactive: time ran out.
    Timeout,
}

/// What the app tells the host about the work it was given.
#[derive(Debug, Clone, PartialEq)]
pub enum RtAnswer {
    Native { port: u64, event: NativeEvent },
    UpdateCheck { call_id: u64, body: Result<String, String> },
    Auth { flow: u64, outcome: WebAuthOutcome },
}

/// `runtime.setUninstallURL` values, kept across runs (Chrome keeps them in its preferences).
pub struct UninstallUrls {
    store: JsonStore,
    map: BTreeMap<String, String>,
}

impl UninstallUrls {
    pub fn load(path: &Path) -> Self {
        let store = JsonStore::new(path);
        let map = store.read().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
        UninstallUrls { store, map }
    }
    pub fn set(&mut self, id: &str, url: &str) {
        self.map.insert(id.to_string(), url.to_string());
        self.store.request();
    }
    pub fn remove(&mut self, id: &str) -> Option<String> {
        let old = self.map.remove(id);
        if old.is_some() {
            self.store.request();
        }
        old
    }
    pub fn get(&self, id: &str) -> Option<&str> {
        self.map.get(id).map(String::as_str)
    }
    pub fn flush(&mut self) {
        let v = json!(self.map);
        self.store.flush(&v);
    }
}

/// A web auth flow waiting for the app.
pub(crate) struct AuthFlow {
    pub call_id: u64,
    pub redirect_prefix: String,
}

pub struct RtState {
    pub(crate) native: NativeState,
    pub(crate) uninstall_urls: UninstallUrls,
    /// Extension id to the time of its last store update check (for `throttled`).
    pub(crate) update_checks: HashMap<String, u64>,
    /// Update checks in flight: call id to extension id.
    pub(crate) update_calls: HashMap<u64, String>,
    pub(crate) auth: HashMap<u64, AuthFlow>,
    pub(crate) next_flow: u64,
    /// What each open extension page is for, as the app or the host worked it out when the context opened.
    pub(crate) page_types: HashMap<String, PageType>,
}

impl RtState {
    pub fn new(data_dir: &Path) -> Self {
        RtState {
            native: NativeState::default(),
            uninstall_urls: UninstallUrls::load(&data_dir.join("extension-uninstall-urls.json")),
            update_checks: HashMap::new(),
            update_calls: HashMap::new(),
            auth: HashMap::new(),
            next_flow: 0,
            page_types: HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_urls_persist() {
        let d = tempfile::tempdir().expect("tempdir");
        let path = d.path().join("u.json");
        let mut u = UninstallUrls::load(&path);
        u.set("a", "https://x.test/bye");
        u.set("b", "https://y.test/");
        u.remove("b");
        u.flush();
        let again = UninstallUrls::load(&path);
        assert_eq!(again.get("a"), Some("https://x.test/bye"));
        assert_eq!(again.get("b"), None);
    }
}
