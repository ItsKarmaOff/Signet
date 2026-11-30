//! `chrome.windows`: Signet shows one window at a time, so the API reports one window.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::{json, Value};

pub struct Windows;

/// `windows.WINDOW_ID_CURRENT`.
const WINDOW_ID_CURRENT: i64 = -2;

impl ApiNamespace for Windows {
    fn name(&self) -> &'static str {
        "windows"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["getAll", "getCurrent", "get", "getLastFocused"].iter().map(|m| format!("windows.{m}")).collect()
    }

    fn call(&self, _: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        let current = cx.tabs.active_tab(None).map(|t| t.window_id).unwrap_or(1);
        let window = |id: i64| json!({ "id": id, "focused": true, "incognito": false, "type": "normal", "state": "normal", "alwaysOnTop": false });
        match method {
            "windows.getAll" => Reply::json(json!([window(current)])),
            "windows.getCurrent" | "windows.getLastFocused" => Reply::json(window(current)),
            _ => {
                let id = args.first().and_then(|a| a.as_i64()).filter(|i| *i != WINDOW_ID_CURRENT).unwrap_or(current);
                if id == current { Reply::json(window(id)) } else { Reply::err(format!("No window with id: {id}.")) }
            }
        }
    }
}
