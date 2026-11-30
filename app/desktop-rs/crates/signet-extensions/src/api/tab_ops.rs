//! What `tabs`, `windows` and `tabGroups` ask the browser to do, and the checks they share.
//!
//! The namespaces validate against the [`TabHost`] snapshot (ids exist, arguments make sense) and leave as one of these
//! operations; the app carries it out and answers with raw Chrome objects, which `ExtensionHost::browser_done` scrubs for
//! the caller (see `Pending::Scrub`).

use super::CallCx;
use crate::host::ExtensionHost;
use crate::tabs::{TabHost, TabInfo, WindowInfo};
use crate::urlmatch::{can_access_url, Access};
use serde_json::Value;

/// `windows.WINDOW_ID_NONE` and `windows.WINDOW_ID_CURRENT`.
pub const WINDOW_ID_NONE: i64 = -1;
pub const WINDOW_ID_CURRENT: i64 = -2;
/// `tabs.TAB_ID_NONE`, `tabGroups.TAB_GROUP_ID_NONE`.
pub const TAB_ID_NONE: i64 = -1;
pub const TAB_GROUP_ID_NONE: i64 = -1;

/// Zoom range of the engine, and the zoom step of one `setZoom` unit.
pub const MIN_ZOOM: f64 = 0.25;
pub const MAX_ZOOM: f64 = 5.0;

#[derive(Debug, Clone, PartialEq)]
pub enum TabOp {
    /// `tabs.create`. A relative `url` is already resolved against the extension; `window_id` and `opener` exist.
    Create { url: Option<String>, active: bool, pinned: bool, index: Option<i64>, window_id: i64, opener: Option<i64> },
    Update { tab_id: i64, url: Option<String>, muted: Option<bool>, pinned: Option<bool>, active: bool, auto_discardable: Option<bool>, opener: Option<i64> },
    /// Closes the tabs in order; `then` is the error to answer with after the ones before it went (an unknown id).
    Remove { ids: Vec<i64>, then: Option<String> },
    Reload { tab_id: i64, bypass_cache: bool },
    Duplicate { tab_id: i64 },
    GoBack { tab_id: i64 },
    GoForward { tab_id: i64 },
    /// `tabs.move`: `index` -1 is the end. Answered with the moved tabs (an array, or one tab for one id given as a number).
    Move { ids: Vec<i64>, window_id: i64, index: i64, single: bool },
    Discard { tab_id: i64 },
    /// `tabs.group`: into group `group_id`, or a new one.
    Group { ids: Vec<i64>, group_id: Option<i64>, window_id: i64 },
    Ungroup { ids: Vec<i64> },
    /// `tabs.setZoom`; factor 0 restores the default zoom.
    Zoom { tab_id: i64, factor: f64 },
    ZoomSettings { tab_id: i64, mode: String, scope: String },
    /// `tabs.highlight`: the tab becomes the active one; answered with the populated window.
    Highlight { tab_id: i64, window_id: i64 },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Bounds {
    pub left: Option<i64>,
    pub top: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

impl Bounds {
    pub fn any(&self) -> bool {
        self.left.is_some() || self.top.is_some() || self.width.is_some() || self.height.is_some()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WindowOp {
    /// `windows.create`: open `urls` as tabs (or move the tab `tab_id`) in a window. `incognito` opens a private window.
    Create { urls: Vec<String>, tab_id: Option<i64>, focused: bool, incognito: bool, state: Option<String>, bounds: Bounds, kind: String },
    Update { window_id: i64, state: Option<String>, focused: Option<bool>, bounds: Bounds },
    Remove { window_id: i64 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum GroupOp {
    Update { group_id: i64, title: Option<String>, color: Option<String>, collapsed: Option<bool> },
    /// `index` is a tab index of the window, -1 the end.
    Move { group_id: i64, index: i64, window_id: i64 },
}

/// The nine `tabGroups.Color` names, in the order the schema lists them.
pub const GROUP_COLORS: [&str; 9] = ["grey", "blue", "red", "yellow", "green", "pink", "purple", "cyan", "orange"];

pub fn no_window(id: i64) -> String {
    format!("No window with id: {id}.")
}

pub fn no_group(id: i64) -> String {
    format!("No group with id: {id}.")
}

/// Window of the calling context: the one of its tab, else the focused one, else the first.
pub fn current_window(host: &ExtensionHost, cx: &CallCx<'_>) -> Option<WindowInfo> {
    let windows = cx.tabs.windows();
    let of_tab = host.messaging.context(&cx.ctx.id).and_then(|c| c.tab_id).and_then(|id| cx.tabs.tab(id)).and_then(|t| windows.iter().find(|w| w.id == t.window_id));
    of_tab.or_else(|| windows.iter().find(|w| w.focused)).or_else(|| windows.first()).cloned()
}

pub fn last_focused_window(tabs: &dyn TabHost) -> Option<WindowInfo> {
    let windows = tabs.windows();
    windows.iter().find(|w| w.focused).or_else(|| windows.first()).cloned()
}

/// A window id as given to an API: `None` and `WINDOW_ID_CURRENT` mean the current window; anything else must exist.
pub fn resolve_window(host: &ExtensionHost, cx: &CallCx<'_>, id: Option<i64>) -> Result<i64, String> {
    match id {
        None | Some(WINDOW_ID_CURRENT) => current_window(host, cx).map(|w| w.id).ok_or_else(|| "No current window".to_string()),
        Some(id) => cx.tabs.windows().iter().find(|w| w.id == id).map(|w| w.id).ok_or_else(|| no_window(id)),
    }
}

/// A tab id as given to an API: `None` is the active tab of the current window.
pub fn resolve_tab(host: &ExtensionHost, cx: &CallCx<'_>, id: Option<i64>) -> Result<TabInfo, String> {
    match id {
        Some(id) => cx.tabs.tab(id).ok_or_else(|| super::errors::no_tab(id)),
        None => {
            let window = current_window(host, cx).map(|w| w.id);
            cx.tabs.active_tab(window).ok_or_else(|| super::errors::NO_ACTIVE_TAB.to_string())
        }
    }
}

/// May the extension see the url, title and icon of a tab? It needs the `tabs` permission or a host permission for the page.
pub fn tab_visible(access: &Access, ext: &str, url: &str) -> bool {
    if access.permissions.iter().any(|p| p == "tabs") {
        return true;
    }
    let hosts_only = Access { permissions: vec![], origins: access.origins.clone() };
    can_access_url(&hosts_only, ext, url)
}

/// Removes what the extension may not see from a Chrome tab object (`url`, `title`, `favIconUrl`, `pendingUrl`).
pub fn scrub_tab(tab: &mut Value, visible: bool) {
    if visible {
        return;
    }
    if let Some(o) = tab.as_object_mut() {
        for k in ["url", "title", "favIconUrl", "pendingUrl"] {
            o.remove(k);
        }
    }
}

/// Scrubs a raw answer: a tab, a list of tabs, or a window with `tabs`. Each tab is judged by its own `url`.
pub fn scrub_value(v: &mut Value, ext: &str, access: &Access) {
    match v {
        Value::Array(list) => list.iter_mut().for_each(|t| scrub_value(t, ext, access)),
        Value::Object(o) => {
            if let Some(Value::Array(tabs)) = o.get_mut("tabs") {
                tabs.iter_mut().for_each(|t| scrub_value(t, ext, access));
            }
            if o.contains_key("windowId") && o.contains_key("index") {
                let visible = tab_visible(access, ext, o.get("url").and_then(|u| u.as_str()).unwrap_or(""));
                scrub_tab(v, visible);
            }
        }
        _ => {}
    }
}

/// Integers of a `number | number[]` argument.
pub fn int_list(v: &Value) -> Vec<i64> {
    match v {
        Value::Array(l) => l.iter().filter_map(|n| n.as_i64()).collect(),
        n => n.as_i64().into_iter().collect(),
    }
}

/// Nearest Chrome color name for a Signet group hue.
pub fn color_of_hue(hue: f64) -> &'static str {
    const HUES: [(&str, f64); 8] = [("blue", 215.0), ("green", 140.0), ("purple", 265.0), ("orange", 28.0), ("pink", 330.0), ("cyan", 180.0), ("yellow", 48.0), ("red", 0.0)];
    let dist = |a: f64, b: f64| {
        let d = (a - b).abs() % 360.0;
        d.min(360.0 - d)
    };
    HUES.iter().min_by(|x, y| dist(hue, x.1).total_cmp(&dist(hue, y.1))).map(|h| h.0).unwrap_or("blue")
}

/// Signet hue for a Chrome color name. Signet has no grey: it becomes blue.
pub fn hue_of_color(color: &str) -> f64 {
    match color {
        "green" => 140.0,
        "purple" => 265.0,
        "orange" => 28.0,
        "pink" => 330.0,
        "cyan" => 180.0,
        "yellow" => 48.0,
        "red" => 0.0,
        _ => 215.0,
    }
}

/// A URL given by an extension: relative ones are pages of the extension; `javascript:` is refused like Chrome does.
pub fn resolve_url(ext: &str, url: &str) -> Result<String, String> {
    let lower = url.trim_start().to_ascii_lowercase();
    if lower.starts_with("javascript:") {
        return Err("I'm sorry. I'm afraid I can't do that.".into());
    }
    if url.contains("://") || ["about:", "data:", "blob:", "mailto:"].iter().any(|p| lower.starts_with(p)) {
        return Ok(url.to_string());
    }
    Ok(format!("chrome-extension://{ext}/{}", url.trim_start_matches('/')))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn urls_are_resolved_against_the_extension_and_javascript_is_refused() {
        assert_eq!(resolve_url("abc", "page.html").as_deref(), Ok("chrome-extension://abc/page.html"));
        assert_eq!(resolve_url("abc", "/a/b.html").as_deref(), Ok("chrome-extension://abc/a/b.html"));
        assert_eq!(resolve_url("abc", "https://x.test/").as_deref(), Ok("https://x.test/"));
        assert_eq!(resolve_url("abc", "about:blank").as_deref(), Ok("about:blank"));
        assert!(resolve_url("abc", " JavaScript:alert(1)").is_err());
    }

    #[test]
    fn colors_and_hues_round_trip_for_the_eight_signet_hues() {
        for c in GROUP_COLORS.iter().filter(|c| **c != "grey") {
            assert_eq!(color_of_hue(hue_of_color(c)), *c);
        }
        assert_eq!(color_of_hue(hue_of_color("grey")), "blue");
        assert_eq!(color_of_hue(355.0), "red");
        assert_eq!(color_of_hue(220.0), "blue");
    }

    #[test]
    fn scrubbing_hides_the_page_of_a_tab_the_extension_may_not_see() {
        let tab = json!({ "id": 1, "index": 0, "windowId": 1, "url": "https://a.test/", "title": "A", "favIconUrl": "x", "pendingUrl": "y" });
        let none = Access::default();
        let mut t = tab.clone();
        scrub_value(&mut t, ID, &none);
        assert_eq!(t, json!({ "id": 1, "index": 0, "windowId": 1 }));
        let tabs = Access { permissions: vec!["tabs".into()], origins: vec![] };
        let mut t = tab.clone();
        scrub_value(&mut t, ID, &tabs);
        assert_eq!(t, tab);
        // Host permission for one page only: the window's tabs are judged one by one.
        let host = Access { permissions: vec![], origins: vec!["https://a.test/*".into()] };
        let other = json!({ "id": 2, "index": 1, "windowId": 1, "url": "https://b.test/", "title": "B" });
        let mut w = json!({ "id": 1, "tabs": [tab.clone(), other] });
        scrub_value(&mut w, ID, &host);
        assert_eq!(w["tabs"][0], tab);
        assert_eq!(w["tabs"][1], json!({ "id": 2, "index": 1, "windowId": 1 }));
    }

    #[test]
    fn lists_accept_a_number_or_an_array() {
        assert_eq!(int_list(&json!(3)), [3]);
        assert_eq!(int_list(&json!([1, 2])), [1, 2]);
        assert!(int_list(&Value::Null).is_empty());
    }
}
