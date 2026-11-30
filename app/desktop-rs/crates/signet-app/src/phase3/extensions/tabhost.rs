//! `TabHost` over a snapshot of the core state. The snapshot is taken on the main thread right before each call, so the
//! trait object (which must be `Send + Sync`) holds plain data only. The few operations that change the browser are
//! queued in `actions` and run by the caller after the call.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};
use signet_extensions::tabs::{GroupInfo, TabHost, TabInfo, WindowInfo, ZoomSettings};
use signet_web::{FrameTarget, ViewId, WebView};

use super::bridge::tab_number;
use super::ops_tabs::group_number;
use crate::browser::Core;

/// What a call asked the browser to do through the `TabHost`.
#[derive(Debug, Clone, PartialEq)]
pub enum HostAction {
    Activate(String),
}

#[derive(Default)]
pub struct SnapHost {
    pub tabs: Vec<TabInfo>,
    pub active: Option<i64>,
    /// Extension id to folder, for `read_extension_file`.
    pub dirs: HashMap<String, PathBuf>,
    /// Tab number to the view that shows it (loaded tabs only).
    pub views: HashMap<i64, ViewId>,
    /// Tab number to the Signet tab id.
    pub core_ids: HashMap<i64, String>,
    pub actions: Mutex<Vec<HostAction>>,
    /// Space the tabs belong to (switching space swaps the whole list).
    pub space: String,
    pub windows: Vec<WindowInfo>,
    pub groups: Vec<GroupInfo>,
    /// Group number to the Signet group id.
    pub group_core: HashMap<i64, String>,
    css: AtomicU64,
}

impl SnapHost {
    pub fn take_actions(&self) -> Vec<HostAction> {
        self.actions.lock().map(|mut a| std::mem::take(&mut *a)).unwrap_or_default()
    }
}

/// Extension view of every tab of the active space (favorites and pinned ones included), in the bar's order.
pub fn snapshot(core: &Core, dirs: HashMap<String, PathBuf>) -> SnapHost {
    let state = core.state();
    let active = core.active_tab_id();
    let track = core.phase3.extensions.rt.as_ref().map(|r| &r.track);
    let default_zoom = f64::from(state.settings.default_zoom.unwrap_or(100)) / 100.0;
    let mut host = SnapHost { dirs, space: state.active_space_id.clone(), ..Default::default() };
    for (index, id) in signet_core::model::tab_ids_in_order(state).iter().enumerate() {
        let Some(tab) = state.tabs.get(id) else { continue };
        let number = tab_number(id);
        let location = signet_core::model::locate::locate(state, id);
        let pinned = location.as_ref().is_some_and(|l| l.zone != signet_core::types::Zone::Today);
        let group = location.as_ref().and_then(|l| l.item.group().map(group_number));
        let is_active = active.as_deref() == Some(id.as_str());
        if let Some(v) = core.views.view_of(id) {
            host.views.insert(number, v.id());
        }
        host.core_ids.insert(number, id.clone());
        if is_active {
            host.active = Some(number);
        }
        let bounds = core.views.view_of(id).map(|v| v.bounds());
        let opener = track.and_then(|t| t.opener_of(id, state)).map(|o| tab_number(&o));
        let (mode, scope) = track.and_then(|t| t.zoom_mode(id)).unwrap_or(("automatic".into(), "per-origin".into()));
        host.tabs.push(TabInfo {
            id: number,
            window_id: 1,
            index: index as i64,
            active: is_active,
            pinned,
            highlighted: is_active,
            incognito: false,
            url: tab.url.clone(),
            title: tab.custom_title.clone().unwrap_or_else(|| tab.title.clone()),
            fav_icon_url: tab.favicon.clone(),
            loading: tab.loading,
            audible: tab.audible,
            muted: tab.muted,
            // The active tab always has a view, even in the instant before it is created.
            discarded: !tab.loaded && !is_active,
            width: bounds.map(|b| b.width as i64).unwrap_or(0),
            height: bounds.map(|b| b.height as i64).unwrap_or(0),
            group_id: group.unwrap_or(-1),
            opener_tab_id: opener,
            auto_discardable: !track.is_some_and(|t| t.no_discard(id)),
            pending_url: None,
            last_accessed: (tab.last_active > 0).then_some(tab.last_active as f64),
            can_go_back: tab.can_go_back,
            can_go_forward: tab.can_go_forward,
            zoom: tab.zoom.map(|z| f64::from(z) / 100.0),
            zoom_settings: ZoomSettings { mode, scope, default_zoom_factor: default_zoom },
        });
    }
    let space = signet_core::model::locate::active_space(state);
    for (gid, header) in space.groups.iter().flatten() {
        let number = group_number(gid);
        host.group_core.insert(number, gid.clone());
        host.groups.push(GroupInfo { id: number, window_id: 1, title: header.name.clone(), color: signet_extensions::api::tab_ops::color_of_hue(header.hue).into(), collapsed: !header.open });
    }
    if let Some(w) = &core.win {
        let state_name = if w.fullscreen { "fullscreen" } else { track.map_or("normal", |t| t.window_state()) };
        host.windows.push(WindowInfo {
            id: 1,
            focused: w.active,
            incognito: false,
            kind: "normal".into(),
            state: state_name.into(),
            always_on_top: false,
            left: Some(w.origin.0 as i64),
            top: Some(w.origin.1 as i64),
            width: Some(w.size.0 as i64),
            height: Some(w.size.1 as i64),
        });
    }
    host
}

/// The window as `windows.Window` (the host fills in `tabs` when asked).
fn window_json(host: &SnapHost) -> Value {
    host.windows.first().map(|w| w.to_json(None)).unwrap_or_else(|| json!({ "id": 1, "focused": true, "incognito": false, "type": "normal", "state": "normal", "alwaysOnTop": false }))
}

impl TabHost for SnapHost {
    fn tab(&self, tab_id: i64) -> Option<TabInfo> {
        self.tabs.iter().find(|t| t.id == tab_id).cloned()
    }

    fn active_tab(&self, _window_id: Option<i64>) -> Option<TabInfo> {
        self.active.and_then(|id| self.tab(id))
    }

    fn insert_css(&self, tab_id: i64, css: &str, _origin: &str) -> Result<String, String> {
        let view = self.views.get(&tab_id).and_then(|v| WebView::from_id(*v)).ok_or_else(|| format!("No tab with id: {tab_id}."))?;
        let key = format!("signet-ext-css-{}", self.css.fetch_add(1, Ordering::Relaxed));
        view.insert_css(&FrameTarget::Main, &key, css);
        Ok(format!("{tab_id}:{key}"))
    }

    fn remove_css(&self, tab_id: i64, key: &str) {
        let key = key.split_once(':').map(|(_, k)| k).unwrap_or(key);
        if let Some(view) = self.views.get(&tab_id).and_then(|v| WebView::from_id(*v)) {
            view.remove_css(&FrameTarget::Main, key);
        }
    }

    fn activate_at(&self, index: i64, _window_id: Option<i64>) -> Option<Value> {
        let tab = self.tabs.iter().find(|t| t.index == index)?;
        let id = self.core_ids.get(&tab.id)?.clone();
        if let Ok(mut a) = self.actions.lock() {
            a.push(HostAction::Activate(id));
        }
        Some(window_json(self))
    }

    fn all_tab_ids(&self) -> Vec<i64> {
        self.tabs.iter().map(|t| t.id).collect()
    }

    fn windows(&self) -> Vec<WindowInfo> {
        self.windows.clone()
    }

    fn groups(&self) -> Vec<GroupInfo> {
        self.groups.clone()
    }

    fn read_extension_file(&self, extension_id: &str, file: &str) -> Result<String, String> {
        let dir = self.dirs.get(extension_id).ok_or("Unknown extension.")?;
        let path = signet_extensions::urlmatch::extension_file_path(dir, extension_id, file).ok_or("File outside the extension.")?;
        std::fs::read_to_string(path).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> SnapHost {
        let mut h = SnapHost::default();
        for (i, id) in ["a", "b"].iter().enumerate() {
            let number = tab_number(id);
            h.tabs.push(TabInfo { id: number, index: i as i64, active: i == 1, ..Default::default() });
            h.core_ids.insert(number, id.to_string());
        }
        h.active = Some(tab_number("b"));
        h
    }

    #[test]
    fn tabs_are_found_by_number_and_the_active_one_is_marked() {
        let h = host();
        assert_eq!(h.tab(tab_number("a")).map(|t| t.index), Some(0));
        assert_eq!(h.active_tab(None).map(|t| t.id), Some(tab_number("b")));
        assert_eq!(h.all_tab_ids().len(), 2);
    }

    #[test]
    fn activating_by_index_queues_an_action() {
        let h = host();
        assert!(h.activate_at(0, None).is_some());
        assert_eq!(h.take_actions(), vec![HostAction::Activate("a".into())]);
        assert!(h.activate_at(9, None).is_none());
    }
}
