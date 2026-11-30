//! `chrome.scripting` and `chrome.userScripts`. The domain code is in `scripting` and `userscripts`; the host side
//! (jobs for the app, dynamic content scripts) is in `host::scripting_ext`.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{scripting_ext, Effect, ExtensionHost};
use serde_json::Value;

pub struct Scripting(pub &'static str);

impl ApiNamespace for Scripting {
    fn name(&self) -> &'static str {
        self.0
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        scripting_ext::methods_of(self.0)
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        match host.scripting_call(cx.call, method, args, cx.manifest, cx.tabs, fx) {
            Some(r) => Reply::Now(r),
            None => Reply::Later,
        }
    }
}
