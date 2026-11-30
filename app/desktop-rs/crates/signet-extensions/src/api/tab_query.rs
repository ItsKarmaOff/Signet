//! `tabs.query` and `tabGroups.query`: the filters, with Chrome's rules.

use super::tab_ops::WINDOW_ID_CURRENT;
use crate::contentscripts::glob_matches;
use crate::tabs::{GroupInfo, TabInfo, WindowInfo};
use crate::urlmatch::MatchPattern;
use serde_json::Value;

/// Windows the filter needs to know about.
pub struct QueryEnv<'a> {
    pub windows: &'a [WindowInfo],
    /// Window of the caller (`currentWindow`, `WINDOW_ID_CURRENT`).
    pub current: Option<i64>,
    pub last_focused: Option<i64>,
}

impl QueryEnv<'_> {
    fn window_type(&self, id: i64) -> &str {
        self.windows.iter().find(|w| w.id == id).map(|w| w.kind.as_str()).unwrap_or("normal")
    }
}

fn flag(q: &Value, key: &str) -> Option<bool> {
    q.get(key).and_then(|v| v.as_bool())
}

/// Parses the `url` filter (a pattern or a list). An invalid pattern is an error, like in Chrome.
pub fn url_patterns(q: &Value) -> Result<Option<Vec<MatchPattern>>, String> {
    let raw: Vec<&str> = match q.get("url") {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(|s| s.as_str()).collect(),
        _ => return Ok(None),
    };
    raw.into_iter().map(|p| MatchPattern::parse(p).ok_or_else(|| format!("Invalid url pattern '{p}'"))).collect::<Result<Vec<_>, _>>().map(Some)
}

/// Does the query look at the page address or title? Such a query only sees tabs the extension may read.
pub fn by_text(q: &Value) -> bool {
    q.get("url").is_some_and(|v| !v.is_null()) || q.get("title").is_some_and(|v| !v.is_null())
}

/// Does `t` pass the filters of `q`? `patterns` come from [`url_patterns`].
pub fn tab_matches(q: &Value, patterns: &Option<Vec<MatchPattern>>, t: &TabInfo, env: &QueryEnv<'_>) -> bool {
    let is = |k: &str, v: bool| flag(q, k).is_none_or(|want| want == v);
    if !(is("active", t.active) && is("pinned", t.pinned) && is("audible", t.audible) && is("muted", t.muted) && is("discarded", t.discarded) && is("autoDiscardable", t.auto_discardable) && is("highlighted", t.highlighted || t.active) && is("frozen", false)) {
        return false;
    }
    let same = |want: Option<i64>| want == Some(t.window_id);
    if flag(q, "currentWindow").is_some_and(|w| w != same(env.current)) || flag(q, "lastFocusedWindow").is_some_and(|w| w != same(env.last_focused)) {
        return false;
    }
    if let Some(w) = q.get("windowId").and_then(|w| w.as_i64()) {
        let want = if w == WINDOW_ID_CURRENT { env.current.unwrap_or(w) } else { w };
        if want != t.window_id {
            return false;
        }
    }
    if q.get("windowType").and_then(|w| w.as_str()).is_some_and(|k| k != env.window_type(t.window_id)) {
        return false;
    }
    if q.get("groupId").and_then(|g| g.as_i64()).is_some_and(|g| g != t.group_id) {
        return false;
    }
    // Signet tabs never sit in a split view the API knows about.
    if q.get("splitViewId").and_then(|g| g.as_i64()).is_some_and(|g| g != -1) {
        return false;
    }
    if q.get("status").and_then(|s| s.as_str()).is_some_and(|s| s != t.status()) {
        return false;
    }
    if q.get("index").and_then(|i| i.as_i64()).is_some_and(|i| i != t.index) {
        return false;
    }
    if q.get("title").and_then(|s| s.as_str()).is_some_and(|p| !glob_matches(p, &t.title)) {
        return false;
    }
    patterns.as_ref().is_none_or(|ps| ps.iter().any(|p| p.matches(&t.url)))
}

/// Does `g` pass the filters of `tabGroups.query`?
pub fn group_matches(q: &Value, g: &GroupInfo, env: &QueryEnv<'_>) -> bool {
    if flag(q, "collapsed").is_some_and(|c| c != g.collapsed) || flag(q, "shared").is_some_and(|s| s) {
        return false;
    }
    if q.get("color").and_then(|c| c.as_str()).is_some_and(|c| c != g.color) {
        return false;
    }
    if q.get("title").and_then(|t| t.as_str()).is_some_and(|p| !glob_matches(p, &g.title)) {
        return false;
    }
    match q.get("windowId").and_then(|w| w.as_i64()) {
        Some(WINDOW_ID_CURRENT) => env.current.is_none_or(|c| c == g.window_id),
        Some(w) => w == g.window_id,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tab(id: i64, window: i64, url: &str, title: &str) -> TabInfo {
        TabInfo { id, window_id: window, index: id - 1, url: url.into(), title: title.into(), group_id: -1, auto_discardable: true, ..Default::default() }
    }

    fn env(windows: &[WindowInfo]) -> QueryEnv<'_> {
        QueryEnv { windows, current: Some(1), last_focused: Some(1) }
    }

    fn run(q: Value, t: &TabInfo) -> bool {
        let windows = [WindowInfo::main(1), WindowInfo::main(2)];
        let patterns = url_patterns(&q).expect("patterns");
        tab_matches(&q, &patterns, t, &env(&windows))
    }

    #[test]
    fn booleans_and_numbers_filter_exactly() {
        let mut t = tab(3, 1, "https://a.test/", "A");
        t.pinned = true;
        t.muted = true;
        assert!(run(json!({ "pinned": true, "muted": true, "audible": false, "index": 2 }), &t));
        assert!(!run(json!({ "pinned": false }), &t));
        assert!(!run(json!({ "index": 0 }), &t));
        assert!(run(json!({ "groupId": -1, "frozen": false, "autoDiscardable": true }), &t));
        assert!(!run(json!({ "groupId": 5 }), &t));
        assert!(!run(json!({ "splitViewId": 7 }), &t) && run(json!({ "splitViewId": -1 }), &t));
    }

    #[test]
    fn the_active_tab_counts_as_highlighted() {
        let mut t = tab(1, 1, "https://a.test/", "A");
        t.active = true;
        assert!(run(json!({ "highlighted": true, "active": true }), &t));
    }

    #[test]
    fn windows_current_last_focused_and_type() {
        let t = tab(1, 2, "https://a.test/", "A");
        assert!(!run(json!({ "currentWindow": true }), &t));
        assert!(run(json!({ "currentWindow": false }), &t));
        assert!(run(json!({ "windowId": 2 }), &t));
        assert!(!run(json!({ "windowId": WINDOW_ID_CURRENT }), &t));
        assert!(!run(json!({ "lastFocusedWindow": true }), &t));
        assert!(run(json!({ "windowType": "normal" }), &t));
        assert!(!run(json!({ "windowType": "popup" }), &t));
    }

    #[test]
    fn status_distinguishes_loading_complete_and_unloaded() {
        let mut t = tab(1, 1, "https://a.test/", "A");
        assert!(run(json!({ "status": "complete" }), &t));
        t.loading = true;
        assert!(run(json!({ "status": "loading" }), &t));
        t.discarded = true;
        assert!(run(json!({ "status": "unloaded", "discarded": true }), &t));
        assert!(!run(json!({ "status": "loading" }), &t));
    }

    #[test]
    fn url_patterns_and_title_globs() {
        let t = tab(1, 1, "https://www.example.com/a/b", "Hello world");
        assert!(run(json!({ "url": "*://*.example.com/*" }), &t));
        assert!(run(json!({ "url": ["https://other.test/*", "<all_urls>"] }), &t));
        assert!(!run(json!({ "url": "https://other.test/*" }), &t));
        assert!(run(json!({ "title": "Hello*" }), &t));
        assert!(!run(json!({ "title": "world" }), &t));
        assert_eq!(url_patterns(&json!({ "url": "nonsense" })).unwrap_err(), "Invalid url pattern 'nonsense'");
        assert!(by_text(&json!({ "title": "x" })) && !by_text(&json!({ "active": true })));
    }

    #[test]
    fn group_filters() {
        let g = GroupInfo { id: 5, window_id: 1, title: "Work".into(), color: "blue".into(), collapsed: false };
        let windows = [WindowInfo::main(1)];
        let e = env(&windows);
        assert!(group_matches(&json!({ "color": "blue", "collapsed": false, "title": "W*" }), &g, &e));
        assert!(!group_matches(&json!({ "collapsed": true }), &g, &e));
        assert!(!group_matches(&json!({ "color": "red" }), &g, &e));
        assert!(group_matches(&json!({ "windowId": WINDOW_ID_CURRENT }), &g, &e));
        assert!(!group_matches(&json!({ "windowId": 9 }), &g, &e));
    }
}
