//! `chrome.action` and `chrome.browserAction` (same members, the two names share one state). `pageAction` reuses the
//! getters and setters through [`shared`] (see `page_action.rs`).

use super::{ApiNamespace, CallCx, Reply};
use crate::action::tab_of;
use crate::host::{Effect, ExtensionHost};
use crate::surfaces::icons_from_details;
use serde_json::{json, Value};

pub struct Action(pub &'static str);

const METHODS: [&str; 14] = [
    "enable", "disable", "isEnabled", "setBadgeTextColor", "getBadgeTextColor", "setIcon", "setBadgeText", "getBadgeText", "setBadgeBackgroundColor", "getBadgeBackgroundColor", "setTitle", "getTitle",
    "setPopup", "getPopup",
];

impl ApiNamespace for Action {
    fn name(&self) -> &'static str {
        self.0
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        let extra: &[&str] = if self.0 == "action" { &["getUserSettings", "openPopup"] } else { &[] };
        METHODS.iter().chain(extra).map(|m| format!("{}.{m}", self.0)).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let name = method.split_once('.').map(|(_, n)| n).unwrap_or("");
        match name {
            "getUserSettings" => Reply::json(json!({ "isOnToolbar": host.is_on_toolbar(cx.ext) })),
            "openPopup" => open_popup(host, cx, fx),
            _ => shared(host, cx, name, args, fx),
        }
    }
}

/// `action.openPopup`: opens the popup of the active tab under the button, like a click would.
fn open_popup(host: &mut ExtensionHost, cx: &CallCx<'_>, fx: &mut Vec<Effect>) -> Reply {
    let Some(tab) = cx.tabs.active_tab(None) else { return Reply::err("Could not find an active browser window.") };
    match host.popup_url(cx.ext, Some(tab.id)) {
        Some(url) => {
            fx.push(Effect::RunAction { extension_id: cx.ext.to_string(), popup_url: Some(url) });
            Reply::ok()
        }
        None => Reply::err("Failed to open popup."),
    }
}

/// The popup of a button for a tab as an absolute URL, `""` when there is none (disabled buttons keep theirs).
pub(super) fn popup_of(host: &ExtensionHost, ext: &str, tab: Option<i64>) -> String {
    let set = host.action_model.get(ext, tab, "popup").and_then(|p| p.as_str().map(String::from));
    let path = set.or_else(|| host.registry.get(ext).and_then(|i| i.manifest.popup().map(String::from))).unwrap_or_default();
    if path.is_empty() || path.starts_with("chrome-extension://") {
        return path;
    }
    format!("chrome-extension://{ext}/{}", path.trim_start_matches('/'))
}

/// A popup must be a page of the extension: a relative path or its own `chrome-extension://` URL.
fn popup_valid(ext: &str, popup: &str) -> bool {
    popup.is_empty() || !popup.contains(':') && !popup.starts_with("//") || popup.starts_with(&format!("chrome-extension://{ext}/"))
}

/// Title of a button for a tab: what `setTitle` stored, else the manifest's `default_title`, else the extension's name.
pub(super) fn title_of(host: &ExtensionHost, ext: &str, tab: Option<i64>) -> String {
    host.action_model
        .get(ext, tab, "title")
        .and_then(|t| t.as_str().map(String::from))
        .or_else(|| host.registry.get(ext).and_then(|i| i.manifest.action.as_ref()?.default_title.clone()))
        .or_else(|| host.registry.get(ext).map(|i| i.name.clone()))
        .unwrap_or_default()
}

/// Members every button namespace has, written against the `action.*` names the models use.
pub(super) fn shared(host: &mut ExtensionHost, cx: &CallCx<'_>, name: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
    let ext = cx.ext;
    let alias = format!("action.{name}");
    let details = args.first().unwrap_or(&Value::Null);
    // Chrome refuses a tab that does not exist, for getters and setters alike.
    if let Some(t) = tab_of(details).filter(|t| cx.tabs.tab(*t).is_none()) {
        return Reply::err(format!("No tab with id: {t}."));
    }
    let tab = tab_of(details);
    let changed = |fx: &mut Vec<Effect>| fx.push(Effect::ActionChanged { extension_id: ext.to_string() });
    match name {
        "setIcon" => match cx.dir(host).ok_or_else(|| "The extension is not loaded.".to_string()).and_then(|d| icons_from_details(&d, ext, details).map_err(|e| e.0)) {
            Ok(set) => {
                host.ui.set_icons(ext, tab, set);
                changed(fx);
                Reply::ok()
            }
            Err(e) => Reply::err(e),
        },
        "getTitle" => Reply::json(json!(title_of(host, ext, tab))),
        "getPopup" => Reply::json(json!(popup_of(host, ext, tab))),
        "setPopup" => {
            let popup = details.get("popup").and_then(|p| p.as_str()).unwrap_or("");
            if !popup_valid(ext, popup) {
                return Reply::err("Invalid value for argument 1. Property 'popup': the popup must be a page of the extension.");
            }
            store(host, cx, &alias, args, fx)
        }
        "enable" | "disable" | "isEnabled" | "setBadgeTextColor" | "getBadgeTextColor" => {
            let r = host.actions.call(ext, &alias, args);
            if name != "isEnabled" && name != "getBadgeTextColor" {
                changed(fx);
            }
            Reply::value(r)
        }
        _ => store(host, cx, &alias, args, fx),
    }
}

/// The badge, title and popup model.
fn store(host: &mut ExtensionHost, cx: &CallCx<'_>, alias: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
    match host.action_model.call(cx.ext, alias, args) {
        Ok(Some(v)) => Reply::json(v),
        Ok(None) => {
            // Setters answer None: the toolbar must redraw, or a cleared badge stays on screen.
            fx.push(Effect::ActionChanged { extension_id: cx.ext.to_string() });
            Reply::ok()
        }
        Err(e) => Reply::err(e.0),
    }
}

impl CallCx<'_> {
    /// Folder of the calling extension.
    pub(super) fn dir(&self, host: &ExtensionHost) -> Option<std::path::PathBuf> {
        host.registry.get(self.ext).map(|i| i.dir.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popups_must_stay_inside_the_extension() {
        assert!(popup_valid("e", ""));
        assert!(popup_valid("e", "popup.html"));
        assert!(popup_valid("e", "/ui/p.html?x=1"));
        assert!(popup_valid("e", "chrome-extension://e/p.html"));
        assert!(!popup_valid("e", "chrome-extension://other/p.html"));
        assert!(!popup_valid("e", "https://evil.example/"));
        assert!(!popup_valid("e", "javascript:alert(1)"));
        assert!(!popup_valid("e", "//evil.example/"));
    }
}
