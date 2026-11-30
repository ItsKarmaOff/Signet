//! `chrome.webRequest`, `chrome.webNavigation` and `chrome.downloads`, plus the proxy authentication calls of
//! `webRequest.onAuthRequired`. The models are in `webrequest`, `webnavigation`, `downloads` and `auth`; the host side
//! is in `host::web`.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{web, Effect, ExtensionHost};
use crate::shared::{AUTH_LISTENERS_METHOD, AUTH_RESPONSE_METHOD};
use serde_json::Value;

pub struct Web(pub &'static str);

/// What the extension needs for the proxy credentials calls of the page script.
const AUTH_PERMISSIONS: &[&str] = &["webRequest", "webRequestAuthProvider"];
/// What the page scripts' own registration calls need.
const REQUEST_PERMISSIONS: &[&str] = &["webRequest"];
const NAVIGATION_PERMISSIONS: &[&str] = &["webNavigation"];
const DOWNLOAD_PERMISSIONS: &[&str] = &["downloads"];

impl ApiNamespace for Web {
    fn name(&self) -> &'static str {
        self.0
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        let mut m = web::methods_of(self.0);
        if self.0 == "webRequest" {
            m.push(AUTH_LISTENERS_METHOD.into());
            m.push(AUTH_RESPONSE_METHOD.into());
        }
        m
    }

    fn internal(&self, method: &str) -> Option<&'static [&'static str]> {
        let name = method.split_once('.').map(|(_, n)| n).unwrap_or("");
        if method == AUTH_LISTENERS_METHOD || method == AUTH_RESPONSE_METHOD {
            return Some(AUTH_PERMISSIONS);
        }
        if !name.starts_with("__") {
            return None;
        }
        Some(match self.0 {
            "webRequest" => REQUEST_PERMISSIONS,
            "webNavigation" => NAVIGATION_PERMISSIONS,
            _ => DOWNLOAD_PERMISSIONS,
        })
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
        if method == AUTH_RESPONSE_METHOD {
            let now = host.now();
            for (key, outcome) in host.auth.respond(cx.ext, cx.ctx, a(0), a(1), now) {
                fx.push(Effect::ProxyAuth { key, outcome });
            }
            return Reply::ok();
        }
        if method == AUTH_LISTENERS_METHOD {
            let n = a(0).as_u64().unwrap_or(0) as usize;
            for (key, outcome) in host.auth.set_listeners(cx.ext, cx.ctx, n) {
                fx.push(Effect::ProxyAuth { key, outcome });
            }
            return Reply::ok();
        }
        Reply::Now(host.web_call(cx.call, method, args, cx.tabs, fx))
    }
}
