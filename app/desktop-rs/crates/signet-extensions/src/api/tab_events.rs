//! Events of `tabs`, `windows` and `tabGroups`. The app finds what changed (it compares snapshots) and calls
//! [`ExtensionHost::emit_tab_event`]; the host builds each extension's arguments, hiding the url, title and icon of
//! tabs the extension may not see, and queues them like any other event (listener registry, lazy wake).

use super::tab_ops::{scrub_tab, tab_visible};
use crate::common::Emitter;
use crate::host::{Effect, ExtensionHost};
use crate::tabs::{GroupInfo, TabInfo, WindowInfo, ZoomSettings};
use crate::urlmatch::Access;
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum TabEvent {
    Created(TabInfo),
    /// `change` holds every property that changed, as `onUpdated`'s `changeInfo` (sensitive ones included).
    Updated { tab: TabInfo, change: Map<String, Value> },
    Moved { tab_id: i64, window_id: i64, from: i64, to: i64 },
    Activated { tab_id: i64, window_id: i64 },
    Highlighted { window_id: i64, tab_ids: Vec<i64> },
    Removed { tab_id: i64, window_id: i64, window_closing: bool },
    Attached { tab_id: i64, window_id: i64, position: i64 },
    Detached { tab_id: i64, window_id: i64, position: i64 },
    Replaced { added: i64, removed: i64 },
    ZoomChange { tab_id: i64, old: f64, new: f64, settings: ZoomSettings },
    WindowCreated(WindowInfo),
    WindowRemoved(i64),
    /// `WINDOW_ID_NONE` (-1) when no Signet window has the focus.
    WindowFocus(i64),
    WindowBounds(WindowInfo),
    GroupCreated(GroupInfo),
    GroupUpdated(GroupInfo),
    GroupMoved(GroupInfo),
    GroupRemoved(GroupInfo),
}

/// Keys of `changeInfo` that carry the page's identity.
const SENSITIVE_CHANGES: [&str; 3] = ["url", "title", "favIconUrl"];

impl TabEvent {
    /// The events (name and arguments) this one makes for an extension; none when it has nothing to tell it.
    pub fn render(&self, ext: &str, access: &Access) -> Vec<(&'static str, Vec<Value>)> {
        let has_groups = access.permissions.iter().any(|p| p == "tabGroups");
        match self {
            TabEvent::Created(t) => {
                let mut tab = t.to_chrome_tab(true);
                scrub_tab(&mut tab, tab_visible(access, ext, &t.url));
                vec![("tabs.onCreated", vec![tab])]
            }
            TabEvent::Updated { tab, change } => {
                let visible = tab_visible(access, ext, &tab.url);
                let mut change = change.clone();
                if !visible {
                    SENSITIVE_CHANGES.iter().for_each(|k| {
                        change.remove(*k);
                    });
                }
                if change.is_empty() {
                    return vec![];
                }
                let mut t = tab.to_chrome_tab(true);
                scrub_tab(&mut t, visible);
                vec![("tabs.onUpdated", vec![json!(tab.id), Value::Object(change), t])]
            }
            TabEvent::Moved { tab_id, window_id, from, to } => vec![("tabs.onMoved", vec![json!(tab_id), json!({ "windowId": window_id, "fromIndex": from, "toIndex": to })])],
            TabEvent::Activated { tab_id, window_id } => vec![
                ("tabs.onActivated", vec![json!({ "tabId": tab_id, "windowId": window_id })]),
                // Deprecated names, still delivered to Manifest V2 extensions.
                ("tabs.onActiveChanged", vec![json!(tab_id), json!({ "windowId": window_id })]),
                ("tabs.onSelectionChanged", vec![json!(tab_id), json!({ "windowId": window_id })]),
            ],
            TabEvent::Highlighted { window_id, tab_ids } => vec![
                ("tabs.onHighlighted", vec![json!({ "windowId": window_id, "tabIds": tab_ids })]),
                ("tabs.onHighlightChanged", vec![json!({ "windowId": window_id, "tabIds": tab_ids })]),
            ],
            TabEvent::Removed { tab_id, window_id, window_closing } => vec![("tabs.onRemoved", vec![json!(tab_id), json!({ "windowId": window_id, "isWindowClosing": window_closing })])],
            TabEvent::Attached { tab_id, window_id, position } => vec![("tabs.onAttached", vec![json!(tab_id), json!({ "newWindowId": window_id, "newPosition": position })])],
            TabEvent::Detached { tab_id, window_id, position } => vec![("tabs.onDetached", vec![json!(tab_id), json!({ "oldWindowId": window_id, "oldPosition": position })])],
            TabEvent::Replaced { added, removed } => vec![("tabs.onReplaced", vec![json!(added), json!(removed)])],
            TabEvent::ZoomChange { tab_id, old, new, settings } => {
                vec![("tabs.onZoomChange", vec![json!({ "tabId": tab_id, "oldZoomFactor": old, "newZoomFactor": new, "zoomSettings": settings.to_json() })])]
            }
            TabEvent::WindowCreated(w) => vec![("windows.onCreated", vec![w.to_json(None)])],
            TabEvent::WindowRemoved(id) => vec![("windows.onRemoved", vec![json!(id)])],
            TabEvent::WindowFocus(id) => vec![("windows.onFocusChanged", vec![json!(id)])],
            TabEvent::WindowBounds(w) => vec![("windows.onBoundsChanged", vec![w.to_json(None)])],
            TabEvent::GroupCreated(g) if has_groups => vec![("tabGroups.onCreated", vec![g.to_json()])],
            TabEvent::GroupUpdated(g) if has_groups => vec![("tabGroups.onUpdated", vec![g.to_json()])],
            TabEvent::GroupMoved(g) if has_groups => vec![("tabGroups.onMoved", vec![g.to_json()])],
            TabEvent::GroupRemoved(g) if has_groups => vec![("tabGroups.onRemoved", vec![g.to_json()])],
            TabEvent::GroupCreated(_) | TabEvent::GroupUpdated(_) | TabEvent::GroupMoved(_) | TabEvent::GroupRemoved(_) => vec![],
        }
    }
}

impl ExtensionHost {
    /// Tells every extension about a change of the tabs, windows or groups.
    pub fn emit_tab_event(&mut self, ev: &TabEvent) -> Vec<Effect> {
        self.wp6_tab_event(ev);
        let ids: Vec<String> = self.active.iter().cloned().collect();
        for id in ids {
            let Some(item) = self.registry.get(&id).filter(|i| i.enabled) else { continue };
            let manifest = item.manifest.raw.clone();
            let access = self.access_of(&id, &manifest);
            for (name, args) in ev.render(&id, &access) {
                self.out.emit(&id, name, args, true, true);
            }
        }
        self.pumped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn access(perms: &[&str]) -> Access {
        Access { permissions: perms.iter().map(|s| s.to_string()).collect(), origins: vec![] }
    }

    fn tab() -> TabInfo {
        TabInfo { id: 4, window_id: 1, url: "https://a.test/".into(), title: "A".into(), ..Default::default() }
    }

    fn names(ev: &TabEvent, a: &Access) -> Vec<&'static str> {
        ev.render(ID, a).into_iter().map(|(n, _)| n).collect()
    }

    #[test]
    fn created_hides_the_page_from_an_extension_without_the_tabs_permission() {
        let ev = TabEvent::Created(tab());
        let plain = ev.render(ID, &access(&[]));
        assert!(plain[0].1[0].get("url").is_none() && plain[0].1[0]["id"] == 4);
        let full = ev.render(ID, &access(&["tabs"]));
        assert_eq!(full[0].1[0]["url"], "https://a.test/");
    }

    #[test]
    fn updated_drops_the_sensitive_changes_and_stays_silent_when_nothing_is_left() {
        let mut change = Map::new();
        change.insert("title".into(), json!("B"));
        let ev = TabEvent::Updated { tab: tab(), change: change.clone() };
        assert!(ev.render(ID, &access(&[])).is_empty());
        change.insert("audible".into(), json!(true));
        let ev = TabEvent::Updated { tab: tab(), change };
        let out = ev.render(ID, &access(&[]));
        assert_eq!(out[0].1[1], json!({ "audible": true }));
        let out = ev.render(ID, &access(&["tabs"]));
        assert_eq!(out[0].1[1], json!({ "title": "B", "audible": true }));
        assert_eq!(out[0].1[0], json!(4));
    }

    #[test]
    fn move_remove_attach_detach_have_chromes_shapes() {
        let a = access(&[]);
        let moved = TabEvent::Moved { tab_id: 4, window_id: 1, from: 0, to: 2 }.render(ID, &a);
        assert_eq!(moved[0], ("tabs.onMoved", vec![json!(4), json!({ "windowId": 1, "fromIndex": 0, "toIndex": 2 })]));
        let removed = TabEvent::Removed { tab_id: 4, window_id: 1, window_closing: true }.render(ID, &a);
        assert_eq!(removed[0].1[1], json!({ "windowId": 1, "isWindowClosing": true }));
        assert_eq!(TabEvent::Attached { tab_id: 4, window_id: 2, position: 3 }.render(ID, &a)[0].1[1], json!({ "newWindowId": 2, "newPosition": 3 }));
        assert_eq!(TabEvent::Detached { tab_id: 4, window_id: 1, position: 0 }.render(ID, &a)[0].1[1], json!({ "oldWindowId": 1, "oldPosition": 0 }));
        assert_eq!(TabEvent::Replaced { added: 5, removed: 4 }.render(ID, &a)[0].1, vec![json!(5), json!(4)]);
    }

    #[test]
    fn activation_also_raises_the_deprecated_events_and_highlight_lists_the_tabs() {
        let a = access(&[]);
        assert_eq!(names(&TabEvent::Activated { tab_id: 4, window_id: 1 }, &a), ["tabs.onActivated", "tabs.onActiveChanged", "tabs.onSelectionChanged"]);
        let h = TabEvent::Highlighted { window_id: 1, tab_ids: vec![4, 5] }.render(ID, &a);
        assert_eq!(h[0].1[0], json!({ "windowId": 1, "tabIds": [4, 5] }));
    }

    #[test]
    fn zoom_change_carries_the_settings() {
        let out = TabEvent::ZoomChange { tab_id: 4, old: 1.0, new: 1.2, settings: ZoomSettings::default() }.render(ID, &access(&[]));
        assert_eq!(out[0].1[0]["zoomSettings"], json!({ "mode": "automatic", "scope": "per-origin", "defaultZoomFactor": 1.0 }));
        assert_eq!(out[0].1[0]["newZoomFactor"], 1.2);
    }

    #[test]
    fn group_events_need_the_tab_groups_permission() {
        let g = GroupInfo { id: 9, window_id: 1, title: "T".into(), color: "red".into(), collapsed: false };
        assert!(TabEvent::GroupCreated(g.clone()).render(ID, &access(&["tabs"])).is_empty());
        let out = TabEvent::GroupUpdated(g).render(ID, &access(&["tabGroups"]));
        assert_eq!(out[0].0, "tabGroups.onUpdated");
        assert_eq!(out[0].1[0]["shared"], false);
    }

    #[test]
    fn window_events() {
        let a = access(&[]);
        assert_eq!(TabEvent::WindowFocus(-1).render(ID, &a)[0], ("windows.onFocusChanged", vec![json!(-1)]));
        assert_eq!(TabEvent::WindowRemoved(1).render(ID, &a)[0].0, "windows.onRemoved");
        let c = TabEvent::WindowCreated(WindowInfo::main(1)).render(ID, &a);
        assert_eq!(c[0].1[0]["type"], "normal");
        assert!(c[0].1[0].get("tabs").is_none());
    }
}
