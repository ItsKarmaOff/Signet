//! `chrome.commands` and `chrome.contextMenus`.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;

pub struct Commands;

impl ApiNamespace for Commands {
    fn name(&self) -> &'static str {
        "commands"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        vec!["commands.getAll".into()]
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, _: &str, _: &[Value], _: &mut Vec<Effect>) -> Reply {
        Reply::json(host.commands.get_all(cx.ext))
    }
}

pub struct ContextMenus;

impl ApiNamespace for ContextMenus {
    fn name(&self) -> &'static str {
        "contextMenus"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["create", "update", "remove", "removeAll"].iter().map(|m| format!("contextMenus.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        Reply::value(host.menus.call(cx.ext, method, args))
    }
}
