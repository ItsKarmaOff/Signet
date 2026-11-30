//! Where an extension API call comes from. Shared by the dispatcher (availability and permission gate)
//! and by the isolation work (which world a bridge message comes from). Mirrors Chromium's `Feature::Context`.

use serde::{Deserialize, Serialize};

/// The kind of JavaScript context that made a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextKind {
    /// Background service worker (or the generated background page that stands in for it).
    Worker,
    /// A page served from `chrome-extension://<id>/` (popup, options, tab, side panel, offscreen, sandbox).
    ExtensionPage,
    /// A content script in its own (isolated) world.
    ContentScript,
    /// A user script (`chrome.userScripts`) in the USER_SCRIPT world.
    UserScript,
    /// An ordinary web page (only `externally_connectable` messaging is allowed).
    WebPage,
}

/// What an extension page is used for (`runtime.ContextType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageType {
    Background,
    Popup,
    Tab,
    Options,
    SidePanel,
    Offscreen,
    Sandbox,
}

impl ContextKind {
    /// Only these kinds may call privileged APIs; a web page or a content script is restricted.
    pub fn is_privileged(self) -> bool {
        matches!(self, ContextKind::Worker | ContextKind::ExtensionPage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_extension_origins_are_privileged() {
        assert!(ContextKind::Worker.is_privileged());
        assert!(ContextKind::ExtensionPage.is_privileged());
        assert!(!ContextKind::ContentScript.is_privileged());
        assert!(!ContextKind::UserScript.is_privileged());
        assert!(!ContextKind::WebPage.is_privileged());
    }

    #[test]
    fn serializes_in_snake_case() {
        assert_eq!(serde_json::to_string(&ContextKind::ContentScript).unwrap(), "\"content_script\"");
        assert_eq!(serde_json::to_string(&PageType::SidePanel).unwrap(), "\"side_panel\"");
    }
}
