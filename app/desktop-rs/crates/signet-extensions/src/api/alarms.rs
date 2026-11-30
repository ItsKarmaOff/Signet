//! `chrome.alarms`.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;

pub struct Alarms;

impl ApiNamespace for Alarms {
    fn name(&self) -> &'static str {
        "alarms"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["create", "get", "getAll", "clear", "clearAll"].iter().map(|m| format!("alarms.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        let now = host.now() as f64;
        Reply::value(host.alarms.call(cx.ext, method, args, now))
    }
}
