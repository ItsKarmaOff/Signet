//! `chrome.notifications`.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;

pub struct Notifications;

impl ApiNamespace for Notifications {
    fn name(&self) -> &'static str {
        "notifications"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["create", "update", "clear", "getAll", "getPermissionLevel"].iter().map(|m| format!("notifications.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        Reply::value(host.notifications.call(cx.ext, method, args))
    }
}
