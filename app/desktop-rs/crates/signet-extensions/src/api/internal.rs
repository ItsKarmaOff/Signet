//! Calls the page scripts make for themselves: the install report and the listener registration of the binder.

use super::listeners::Listener;
use super::{available, ApiNamespace, CallCx, Reply};
use crate::context_kind::ContextKind;
use crate::host::{Effect, ExtensionHost};
use crate::shared::INSTALLED_METHOD;
use serde_json::Value;

pub struct Internal;

pub const LISTEN: &str = "__listen";
pub const UNLISTEN: &str = "__unlisten";

impl ApiNamespace for Internal {
    fn name(&self) -> &'static str {
        "internal"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        vec![INSTALLED_METHOD.into(), LISTEN.into(), UNLISTEN.into()]
    }

    fn internal(&self, _: &str) -> Option<&'static [&'static str]> {
        Some(&[])
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let a = args.first().unwrap_or(&Value::Null);
        match method {
            INSTALLED_METHOD => {
                host.log_installed(cx.ext, a, fx);
                Reply::ok()
            }
            LISTEN => listen(host, cx, a, fx),
            _ => unlisten(host, cx, a, fx),
        }
    }
}

fn ids(a: &Value) -> Option<(&str, u64)> {
    Some((a.get("event")?.as_str()?, a.get("listenerId")?.as_u64()?))
}

fn listen(host: &mut ExtensionHost, cx: &CallCx<'_>, a: &Value, fx: &mut Vec<Effect>) -> Reply {
    let Some((event, id)) = ids(a) else { return Reply::err(super::errors::invocation(LISTEN)) };
    // Only an event the caller could see on its `chrome` object may be listened to.
    if let Err(e) = available(host, cx, event, Some(super::schema::MemberKind::Event)) {
        return Reply::err(e);
    }
    let filter = a.get("filter").cloned().unwrap_or(Value::Null);
    let before = host.listeners.count(cx.ext, event);
    let version = host.registry.get(cx.ext).map(|i| i.version.clone()).unwrap_or_default();
    host.listeners.add(&cx.ctx.id, cx.ext, cx.ctx.kind == ContextKind::Worker, &version, Listener { event: event.to_string(), id, filter });
    if before == 0 {
        host.listeners_changed(cx.ext, event, 1, fx);
    }
    Reply::ok()
}

fn unlisten(host: &mut ExtensionHost, cx: &CallCx<'_>, a: &Value, fx: &mut Vec<Effect>) -> Reply {
    let Some((event, id)) = ids(a) else { return Reply::err(super::errors::invocation(UNLISTEN)) };
    host.listeners.remove(&cx.ctx.id, event, id);
    let left = host.listeners.count(cx.ext, event);
    if left == 0 {
        host.listeners_changed(cx.ext, event, 0, fx);
    }
    Reply::ok()
}
