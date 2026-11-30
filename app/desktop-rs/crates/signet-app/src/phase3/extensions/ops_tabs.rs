//! `chrome.tabs`, `chrome.windows` and `chrome.tabGroups` on Signet's model.
//!
//! - `Core::ext_browser_op` carries out the typed operations of the three namespaces (`BrowserOp::Tab`, `Window`, `Group`).
//! - `Core::ext_diff_tabs` compares the tabs, groups and windows with what was seen last time (at every tick and right after
//!   each operation) and raises the events (`diff`, a pure function).
//! - `Track` keeps what the model does not: openers, tabs excluded from automatic sleep, zoom modes, the window state.
//!
//! Signet has one main window (private windows are in-memory profiles extensions do not run in) and groups are the day tab
//! groups of a space: a run of at least two items of the Today list.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{json, Value};
use signet_core::core::store::State;
use signet_core::ids::new_id;
use signet_core::model::locate::{active_space, active_space_idx, locate};
use signet_core::model::OpenOptions;
use signet_core::tree::{group_range, item_tab_ids, sync_groups};
use signet_core::types::{DragSource, DropTarget, Item, Zone};
use signet_extensions::api::browser::BrowserOp;
use signet_extensions::api::tab_diff::{diff, item_index_for_counts, Seen};
use signet_extensions::api::tab_events::TabEvent;
use signet_extensions::api::tab_ops::{hue_of_color, Bounds, GroupOp, TabOp, WindowOp};

use super::bridge::tab_number;
use super::shared::Shared;
use super::tabhost::{snapshot, SnapHost};
use crate::browser::Core;
use crate::windows::Cmd;

/// The number extensions see for a Signet group id (positive, 31 bits, like the tab numbers).
pub fn group_number(group_id: &str) -> i64 {
    tab_number(&format!("group:{group_id}"))
}

// ---------------------------------------------------------------------------------------------------------------
// What the model does not keep
// ---------------------------------------------------------------------------------------------------------------

/// Facts about tabs and the window that only the extension API knows, and the last state seen by the event diff.
#[derive(Default)]
pub struct Track {
    /// Tab to the tab that opened it (`openerTabId`).
    openers: HashMap<String, String>,
    /// Tabs `autoDiscardable: false` was set on.
    keep_awake: HashSet<String>,
    /// Zoom mode and scope per tab.
    zoom: HashMap<String, (String, String)>,
    /// State asked through `windows.update` (`maximized` and `minimized`: the app cannot ask the system).
    win_state: Option<&'static str>,
    seen: Option<Seen>,
    /// Another tab became active since the popup tick looked last.
    active_changed: bool,
}

impl Track {
    pub fn opener_of(&self, tab: &str, state: &State) -> Option<String> {
        self.openers.get(tab).filter(|o| state.tabs.contains_key(*o)).cloned()
    }

    pub fn no_discard(&self, tab: &str) -> bool {
        self.keep_awake.contains(tab)
    }

    pub fn zoom_mode(&self, tab: &str) -> Option<(String, String)> {
        self.zoom.get(tab).cloned()
    }

    /// True once after the active tab changed (the open popup closes).
    pub fn take_active_changed(&mut self) -> bool {
        std::mem::take(&mut self.active_changed)
    }

    pub fn window_state(&self) -> &'static str {
        self.win_state.unwrap_or("normal")
    }

    /// Forgets the tabs that are gone.
    fn prune(&mut self, keep: &HashSet<String>) {
        self.openers.retain(|t, o| keep.contains(t) && keep.contains(o));
        self.keep_awake.retain(|t| keep.contains(t));
        self.zoom.retain(|t, _| keep.contains(t));
    }
}

impl Core {
    /// Finds what changed in the tabs, groups and windows since the last look and tells the extensions.
    pub(super) fn ext_diff_tabs(&mut self, shared: &Arc<Shared>) {
        let snap = snapshot(self, HashMap::new());
        let now = Seen::new(&snap.space, &snap.tabs, &snap.groups, &snap.windows);
        let Some(rt) = self.phase3.extensions.rt.as_mut() else { return };
        if rt.track.win_state == Some("minimized") && now.windows.iter().any(|w| w.focused) {
            rt.track.win_state = None;
        }
        let before = rt.track.seen.replace(now.clone());
        let Some(before) = before else {
            for t in &snap.tabs {
                shared.host().tab_created(t.id, &t.url);
            }
            shared.notify();
            return;
        };
        let d = diff(&before, &now);
        for t in &d.created {
            shared.host().tab_created(t.id, &t.url);
        }
        for id in &d.gone {
            shared.host().tab_gone(*id);
        }
        if before.space != now.space || !d.gone.is_empty() {
            let keep: HashSet<String> = self.store.data.state.tabs.keys().cloned().collect();
            if let Some(track) = self.ext_track() {
                track.prune(&keep);
            }
        }
        let active_changed = d.events.iter().any(|e| matches!(e, TabEvent::Activated { .. }));
        if active_changed && before.space == now.space {
            if let Some(track) = self.ext_track() {
                track.active_changed = true;
            }
        }
        for ev in &d.events {
            let fx = shared.host().emit_tab_event(ev);
            self.ext_apply(fx);
        }
        if active_changed || before.space != now.space {
            shared.notify();
        }
    }

    /// `chrome.tabs`, `windows` and `tabGroups` operations. The events of what they changed go out before the answer.
    pub(super) fn ext_browser_op(&mut self, shared: &Arc<Shared>, _ext: &str, op: BrowserOp) -> Result<Value, String> {
        let result = match op {
            BrowserOp::Tab(t) => self.ext_tab_op(t),
            BrowserOp::Window(w) => self.ext_window_op(w),
            BrowserOp::Group(g) => self.ext_group_op(g),
            BrowserOp::CaptureVisibleTab { .. } | BrowserOp::DetectLanguage { .. } | BrowserOp::Data { .. } | BrowserOp::Cdp(_) => Err("Unexpected browser operation.".into()),
        };
        self.ext_diff_tabs(shared);
        result
    }

    fn ext_core_id(snap: &SnapHost, number: i64) -> Result<String, String> {
        snap.core_ids.get(&number).cloned().ok_or_else(|| format!("No tab with id: {number}."))
    }

    /// The tab as a raw Chrome object (the host hides what the caller may not see).
    fn ext_tab_value(&self, core_id: &str) -> Value {
        let snap = snapshot(self, HashMap::new());
        snap.tabs.iter().find(|t| snap.core_ids.get(&t.id).is_some_and(|c| c == core_id)).map(|t| t.to_chrome_tab(true)).unwrap_or(Value::Null)
    }

    fn ext_window_value(&self, populate: bool) -> Value {
        let snap = snapshot(self, HashMap::new());
        let tabs = populate.then(|| snap.tabs.iter().map(|t| t.to_chrome_tab(true)).collect());
        snap.windows.first().map(|w| w.to_json(tabs)).unwrap_or(Value::Null)
    }

    fn ext_group_value(&self, number: i64) -> Value {
        snapshot(self, HashMap::new()).groups.iter().find(|g| g.id == number).map(|g| g.to_json()).unwrap_or(Value::Null)
    }

    fn ext_track(&mut self) -> Option<&mut Track> {
        self.phase3.extensions.rt.as_mut().map(|r| &mut r.track)
    }

    // ------------------------------------------------------------------ tabs

    fn ext_tab_op(&mut self, op: TabOp) -> Result<Value, String> {
        let snap = snapshot(self, HashMap::new());
        let core = |n: i64| Self::ext_core_id(&snap, n);
        match op {
            TabOp::Create { url, active, pinned, index, opener, .. } => {
                let after = opener.filter(|o| *o >= 0).and_then(|o| snap.core_ids.get(&o).cloned());
                let id = self.open_tab(url.as_deref().unwrap_or("about:blank"), OpenOptions { activate: active, after_tab_id: after.clone(), opener_id: None });
                if pinned {
                    self.pin_toggle(&id);
                }
                if let Some(i) = index {
                    self.ext_place(&id, i as usize);
                }
                if let (Some(track), Some(o)) = (self.ext_track(), after) {
                    track.openers.insert(id.clone(), o);
                }
                Ok(self.ext_tab_value(&id))
            }
            TabOp::Update { tab_id, url, muted, pinned, active, auto_discardable, opener } => {
                let id = core(tab_id)?;
                if let Some(url) = url {
                    self.load_url(&id, &url, false);
                }
                if let Some(muted) = muted
                    && self.state().tabs.get(&id).is_some_and(|t| t.muted != muted)
                {
                    self.toggle_mute(&id);
                }
                if let Some(pinned) = pinned
                    && snap.tabs.iter().any(|t| t.id == tab_id && t.pinned != pinned)
                {
                    self.pin_toggle(&id);
                }
                if active {
                    self.activate_tab(&id);
                }
                let opener_core = opener.filter(|o| *o >= 0).and_then(|o| snap.core_ids.get(&o).cloned());
                if let Some(track) = self.ext_track() {
                    match auto_discardable {
                        Some(false) => {
                            track.keep_awake.insert(id.clone());
                        }
                        Some(true) => {
                            track.keep_awake.remove(&id);
                        }
                        None => {}
                    }
                    match (opener, opener_core) {
                        (Some(o), _) if o < 0 => {
                            track.openers.remove(&id);
                        }
                        (Some(_), Some(o)) => {
                            track.openers.insert(id.clone(), o);
                        }
                        _ => {}
                    }
                }
                Ok(self.ext_tab_value(&id))
            }
            TabOp::Remove { ids, then } => {
                for n in ids {
                    if let Ok(id) = core(n) {
                        self.close_tab(&id);
                    }
                }
                then.map_or(Ok(Value::Null), Err)
            }
            TabOp::Reload { tab_id, bypass_cache } => {
                self.reload_tab(Some(&core(tab_id)?), bypass_cache);
                Ok(Value::Null)
            }
            TabOp::GoBack { tab_id } => {
                self.go_back(Some(&core(tab_id)?));
                Ok(Value::Null)
            }
            TabOp::GoForward { tab_id } => {
                self.go_forward(Some(&core(tab_id)?));
                Ok(Value::Null)
            }
            TabOp::Duplicate { tab_id } => {
                let id = core(tab_id)?;
                let url = self.state().tabs.get(&id).map(|t| t.url.clone()).ok_or_else(|| format!("No tab with id: {tab_id}."))?;
                let copy = self.open_tab(&url, OpenOptions { activate: true, after_tab_id: Some(id), opener_id: None });
                Ok(self.ext_tab_value(&copy))
            }
            TabOp::Move { ids, index, single, .. } => {
                let cores = ids.iter().map(|n| core(*n)).collect::<Result<Vec<_>, _>>()?;
                let mut p = if index < 0 { usize::MAX } else { index as usize };
                for id in &cores {
                    self.ext_place(id, p);
                    p = p.saturating_add(1);
                }
                let mut values: Vec<Value> = cores.iter().map(|id| self.ext_tab_value(id)).collect();
                Ok(if single && values.len() == 1 { values.remove(0) } else { Value::Array(values) })
            }
            TabOp::Discard { tab_id } => {
                let id = core(tab_id)?;
                self.unload_tab(&id);
                Ok(self.ext_tab_value(&id))
            }
            TabOp::Group { ids, group_id, .. } => {
                let cores = ids.iter().map(|n| core(*n)).collect::<Result<Vec<_>, _>>()?;
                let target = match group_id {
                    Some(g) => Some(snap.group_core.get(&g).cloned().ok_or_else(|| format!("No group with id: {g}."))?),
                    None => None,
                };
                self.ext_group_tabs(&cores, target).map(|g| json!(group_number(&g)))
            }
            TabOp::Ungroup { ids } => {
                for n in ids {
                    let id = core(n)?;
                    self.model(|m| m.leave_group(&id));
                }
                self.changed();
                Ok(Value::Null)
            }
            TabOp::Zoom { tab_id, factor } => {
                let id = core(tab_id)?;
                if factor == 0.0 {
                    self.zoom_page(&id, 0);
                    return Ok(Value::Null);
                }
                let view = self.views.view_of(&id).ok_or("The tab is not loaded.")?;
                let level = (factor.ln() / 1.2f64.ln()).clamp(-7.6, 9.0);
                view.set_zoom_level(level);
                self.patch_one(&id, "zoom", json!((1.2f64.powf(level) * 100.0).round() as u32), false, false);
                Ok(Value::Null)
            }
            TabOp::ZoomSettings { tab_id, mode, scope } => {
                let id = core(tab_id)?;
                let disabled = mode == "disabled";
                if let Some(track) = self.ext_track() {
                    track.zoom.insert(id.clone(), (mode, scope));
                }
                if disabled {
                    self.zoom_page(&id, 0);
                }
                Ok(Value::Null)
            }
            TabOp::Highlight { tab_id, .. } => {
                self.activate_tab(&core(tab_id)?);
                Ok(self.ext_window_value(true))
            }
        }
    }

    /// Puts a tab at the flat index `wanted` of the bar's order (counted without the tab itself). It stays in its own
    /// zone (favorites, pinned, day tabs), like Chrome keeps pinned tabs in front.
    fn ext_place(&mut self, id: &str, wanted: usize) {
        let st = self.state();
        let Some(loc) = locate(st, id) else { return };
        let space = active_space(st);
        let own = |it: &Item| item_tab_ids(it).iter().any(|t| t == id);
        let counts = |items: &[Item]| -> Vec<(usize, usize)> {
            items.iter().enumerate().map(|(i, it)| (i, item_tab_ids(it).iter().filter(|t| t.as_str() != id).count())).filter(|(i, c)| !(*c == 0 && own(&items[*i]))).collect()
        };
        let fav: Vec<(usize, usize)> = st.favorites.iter().enumerate().filter(|(_, t)| t.as_str() != id).map(|(i, _)| (i, 1)).collect();
        let (pin, today) = (counts(&space.pinned), counts(&space.today));
        let total = |l: &[(usize, usize)]| l.iter().map(|x| x.1).sum::<usize>();
        let (nf, np) = (total(&fav), total(&pin));
        let (zone, lo, kept, len) = match loc.zone {
            Zone::Favorites => (Zone::Favorites, 0, fav, st.favorites.len()),
            Zone::Pinned => (Zone::Pinned, nf, pin, space.pinned.len()),
            Zone::Today => (Zone::Today, nf + np, today, space.today.len()),
        };
        let hi = match zone {
            Zone::Favorites => nf,
            Zone::Pinned => nf + np,
            Zone::Today => usize::MAX,
        };
        let local = wanted.clamp(lo, hi.max(lo)) - lo;
        let k = item_index_for_counts(&kept.iter().map(|x| x.1).collect::<Vec<_>>(), local);
        let index = kept.get(k).map(|x| x.0).unwrap_or(len);
        let target = DropTarget { zone, space_id: space.id.clone(), folder_id: None, group_id: None, index };
        if self.model(|m| m.move_item(&DragSource::Tab { tab_id: id.to_string() }, &target)) {
            self.changed();
        }
    }

    /// Gathers the tabs in one group (`target`, or a new one) of the Today list; pinned tabs are unpinned first.
    fn ext_group_tabs(&mut self, cores: &[String], target: Option<String>) -> Result<String, String> {
        let space_id = self.active_space().id.clone();
        for id in cores {
            if self.zone_of(id) != Some(Zone::Today) {
                let drop = DropTarget { zone: Zone::Today, space_id: space_id.clone(), folder_id: None, group_id: None, index: 0 };
                self.model(|m| m.move_item(&DragSource::Tab { tab_id: id.clone() }, &drop));
            }
        }
        let gid = target.unwrap_or_else(new_id);
        let st = &mut self.store.data.state;
        let si = active_space_idx(st);
        {
            let today = &mut st.spaces[si].today;
            let picked: Vec<usize> = today.iter().enumerate().filter(|(_, it)| it.group() != Some(gid.as_str()) && item_tab_ids(it).iter().any(|t| cores.contains(t))).map(|(i, _)| i).collect();
            let first = picked.first().copied();
            let mut taken: Vec<Item> = picked.iter().rev().map(|i| today.remove(*i)).collect();
            taken.reverse();
            let at = match group_range(today, &gid) {
                Some((_, end)) => end,
                None => first.unwrap_or(today.len()).min(today.len()),
            };
            for (k, mut item) in taken.into_iter().enumerate() {
                item.set_group(Some(gid.clone()));
                today.insert(at + k, item);
            }
        }
        let tabs = &st.tabs;
        sync_groups(&mut st.spaces[si], tabs);
        self.changed();
        Ok(gid)
    }

    // ------------------------------------------------------------------ windows

    fn ext_window_op(&mut self, op: WindowOp) -> Result<Value, String> {
        match op {
            WindowOp::Create { urls, tab_id, focused, incognito, state, bounds, .. } => {
                if incognito {
                    match urls.first() {
                        Some(u) => self.open_private_url(u),
                        None => self.open_private_window(),
                    }
                    // Extensions are not allowed in private windows: Chrome does not give the window back.
                    return Ok(Value::Null);
                }
                if let Some(n) = tab_id {
                    let snap = snapshot(self, HashMap::new());
                    let id = Self::ext_core_id(&snap, n)?;
                    self.activate_tab(&id);
                } else {
                    let list = if urls.is_empty() { vec!["about:blank".to_string()] } else { urls };
                    for (i, u) in list.iter().enumerate() {
                        self.open_tab(u, OpenOptions { activate: i == 0 && focused, after_tab_id: None, opener_id: None });
                    }
                }
                self.ext_window_change(state.as_deref(), focused.then_some(true), &bounds);
                Ok(self.ext_window_value(true))
            }
            WindowOp::Update { state, focused, bounds, .. } => {
                self.ext_window_change(state.as_deref(), focused, &bounds);
                Ok(self.ext_window_value(false))
            }
            WindowOp::Remove { .. } => {
                self.send(Cmd::CloseMain);
                Ok(Value::Null)
            }
        }
    }

    /// State, focus and size of the main window. The position cannot be set.
    fn ext_window_change(&mut self, state: Option<&str>, focused: Option<bool>, bounds: &Bounds) {
        let fullscreen = self.win.as_ref().is_some_and(|w| w.fullscreen);
        let current = self.phase3.extensions.rt.as_ref().map_or("normal", |r| r.track.window_state());
        let mut next = None;
        match state {
            Some("fullscreen") if !fullscreen => self.send(Cmd::ToggleFullscreen),
            Some("minimized") => {
                self.send(Cmd::Minimize);
                next = Some("minimized");
            }
            Some("maximized") => {
                if fullscreen {
                    self.send(Cmd::ToggleFullscreen);
                }
                if current != "maximized" {
                    self.send(Cmd::ZoomWindow);
                }
                next = Some("maximized");
            }
            Some("normal") => {
                if fullscreen {
                    self.send(Cmd::ToggleFullscreen);
                }
                if current == "maximized" {
                    self.send(Cmd::ZoomWindow);
                }
                if current == "minimized" {
                    self.send(Cmd::ShowMain);
                }
                next = Some("normal");
            }
            _ => {}
        }
        if let Some(n) = next
            && let Some(track) = self.ext_track()
        {
            track.win_state = (n != "normal" && n != "fullscreen").then_some(n);
        }
        if let (Some(w), true) = (self.win.as_ref(), bounds.width.is_some() || bounds.height.is_some()) {
            let size = (bounds.width.map_or(w.size.0, |v| v as f64), bounds.height.map_or(w.size.1, |v| v as f64));
            self.send(Cmd::ResizeMain(size.0, size.1));
        }
        if focused == Some(true) && state != Some("minimized") {
            self.send(Cmd::ShowMain);
        }
    }

    // ------------------------------------------------------------------ groups

    fn ext_group_op(&mut self, op: GroupOp) -> Result<Value, String> {
        let snap = snapshot(self, HashMap::new());
        let gid_of = |n: i64| snap.group_core.get(&n).cloned().ok_or_else(|| format!("No group with id: {n}."));
        match op {
            GroupOp::Update { group_id, title, color, collapsed } => {
                let gid = gid_of(group_id)?;
                if let Some(t) = title {
                    let st = &mut self.store.data.state;
                    if let Some(i) = signet_core::model::locate::space_of_group(st, &gid)
                        && let Some(h) = st.spaces[i].groups.as_mut().and_then(|g| g.get_mut(&gid))
                    {
                        h.name = t.chars().take(80).collect();
                    }
                }
                if let Some(c) = color {
                    self.model(|m| m.set_group_hue(&gid, hue_of_color(&c)));
                }
                if let Some(c) = collapsed {
                    self.model(|m| m.toggle_group(&gid, Some(!c)));
                }
                self.changed();
                Ok(self.ext_group_value(group_id))
            }
            GroupOp::Move { group_id, index, .. } => {
                let gid = gid_of(group_id)?;
                let st = self.state();
                let space = active_space(st);
                let range = group_range(&space.today, &gid).ok_or_else(|| format!("No group with id: {group_id}."))?;
                let lead = st.favorites.len() + space.pinned.iter().map(|i| item_tab_ids(i).len()).sum::<usize>();
                // The list without the group, then back to positions of the list with it (the model moves it from there).
                let kept: Vec<(usize, usize)> = space.today.iter().enumerate().filter(|(i, _)| *i < range.0 || *i >= range.1).map(|(i, it)| (i, item_tab_ids(it).len())).collect();
                let local = if index < 0 { usize::MAX } else { (index as usize).saturating_sub(lead) };
                let k = item_index_for_counts(&kept.iter().map(|x| x.1).collect::<Vec<_>>(), local);
                let at = kept.get(k).map(|x| x.0).unwrap_or(space.today.len());
                let target = DropTarget { zone: Zone::Today, space_id: space.id.clone(), folder_id: None, group_id: None, index: at };
                self.model(|m| m.move_item(&DragSource::Group { id: gid }, &target));
                self.changed();
                Ok(self.ext_group_value(group_id))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_numbers_are_stable_positive_and_not_the_tab_numbers() {
        assert_eq!(group_number("abc"), group_number("abc"));
        assert!(group_number("abc") > 0);
        assert_ne!(group_number("abc"), tab_number("abc"));
    }
}
