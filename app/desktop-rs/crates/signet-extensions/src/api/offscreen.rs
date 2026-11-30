//! `chrome.offscreen`.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::{json, Value};

pub struct Offscreen;

impl ApiNamespace for Offscreen {
    fn name(&self) -> &'static str {
        "offscreen"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["createDocument", "closeDocument", "hasDocument"].iter().map(|m| format!("offscreen.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let ext = cx.ext;
        match method {
            "offscreen.createDocument" => match host.offscreen.create(ext, args.first().unwrap_or(&Value::Null)) {
                Ok(url) => {
                    host.offscreen_calls.insert(ext.to_string(), cx.call.id);
                    fx.push(Effect::OffscreenOpen { extension_id: ext.to_string(), url });
                    Reply::Later
                }
                Err(e) => Reply::err(e.0),
            },
            "offscreen.closeDocument" => match host.offscreen.close(ext) {
                Ok(page) => {
                    if let Some(p) = page {
                        fx.push(Effect::OffscreenClose { page_id: p });
                    }
                    Reply::ok()
                }
                Err(e) => Reply::err(e.0),
            },
            _ => Reply::json(json!(host.offscreen.has(ext))),
        }
    }
}
