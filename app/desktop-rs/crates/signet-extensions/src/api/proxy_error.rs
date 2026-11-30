//! `chrome.proxy.onProxyError`: network errors that come from the proxy setup rather than from the site.

use crate::common::Emitter;
use crate::host::{Effect, ExtensionHost};
use crate::shared::PROXY_ERROR_EVENT;
use serde_json::json;

/// Whether a `net::ERR_*` name is a proxy error, and if so whether it is fatal (Chrome falls back to a direct
/// connection for the non fatal ones, so the page still loads).
pub fn classify(error: &str) -> Option<bool> {
    let name = error.strip_prefix("net::").unwrap_or(error);
    match name {
        "ERR_MANDATORY_PROXY_CONFIGURATION_FAILED" | "ERR_PROXY_AUTH_UNSUPPORTED" | "ERR_PROXY_CERTIFICATE_INVALID" | "ERR_UNSUPPORTED_AUTH_SCHEME" => Some(true),
        "ERR_PROXY_CONNECTION_FAILED" | "ERR_TUNNEL_CONNECTION_FAILED" | "ERR_PROXY_AUTH_REQUESTED" | "ERR_PAC_SCRIPT_FAILED" | "ERR_PAC_STATUS_NOT_OK" | "ERR_PAC_NOT_IN_DHCP" | "ERR_PROXY_CONFIG_CHANGED" => Some(false),
        _ => None,
    }
}

impl ExtensionHost {
    /// A request failed with `error` (`net::ERR_...`). Extensions with the `proxy` permission hear about proxy errors
    /// only; anything else is ignored.
    pub fn proxy_error(&mut self, error: &str, details: &str) -> Vec<Effect> {
        let Some(fatal) = classify(error) else { return Vec::new() };
        for id in self.out.extensions_with("proxy") {
            self.out.emit(&id, PROXY_ERROR_EVENT, vec![json!({ "fatal": fatal, "error": error, "details": details })], false, false);
        }
        self.pumped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_proxy_errors_count_and_some_are_fatal() {
        assert_eq!(classify("net::ERR_PROXY_CONNECTION_FAILED"), Some(false));
        assert_eq!(classify("net::ERR_MANDATORY_PROXY_CONFIGURATION_FAILED"), Some(true));
        assert_eq!(classify("net::ERR_NAME_NOT_RESOLVED"), None);
    }
}
