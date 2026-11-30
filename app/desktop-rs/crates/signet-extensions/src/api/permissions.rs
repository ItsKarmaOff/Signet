//! `chrome.permissions`.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::{json, Value};

pub struct Permissions;

impl ApiNamespace for Permissions {
    fn name(&self) -> &'static str {
        "permissions"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["request", "contains", "getAll", "remove"].iter().map(|m| format!("permissions.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let a = args.first().unwrap_or(&Value::Null);
        match method {
            "permissions.request" => match host.grants.request(cx.ext, cx.manifest, a) {
                Ok((ticket, events)) => {
                    host.perm_calls.insert(ticket, cx.call.id);
                    host.perm_events(events, fx);
                    Reply::Later
                }
                Err(e) => Reply::err(e.0),
            },
            "permissions.contains" => Reply::value(host.grants.contains(cx.manifest, cx.ext, a).map(|b| json!(b))),
            "permissions.getAll" => Reply::json(host.grants.get_all(cx.manifest, cx.ext).to_json()),
            _ => {
                let r = host.grants.remove(cx.manifest, cx.ext, a).map(|b| json!(b));
                host.perm_events(vec![], fx);
                Reply::value(r)
            }
        }
    }
}
