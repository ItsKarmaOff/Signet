//! Typed browser operations: what a namespace asks the app to do. Replaces the old `TabAction { method: String }`.
//!
//! The host emits `Effect::Browser { call_id, extension_id, op }`; the app carries it out (maybe later, when the engine is
//! asynchronous) and answers with `ExtensionHost::browser_done(call_id, result)`.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum BrowserOp {
    /// `tabs.create`. A relative `url` is already resolved against the extension.
    CreateTab { url: Option<String>, active: bool, pinned: bool },
    /// `tabs.update`; `tab_id` None is the active tab.
    UpdateTab { tab_id: Option<i64>, url: Option<String>, muted: Option<bool>, pinned: Option<bool>, active: Option<bool> },
    RemoveTabs { ids: Vec<i64> },
    ReloadTab { tab_id: Option<i64>, bypass_cache: bool },
    DuplicateTab { tab_id: Option<i64> },
    GoBack { tab_id: Option<i64> },
    GoForward { tab_id: Option<i64> },
    /// `tabs.captureVisibleTab`: answered with a data URL.
    CaptureVisibleTab { tab_id: i64, format: String, quality: i64 },
    /// `tabs.detectLanguage`: answered with the raw `<html lang>` text, the host turns it into a language code.
    DetectLanguage { tab_id: i64 },
    /// A call of a data namespace (cookies, history, bookmarks, sessions, search, topSites, browsingData). `args` are the
    /// arguments `data_exec` and the cookie helpers read; the method names are the ones of `data_exec`.
    Data { method: String, args: Vec<Value> },
}

/// How the host turns the app's answer into the call's reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pending {
    /// The value is the reply.
    Plain,
    /// The value is the page's raw language, the reply is the primary language code (`en`, `und`).
    Language,
}
