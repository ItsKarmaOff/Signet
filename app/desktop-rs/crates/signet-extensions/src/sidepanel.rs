//! `chrome.sidePanel` model: options per tab and global, panel behavior, and which extension's panel is open.
//! The app shows `visible()` in the sidebar area and reports user actions back through `ExtensionHost::side_panel_*`.

use crate::manifest_ui::rel_path;
use serde_json::{json, Value};
use std::collections::HashMap;

/// What `setOptions` stored. Missing fields fall through to the global value, then to the manifest.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PanelOptions {
    pub path: Option<String>,
    pub enabled: Option<bool>,
}

/// Options after resolution for one tab.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub enabled: bool,
    pub path: Option<String>,
}

impl Resolved {
    pub fn to_json(&self) -> Value {
        let mut o = json!({ "enabled": self.enabled });
        if let Some(p) = &self.path {
            o["path"] = json!(p);
        }
        o
    }
}

/// Where a panel was opened: for one tab only (it follows that tab), or for the window (it stays when tabs change).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Tab(i64),
    Window,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Open {
    pub ext: String,
    pub scope: Scope,
}

/// A panel as the sidebar area shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Visible {
    pub ext: String,
    /// Path inside the extension.
    pub path: String,
    pub tab: Option<i64>,
}

#[derive(Default)]
pub struct SidePanels {
    global: HashMap<String, PanelOptions>,
    tabs: HashMap<String, HashMap<i64, PanelOptions>>,
    open_on_action: HashMap<String, bool>,
    open: Option<Open>,
    /// What the last `tick` reported, to raise `onOpened` / `onClosed` on changes only.
    reported: Option<Visible>,
}

/// Why `setOptions` refused.
#[derive(Debug, PartialEq, Eq)]
pub struct BadPath;

impl SidePanels {
    /// `setOptions`: merges the given fields. The path must stay inside the extension.
    pub fn set_options(&mut self, ext: &str, tab: Option<i64>, options: &Value) -> Result<(), BadPath> {
        let path = match options.get("path").filter(|p| !p.is_null()) {
            Some(p) => Some(p.as_str().and_then(rel_path).ok_or(BadPath)?),
            None => None,
        };
        let enabled = options.get("enabled").and_then(|e| e.as_bool());
        let slot = match tab {
            Some(t) => self.tabs.entry(ext.to_string()).or_default().entry(t).or_default(),
            None => self.global.entry(ext.to_string()).or_default(),
        };
        if path.is_some() {
            slot.path = path;
        }
        if enabled.is_some() {
            slot.enabled = enabled;
        }
        Ok(())
    }

    pub fn resolve(&self, ext: &str, tab: Option<i64>, manifest_default: Option<&str>) -> Resolved {
        let own = tab.and_then(|t| self.tabs.get(ext)?.get(&t));
        let global = self.global.get(ext);
        let pick = |f: fn(&PanelOptions) -> Option<String>| own.and_then(f).or_else(|| global.and_then(f));
        Resolved {
            enabled: own.and_then(|o| o.enabled).or_else(|| global.and_then(|g| g.enabled)).unwrap_or(true),
            path: pick(|o| o.path.clone()).or_else(|| manifest_default.map(String::from)),
        }
    }

    /// Is `path` a panel page of `ext` (manifest default or a path given to `setOptions`)? Used to tell the panel's page
    /// from a tab showing the same extension page.
    pub fn knows_path(&self, ext: &str, path: &str, manifest_default: Option<&str>) -> bool {
        let path = path.trim_start_matches('/');
        let own = |o: &PanelOptions| o.path.as_deref() == Some(path);
        manifest_default == Some(path) || self.global.get(ext).is_some_and(own) || self.tabs.get(ext).is_some_and(|t| t.values().any(own))
    }

    pub fn set_behavior(&mut self, ext: &str, open_on_action_click: bool) {
        self.open_on_action.insert(ext.to_string(), open_on_action_click);
    }

    pub fn opens_on_action(&self, ext: &str) -> bool {
        self.open_on_action.get(ext).copied().unwrap_or(false)
    }

    /// Opens `ext`'s panel (another extension's panel closes: the sidebar shows one).
    pub fn open(&mut self, ext: &str, scope: Scope) {
        self.open = Some(Open { ext: ext.to_string(), scope });
    }

    /// Closes the panel of `ext` (for a tab scope, only when that tab's panel is the open one). True when something closed.
    pub fn close(&mut self, ext: &str, tab: Option<i64>) -> bool {
        let matches = self.open.as_ref().is_some_and(|o| o.ext == ext && (tab.is_none() || matches!(o.scope, Scope::Window) || o.scope == Scope::Tab(tab.unwrap_or(-1))));
        if matches {
            self.open = None;
        }
        matches
    }

    /// The user toggled the button or closed the panel: closes whichever is open.
    pub fn close_any(&mut self) -> Option<Open> {
        self.open.take()
    }

    pub fn open_state(&self) -> Option<&Open> {
        self.open.as_ref()
    }

    /// The panel to show while `active_tab` is active, given the manifest default path of the open extension.
    pub fn visible(&self, active_tab: Option<i64>, default_path: &dyn Fn(&str) -> Option<String>) -> Option<Visible> {
        let o = self.open.as_ref()?;
        let tab = match o.scope {
            Scope::Tab(t) if Some(t) != active_tab => return None,
            Scope::Tab(t) => Some(t),
            Scope::Window => None,
        };
        let r = self.resolve(&o.ext, active_tab, default_path(&o.ext).as_deref());
        if !r.enabled {
            return None;
        }
        Some(Visible { ext: o.ext.clone(), path: r.path?, tab })
    }

    /// Compares `now` with what was reported before: `(closed, opened)` to raise events for.
    pub fn transition(&mut self, now: Option<Visible>) -> (Option<Visible>, Option<Visible>) {
        if self.reported == now {
            return (None, None);
        }
        let closed = std::mem::replace(&mut self.reported, now.clone());
        (closed, now)
    }

    pub fn forget_tab(&mut self, tab: i64) {
        for per in self.tabs.values_mut() {
            per.remove(&tab);
        }
        if self.open.as_ref().is_some_and(|o| o.scope == Scope::Tab(tab)) {
            self.open = None;
        }
    }

    pub fn forget_extension(&mut self, ext: &str) {
        self.global.remove(ext);
        self.tabs.remove(ext);
        self.open_on_action.remove(ext);
        if self.open.as_ref().is_some_and(|o| o.ext == ext) {
            self.open = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dflt(ext: &str) -> Option<String> {
        (ext == "e").then(|| "default.html".to_string())
    }

    #[test]
    fn options_merge_and_fall_back_tab_then_global_then_manifest() {
        let mut s = SidePanels::default();
        assert_eq!(s.resolve("e", Some(1), Some("m.html")), Resolved { enabled: true, path: Some("m.html".into()) });
        s.set_options("e", None, &json!({ "path": "/g.html" })).unwrap();
        s.set_options("e", Some(1), &json!({ "enabled": false })).unwrap();
        assert_eq!(s.resolve("e", Some(1), Some("m.html")), Resolved { enabled: false, path: Some("g.html".into()) });
        assert_eq!(s.resolve("e", Some(2), Some("m.html")), Resolved { enabled: true, path: Some("g.html".into()) });
        // A later call only changes the fields it carries.
        s.set_options("e", Some(1), &json!({ "enabled": true, "path": "t.html" })).unwrap();
        s.set_options("e", Some(1), &json!({ "enabled": false })).unwrap();
        assert_eq!(s.resolve("e", Some(1), None).path.as_deref(), Some("t.html"));
        assert_eq!(s.set_options("e", None, &json!({ "path": "../x.html" })), Err(BadPath));
        assert_eq!(s.resolve("e", None, None).to_json(), json!({ "enabled": true, "path": "g.html" }));
        assert_eq!(s.resolve("zz", None, None).to_json(), json!({ "enabled": true }));
    }

    #[test]
    fn a_tab_panel_follows_its_tab_and_a_window_panel_stays() {
        let mut s = SidePanels::default();
        s.open("e", Scope::Tab(3));
        assert_eq!(s.visible(Some(3), &dflt), Some(Visible { ext: "e".into(), path: "default.html".into(), tab: Some(3) }));
        assert_eq!(s.visible(Some(4), &dflt), None);
        s.open("e", Scope::Window);
        assert_eq!(s.visible(Some(4), &dflt).map(|v| v.tab), Some(None));
        s.set_options("e", Some(4), &json!({ "enabled": false })).unwrap();
        assert_eq!(s.visible(Some(4), &dflt), None, "disabled for this tab");
        assert!(s.visible(Some(5), &dflt).is_some());
    }

    #[test]
    fn without_any_path_nothing_shows() {
        let mut s = SidePanels::default();
        s.open("other", Scope::Window);
        assert_eq!(s.visible(Some(1), &dflt), None);
    }

    #[test]
    fn close_respects_the_tab_and_forget_cleans_up() {
        let mut s = SidePanels::default();
        s.open("e", Scope::Tab(3));
        assert!(!s.close("e", Some(4)));
        assert!(!s.close("x", Some(3)));
        assert!(s.close("e", Some(3)));
        s.open("e", Scope::Tab(3));
        s.forget_tab(3);
        assert!(s.open_state().is_none());
        s.open("e", Scope::Window);
        assert!(s.close("e", Some(9)));
        s.open("e", Scope::Window);
        s.forget_extension("e");
        assert!(s.open_state().is_none());
        s.set_behavior("e", true);
        assert!(s.opens_on_action("e"));
        s.forget_extension("e");
        assert!(!s.opens_on_action("e"));
    }

    #[test]
    fn transitions_report_changes_once() {
        let mut s = SidePanels::default();
        let v = Visible { ext: "e".into(), path: "p.html".into(), tab: None };
        assert_eq!(s.transition(None), (None, None));
        assert_eq!(s.transition(Some(v.clone())), (None, Some(v.clone())));
        assert_eq!(s.transition(Some(v.clone())), (None, None));
        let w = Visible { ext: "f".into(), path: "q.html".into(), tab: None };
        assert_eq!(s.transition(Some(w.clone())), (Some(v), Some(w.clone())));
        assert_eq!(s.transition(None), (Some(w), None));
    }
}
