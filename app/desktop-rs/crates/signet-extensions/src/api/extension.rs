//! `chrome.extension` (the Manifest V2 leftovers). `getURL`, `getViews`, `getBackgroundPage` and the deprecated calls run in
//! the page script (they need the page's own window); the two access questions are answered here.
//!
//! Signet runs extensions in normal windows only, so none of them is allowed in incognito. Content scripts do run on
//! `file:` pages, so file access is granted.

use super::{errors, ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;

pub struct Extension;

impl ApiNamespace for Extension {
    fn name(&self) -> &'static str {
        "extension"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        vec!["extension.isAllowedIncognitoAccess".into(), "extension.isAllowedFileSchemeAccess".into()]
    }

    fn call(&self, _: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, _: &[Value], _: &mut Vec<Effect>) -> Reply {
        match method {
            "extension.isAllowedIncognitoAccess" => Reply::json(Value::Bool(false)),
            "extension.isAllowedFileSchemeAccess" => Reply::json(Value::Bool(crate::isolation::file_scheme_allowed(cx.ext))),
            _ => Reply::err(errors::not_supported(method)),
        }
    }
}
