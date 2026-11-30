//! `chrome.runtime`: messaging between contexts and extensions, contexts, and the small members of the extension itself.

use super::{errors, ApiNamespace, CallCx, Reply};
use crate::commands::CommandPlatform;
use crate::context_kind::ContextKind;
use crate::contexts::{background_context, filter_contexts, page_context, ExtensionContext};
use crate::host::{Effect, ExtensionHost};
use crate::manifest::BackgroundEntry;
use crate::messaging::{Kind, MsgContext, Target};
use serde_json::{json, Value};

pub struct Runtime;

const PUBLIC: [&str; 9] = ["getContexts", "sendMessage", "connect", "openOptionsPage", "reload", "setUninstallURL", "getPlatformInfo", "connectNative", "sendNativeMessage"];
const INTERNAL: [&str; 7] = ["__reply", "__accept", "__decline", "__portPost", "__portClose", "__openContext", "__closeContext"];

impl ApiNamespace for Runtime {
    fn name(&self) -> &'static str {
        "runtime"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        PUBLIC.iter().chain(INTERNAL.iter()).map(|m| format!("runtime.{m}")).collect()
    }

    fn internal(&self, method: &str) -> Option<&'static [&'static str]> {
        method.strip_prefix("runtime.").filter(|m| INTERNAL.contains(m)).map(|_| &[][..])
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let ext = cx.ext;
        let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let ctx_id = cx.ctx.id.as_str();
        match method {
            "runtime.getContexts" => Reply::json(Value::Array(filter_contexts(contexts_of(host, ext), a(0)))),
            "runtime.__openContext" => {
                // The kind comes from what the app knows about the frame, never from the payload.
                let kind = match cx.ctx.kind {
                    ContextKind::Worker => Kind::Worker,
                    ContextKind::ContentScript | ContextKind::UserScript => Kind::ContentScript,
                    _ => Kind::Page,
                };
                let info = a(0);
                host.messaging.open_context(MsgContext {
                    id: ctx_id.to_string(),
                    kind,
                    extension_id: ext.to_string(),
                    tab_id: info.get("tabId").and_then(|t| t.as_i64()),
                    frame_id: info.get("frameId").and_then(|t| t.as_i64()).unwrap_or(0),
                    url: cx.ctx.url.clone(),
                });
                Reply::ok()
            }
            "runtime.__closeContext" => {
                let d = host.messaging.close_context(ctx_id);
                host.deliveries(d, fx);
                Reply::ok()
            }
            "runtime.sendMessage" => {
                let (target, message) = send_args(args, host.cfg.api_binder);
                let target = match route(host, ext, target) {
                    Ok(t) => t,
                    Err(e) => return Reply::err(e),
                };
                let d = host.messaging.send(ctx_id, cx.call.id, message, target);
                host.deliver_with_tabs(d, cx.tabs, fx);
                Reply::Later
            }
            "runtime.__reply" => {
                let r = a(1);
                let flag = |k: &str| r.get(k).and_then(|b| b.as_bool()) == Some(true);
                let d = host.messaging.reply(ctx_id, a(0).as_u64().unwrap_or(0), flag("handled"), flag("hasListener"), r.get("response").cloned().unwrap_or(Value::Null));
                host.deliveries(d, fx);
                Reply::ok()
            }
            "runtime.connect" => {
                let name = a(1).get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                let target = match route(host, ext, a(0).as_str()) {
                    Ok(t) => t,
                    Err(e) => return Reply::err(e),
                };
                match host.messaging.connect(ctx_id, &name, target) {
                    Ok((id, d)) => {
                        host.deliver_with_tabs(d, cx.tabs, fx);
                        Reply::json(json!(id))
                    }
                    Err(e) => Reply::err(e),
                }
            }
            "runtime.__accept" => {
                let d = host.messaging.accept_port(ctx_id, a(0).as_u64().unwrap_or(0));
                host.deliveries(d, fx);
                Reply::ok()
            }
            "runtime.__decline" => {
                let d = host.messaging.decline_port(ctx_id, a(0).as_u64().unwrap_or(0));
                host.deliveries(d, fx);
                Reply::ok()
            }
            "runtime.__portPost" => {
                let d = host.messaging.post(ctx_id, a(0).as_u64().unwrap_or(0), a(1).clone());
                host.deliveries(d, fx);
                Reply::ok()
            }
            "runtime.__portClose" => {
                let d = host.messaging.close_port(a(0).as_u64().unwrap_or(0), ctx_id);
                host.deliveries(d, fx);
                Reply::ok()
            }
            "runtime.connectNative" => match a(0).as_str() {
                Some(app) => match host.native_connect(ext, ctx_id, app, None, fx) {
                    Ok(port) => Reply::json(json!(port)),
                    Err(e) => Reply::err(e),
                },
                None => Reply::err(errors::invocation(method)),
            },
            "runtime.sendNativeMessage" => match a(0).as_str() {
                Some(app) => match host.native_connect(ext, ctx_id, app, Some((cx.call.id, a(1).clone())), fx) {
                    Ok(_) => Reply::Later,
                    Err(e) => Reply::err(e),
                },
                None => Reply::err(errors::invocation(method)),
            },
            "runtime.openOptionsPage" => {
                fx.push(Effect::OpenOptions { extension_id: ext.to_string() });
                Reply::ok()
            }
            "runtime.reload" => {
                if let Some(i) = host.registry.get(ext) {
                    fx.push(Effect::ReloadExtension { id: ext.to_string(), dir: i.dir.clone() });
                }
                Reply::ok()
            }
            "runtime.setUninstallURL" => {
                match a(0).as_str() {
                    Some(u) if u.starts_with("http://") || u.starts_with("https://") => {
                        host.uninstall_urls.insert(ext.to_string(), u.to_string());
                    }
                    _ => {
                        host.uninstall_urls.remove(ext);
                    }
                }
                Reply::ok()
            }
            "runtime.getPlatformInfo" => {
                let os = match host.cfg.platform {
                    CommandPlatform::Darwin => "mac",
                    CommandPlatform::Win32 => "win",
                    CommandPlatform::Linux => "linux",
                };
                let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x86-64" };
                Reply::json(json!({ "os": os, "arch": arch, "nacl_arch": arch }))
            }
            _ => Reply::err(errors::not_supported(method)),
        }
    }
}

/// `sendMessage([extensionId], message, [options])`: full arity from the binder, guessed from the shape for the old installer.
fn send_args(args: &[Value], full: bool) -> (Option<&str>, Value) {
    let a = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
    if full {
        return (args.first().and_then(|v| v.as_str()), a(1));
    }
    match args.first().and_then(|v| v.as_str()) {
        Some(id) if args.len() > 1 => (Some(id), a(1)),
        _ => (None, a(0)),
    }
}

/// Where a message to `target` goes: the own extension, or another one that accepts messages from this extension.
fn route(host: &ExtensionHost, from: &str, target: Option<&str>) -> Result<Target, String> {
    let Some(id) = target.filter(|t| !t.is_empty() && *t != from) else { return Ok(Target::Extension) };
    if !host.external_allowed(from, id) {
        return Err(errors::RECEIVER_MISSING.into());
    }
    Ok(Target::External(id.to_string()))
}

/// Every context of the extension the host knows of, in `runtime.ExtensionContext` shape.
fn contexts_of(host: &ExtensionHost, ext: &str) -> Vec<ExtensionContext> {
    let mut out: Vec<ExtensionContext> = Vec::new();
    if let Some(BackgroundEntry::ServiceWorker { path, .. }) = host.registry.get(ext).map(|i| i.manifest.background_entry()) {
        if host.events.running_workers(ext) > 0 {
            out.push(background_context(ext, &format!("chrome-extension://{ext}/{path}")));
        }
    }
    out.extend(host.offscreen.contexts(ext));
    let popup = host.popup_url(ext, None).map(|u| u.split(['?', '#']).next().unwrap_or("").to_string());
    for c in host.messaging.contexts_of(ext) {
        let page_id = c.id.rsplit('-').next().and_then(|n| n.parse::<i64>().ok());
        if c.kind != Kind::Page || page_id.is_some_and(|p| host.offscreen.owns(p)) {
            continue;
        }
        let kind = if popup.as_deref() == Some(c.url.split(['?', '#']).next().unwrap_or("")) { "POPUP" } else { "TAB" };
        let mut v = page_context(ext, page_id.unwrap_or(0), &c.url, kind);
        if let (Some(tab), "TAB") = (c.tab_id, kind) {
            v["tabId"] = json!(tab);
            v["windowId"] = json!(1);
        }
        out.push(v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_message_arguments_in_both_styles() {
        let id = "a".repeat(32);
        assert_eq!(send_args(&[Value::Null, json!("m"), Value::Null], true), (None, json!("m")));
        assert_eq!(send_args(&[json!(id), json!({ "k": 1 }), Value::Null], true), (Some(id.as_str()), json!({ "k": 1 })));
        assert_eq!(send_args(&[json!("m")], false), (None, json!("m")));
        assert_eq!(send_args(&[json!(id), json!("m")], false), (Some(id.as_str()), json!("m")));
    }
}
