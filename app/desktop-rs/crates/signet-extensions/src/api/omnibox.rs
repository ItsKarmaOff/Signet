//! `chrome.omnibox`. The keyword session and the rows are in `omnibox.rs` (crate root); the address bar drives them
//! through `ExtensionHost::omnibox_*`.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use crate::omnibox::parse_suggestions;
use serde_json::Value;

pub struct Omnibox;

impl ApiNamespace for Omnibox {
    fn name(&self) -> &'static str {
        "omnibox"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["setDefaultSuggestion", "sendSuggestions"].iter().map(|m| format!("omnibox.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        match method {
            "omnibox.setDefaultSuggestion" => {
                let Some(d) = args.first().and_then(|s| s.get("description")).and_then(|d| d.as_str()) else { return Reply::err("Invalid value for argument 1. Property 'description': Expected string.") };
                host.ui.omnibox.set_default(cx.ext, d);
            }
            _ => {
                // The page's `suggest` callback. An answer for an older text is ignored, like Chrome does.
                let id = args.first().and_then(|i| i.as_u64()).unwrap_or(0);
                host.ui.omnibox.suggestions(cx.ext, id, parse_suggestions(args.get(1).unwrap_or(&Value::Null)));
            }
        }
        fx.push(Effect::ActionChanged { extension_id: String::new() });
        Reply::ok()
    }
}
