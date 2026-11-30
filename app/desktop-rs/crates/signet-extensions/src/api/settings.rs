//! `ChromeSetting` objects: `chrome.proxy.settings` and the `chrome.privacy` settings. The set of settings is the host's.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use crate::shared::SETTING_METHODS;
use serde_json::Value;

pub struct Settings;

impl ApiNamespace for Settings {
    fn name(&self) -> &'static str {
        "settings"
    }

    fn methods(&self, host: &ExtensionHost) -> Vec<String> {
        host.settings.keys().iter().flat_map(|k| SETTING_METHODS.iter().map(move |op| format!("{k}.{op}"))).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        let r = host.settings.call(cx.ext, method, args);
        host.refresh_holders();
        Reply::value(r)
    }
}
