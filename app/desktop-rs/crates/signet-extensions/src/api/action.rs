//! `chrome.action` and `chrome.browserAction` (same members, the two names share one state).

use super::{ApiNamespace, CallCx, Reply};
use crate::action::set_icon;
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;

pub struct Action(pub &'static str);

const METHODS: [&str; 13] = [
    "enable", "disable", "isEnabled", "setBadgeTextColor", "getBadgeTextColor", "setIcon", "setBadgeText", "getBadgeText", "setBadgeBackgroundColor",
    "getBadgeBackgroundColor", "setTitle", "getTitle", "setPopup",
];

impl ApiNamespace for Action {
    fn name(&self) -> &'static str {
        self.0
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        METHODS.iter().chain(["getPopup"].iter()).map(|m| format!("{}.{m}", self.0)).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let name = method.split_once('.').map(|(_, n)| n).unwrap_or("");
        let alias = format!("action.{name}");
        match name {
            // Icons given by path are drawn by the toolbar from the manifest.
            "setIcon" => {
                if let Ok(u) = set_icon(cx.ext, args.first().unwrap_or(&Value::Null)) {
                    fx.push(Effect::SetActionIcon(u));
                }
                Reply::ok()
            }
            "enable" | "disable" | "isEnabled" | "setBadgeTextColor" | "getBadgeTextColor" => Reply::value(host.actions.call(cx.ext, &alias, args)),
            _ => match host.action_model.call(cx.ext, &alias, args) {
                Ok(Some(v)) => Reply::json(v),
                Ok(None) => {
                    // Setters answer None: the toolbar must redraw, or a cleared badge stays on screen.
                    fx.push(Effect::ActionChanged { extension_id: cx.ext.to_string() });
                    Reply::ok()
                }
                Err(e) => Reply::err(e.0),
            },
        }
    }
}
