//! `chrome.declarativeNetRequest`.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;

pub struct DeclarativeNetRequest;

const METHODS: [&str; 13] = [
    "updateDynamicRules", "getDynamicRules", "updateSessionRules", "getSessionRules", "isRegexSupported", "getEnabledRulesets", "updateEnabledRulesets",
    "getAvailableStaticRuleCount", "getMatchedRules", "testMatchOutcome", "setExtensionActionOptions", "updateStaticRules", "getDisabledRuleIds",
];

impl ApiNamespace for DeclarativeNetRequest {
    fn name(&self) -> &'static str {
        "declarativeNetRequest"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        METHODS.iter().map(|m| format!("declarativeNetRequest.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        Reply::value(host.dnr.call(cx.ext, method, args))
    }
}
