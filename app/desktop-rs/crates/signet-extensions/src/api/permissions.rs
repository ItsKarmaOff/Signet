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
        ["request", "contains", "getAll", "remove", "addHostAccessRequest", "removeHostAccessRequest"].iter().map(|m| format!("permissions.{m}")).collect()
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
            "permissions.addHostAccessRequest" => Reply::value(host_access(host, cx, true, a).map(|_| Value::Null).map_err(crate::common::ApiError::new)),
            "permissions.removeHostAccessRequest" => Reply::value(host_access(host, cx, false, a).map(|_| Value::Null).map_err(crate::common::ApiError::new)),
            _ => {
                let r = host.grants.remove(cx.manifest, cx.ext, a).map(|b| json!(b));
                host.perm_events(vec![], fx);
                Reply::value(r)
            }
        }
    }
}

/// `addHostAccessRequest` / `removeHostAccessRequest`: ask the user (in the toolbar) to let the extension run on a tab's
/// site. Nothing is shown when the extension already has access, or could never be granted it.
fn host_access(host: &mut ExtensionHost, cx: &CallCx<'_>, add: bool, a: &Value) -> Result<(), String> {
    let doc = a.get("documentId").and_then(|d| d.as_str());
    let by_tab = a.get("tabId").and_then(|t| t.as_i64());
    let tab_id = match (by_tab, doc) {
        (Some(t), _) => t,
        (None, Some(d)) => host
            .messaging
            .contexts_of(cx.ext)
            .into_iter()
            .find(|c| c.document_id() == d)
            .and_then(|c| c.tab_id)
            .ok_or_else(|| format!("No tab with document id: {d}."))?,
        (None, None) => return Err("Either a tabId or a documentId must be specified.".into()),
    };
    let tab = cx.tabs.tab(tab_id).ok_or_else(|| format!("No tab with id: {tab_id}."))?;
    let pattern = a.get("pattern").and_then(|p| p.as_str());
    if let Some(p) = pattern {
        if !crate::urlmatch::is_valid_pattern(p) {
            return Err(format!("Invalid value for argument 1. Property 'pattern': Invalid match pattern '{p}'."));
        }
        if !crate::urlmatch::url_matches(p, &tab.url) {
            return Err(format!("The pattern '{p}' does not match the page of the tab."));
        }
    }
    if !add {
        host.actions.remove_host_request(cx.ext, tab_id, pattern);
        return Ok(());
    }
    let declared = crate::permissions::declared_of(cx.manifest);
    let grantable = declared.required.origins.iter().chain(declared.optional.origins.iter()).any(|o| crate::urlmatch::url_matches(o, &tab.url));
    if grantable && !crate::urlmatch::can_access_url(cx.access, cx.ext, &tab.url) {
        host.actions.add_host_request(cx.ext, tab_id, pattern);
    }
    Ok(())
}
