//! `chrome.storage` (the four areas).

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;

pub struct Storage;

impl ApiNamespace for Storage {
    fn name(&self) -> &'static str {
        "storage"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        let mut v = Vec::new();
        for area in ["local", "session", "sync", "managed"] {
            for op in ["get", "set", "remove", "clear", "getBytesInUse", "getKeys", "setAccessLevel"] {
                v.push(format!("storage.{area}.{op}"));
            }
        }
        v
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        // Content scripts are untrusted: `session` is closed to them unless the extension opens it (`setAccessLevel`).
        let trusted = !matches!(cx.ctx.kind, crate::context_kind::ContextKind::ContentScript | crate::context_kind::ContextKind::UserScript | crate::context_kind::ContextKind::WebPage);
        Reply::value(host.storage.call_from(cx.ext, trusted, method, args))
    }
}
