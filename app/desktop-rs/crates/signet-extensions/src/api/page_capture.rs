//! `chrome.pageCapture`: `saveAsMHTML` is `Page.captureSnapshot` in the engine. The host answers with the MHTML text and the
//! page binder (`assets/api-cdp-bindings.js`) wraps it in the `Blob` Chrome returns.

use super::browser::{BrowserOp, Pending};
use super::debugger::CdpOp;
use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;

pub struct PageCapture;

impl ApiNamespace for PageCapture {
    fn name(&self) -> &'static str {
        "pageCapture"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        vec!["pageCapture.saveAsMHTML".into()]
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, _method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let Some(tab_id) = args.first().and_then(|d| d.get("tabId")).and_then(|t| t.as_i64()) else { return Reply::err("Invalid tab id.") };
        let Some(tab) = cx.tabs.tab(tab_id) else { return Reply::err(format!("No tab with id: {tab_id}.")) };
        // Chrome cannot snapshot its own pages or other extensions' pages.
        if let Some(why) = super::debugger::restricted(&tab.url, cx.ext) {
            return Reply::err(why);
        }
        host.browser(cx, fx, Pending::Plain, BrowserOp::Cdp(CdpOp::Mhtml { tab_id }))
    }
}
