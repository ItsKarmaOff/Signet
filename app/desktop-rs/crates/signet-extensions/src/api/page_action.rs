//! `chrome.pageAction` (MV2): a toolbar button that exists only for the tabs where the extension called `show`.
//! The title, popup and icon share the model of the action buttons (an MV2 extension has one kind of button).

use super::action::shared;
use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;

pub struct PageAction;

impl ApiNamespace for PageAction {
    fn name(&self) -> &'static str {
        "pageAction"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["show", "hide", "setTitle", "getTitle", "setIcon", "setPopup", "getPopup"].iter().map(|m| format!("pageAction.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let name = method.strip_prefix("pageAction.").unwrap_or("");
        match name {
            "show" | "hide" => {
                let Some(tab) = args.first().and_then(|t| t.as_i64()) else { return Reply::err("Invalid value for argument 1. Expected integer.") };
                if cx.tabs.tab(tab).is_none() {
                    return Reply::err(format!("No tab with id: {tab}."));
                }
                host.ui.set_page_shown(cx.ext, tab, name == "show");
                fx.push(Effect::ActionChanged { extension_id: cx.ext.to_string() });
                Reply::ok()
            }
            _ => shared(host, cx, name, args, fx),
        }
    }
}
