//! The error texts of the dispatcher, in one place. Chrome's own wording where Chrome has one.

use crate::messaging::NO_RECEIVER;

/// The extension is not loaded (disabled, removed, or the call came late).
pub const NOT_LOADED: &str = "Extension context invalidated.";

/// Calling a member Signet does not implement (the only text for "unsupported", see `assets/api-status`).
pub fn not_supported(path: &str) -> String {
    format!("chrome.{path} is not supported in Signet.")
}

/// The member exists in Chrome but not for this context, manifest version, platform or manifest.
pub fn not_available(path: &str) -> String {
    format!("chrome.{path} is not available in this context.")
}

/// The member needs a permission the extension does not hold.
pub fn permission(perms: &[String]) -> String {
    format!("Access to extension API denied: the '{}' permission is required.", perms.join("' or '"))
}

/// Arguments of the wrong shape (page JavaScript can be tampered with, so the host checks them again).
pub fn invocation(path: &str) -> String {
    format!("Error in invocation of {path}: No matching signature.")
}

pub fn no_tab(id: i64) -> String {
    format!("No tab with id: {id}.")
}

pub const NO_ACTIVE_TAB: &str = "No tab found.";
pub const RECEIVER_MISSING: &str = NO_RECEIVER;
