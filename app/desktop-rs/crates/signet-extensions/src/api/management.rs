//! `chrome.i18n` (the page script reads every message once) and `chrome.management.getSelf`.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::{json, Value};

pub struct I18n;

impl ApiNamespace for I18n {
    fn name(&self) -> &'static str {
        "i18n"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        vec!["i18n.getAllMessages".into()]
    }

    /// Plumbing of the page script: `getMessage` runs there, from these messages.
    fn internal(&self, _: &str) -> Option<&'static [&'static str]> {
        Some(&[])
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, _: &str, _: &[Value], _: &mut Vec<Effect>) -> Reply {
        Reply::json(host.all_messages(cx.ext, cx.manifest))
    }
}

pub struct Management;

impl ApiNamespace for Management {
    fn name(&self) -> &'static str {
        "management"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        vec!["management.getSelf".into()]
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, _: &str, _: &[Value], _: &mut Vec<Effect>) -> Reply {
        match host.registry.get(cx.ext) {
            Some(i) => Reply::json(ExtensionHost::management_info(i)),
            None => Reply::json(json!(null)),
        }
    }
}
