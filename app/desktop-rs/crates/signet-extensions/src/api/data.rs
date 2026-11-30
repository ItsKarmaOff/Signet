//! The data namespaces: cookies, browsingData, contentSettings, history, bookmarks, topSites, sessions, search and
//! readingList. The models are in their own modules; `host::data_calls` answers what the host can and turns the rest into
//! `BrowserOp::Data` for the app.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{data_calls, Effect, ExtensionHost};
use serde_json::Value;

pub struct Data(pub &'static str);

impl ApiNamespace for Data {
    fn name(&self) -> &'static str {
        self.0
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        data_calls::methods_of(self.0)
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let (result, effects) = host.data_call(cx.call, method, args, cx.manifest);
        fx.extend(effects);
        match result {
            Some(r) => Reply::Now(r),
            None => Reply::Later,
        }
    }
}
