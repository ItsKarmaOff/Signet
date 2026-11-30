//! Typed browser operations: what a namespace asks the app to do. Replaces the old `TabAction { method: String }`.
//!
//! The host emits `Effect::Browser { call_id, extension_id, op }`; the app carries it out (maybe later, when the engine is
//! asynchronous) and answers with `ExtensionHost::browser_done(call_id, result)`.

use super::tab_ops::{GroupOp, TabOp, WindowOp};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum BrowserOp {
    /// A tab operation (`tabs.create`, `move`, `group`, zoom...). See `api::tab_ops`.
    Tab(TabOp),
    /// A window operation of `chrome.windows`.
    Window(WindowOp),
    /// A tab group operation of `chrome.tabGroups`.
    Group(GroupOp),
    /// `tabs.captureVisibleTab`: answered with a data URL.
    CaptureVisibleTab { tab_id: i64, format: String, quality: i64 },
    /// `tabs.detectLanguage`: answered with the raw `<html lang>` text, the host turns it into a language code.
    DetectLanguage { tab_id: i64 },
    /// A call of a data namespace (cookies, history, bookmarks, sessions, search, topSites, browsingData). `args` are the
    /// arguments `data_exec` and the cookie helpers read; the method names are the ones of `data_exec`.
    Data { method: String, args: Vec<Value> },
    /// DevTools protocol work: `chrome.debugger` and `pageCapture`. See `api::debugger`.
    Cdp(super::debugger::CdpOp),
}

/// How the host turns the app's answer into the call's reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    /// The value is the reply.
    Plain,
    /// The value is the page's raw language, the reply is the primary language code (`en`, `und`).
    Language,
    /// The value holds Chrome tab objects (one, a list, or a window with `tabs`): the reply hides what extension `.0` may not see.
    Scrub(String),
    /// A `chrome.debugger` call: the answer is turned into the reply by `api::debugger`.
    Debugger(super::debugger::DebugPending),
}
