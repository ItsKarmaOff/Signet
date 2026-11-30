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
        Reply::value(host.storage.call(cx.ext, method, args))
    }
}
