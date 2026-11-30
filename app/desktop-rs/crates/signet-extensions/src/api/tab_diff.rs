//! What changed between two looks at the browser: the events of `tabs`, `windows` and `tabGroups`.
//!
//! The app takes a [`Seen`] (tabs in the bar's order, groups, windows) at each tick and right after every operation, and
//! [`diff`] says which events to raise, which tabs appeared and which went. Pure, so it is tested here.

use super::tab_events::TabEvent;
use crate::tabs::{GroupInfo, TabInfo, WindowInfo};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

/// Where to insert so that `target` tabs come before the new position: `counts` are the tabs of each item of a list (one
/// for a tab, more for a split view or a folder). In the middle of an item the position is right after it.
pub fn item_index_for_counts(counts: &[usize], target: usize) -> usize {
    let mut seen = 0;
    for (k, c) in counts.iter().enumerate() {
        if target <= seen {
            return k;
        }
        if target < seen + c {
            return k + 1;
        }
        seen += c;
    }
    counts.len()
}

/// The ids that changed place between two orders: everything outside the longest run that kept its relative order. Each is
/// given with its index before and after.
pub fn moved_tabs(before: &[i64], after: &[i64]) -> Vec<(i64, usize, usize)> {
    let common: Vec<i64> = after.iter().copied().filter(|id| before.contains(id)).collect();
    let pos_before: HashMap<i64, usize> = before.iter().copied().enumerate().map(|(i, id)| (id, i)).collect();
    let seq: Vec<usize> = common.iter().filter_map(|id| pos_before.get(id).copied()).collect();
    // Longest increasing subsequence (the tabs that did not move).
    let n = seq.len();
    let (mut len, mut prev) = (vec![1usize; n], vec![usize::MAX; n]);
    for i in 0..n {
        for j in 0..i {
            if seq[j] < seq[i] && len[j] + 1 > len[i] {
                len[i] = len[j] + 1;
                prev[i] = j;
            }
        }
    }
    let mut stay = HashSet::new();
    if let Some((mut i, _)) = len.iter().enumerate().max_by_key(|(_, l)| **l) {
        loop {
            stay.insert(i);
            if prev[i] == usize::MAX {
                break;
            }
            i = prev[i];
        }
    }
    let pos_after: HashMap<i64, usize> = after.iter().copied().enumerate().map(|(i, id)| (id, i)).collect();
    let mut moved: Vec<(i64, usize, usize)> = common.iter().enumerate().filter(|(i, _)| !stay.contains(i)).map(|(_, id)| (*id, pos_before[id], pos_after[id])).collect();
    moved.sort_by_key(|m| m.2);
    moved
}

/// Tabs, groups and windows as of the last look.
#[derive(Clone, Default)]
pub struct Seen {
    pub space: String,
    pub tabs: Vec<TabInfo>,
    pub groups: Vec<GroupInfo>,
    pub windows: Vec<WindowInfo>,
}

impl Seen {
    pub fn new(space: &str, tabs: &[TabInfo], groups: &[GroupInfo], windows: &[WindowInfo]) -> Seen {
        Seen { space: space.to_string(), tabs: tabs.to_vec(), groups: groups.to_vec(), windows: windows.to_vec() }
    }
}

/// What changed between two looks.
#[derive(Default)]
pub struct Diff {
    pub events: Vec<TabEvent>,
    pub created: Vec<TabInfo>,
    pub gone: Vec<i64>,
}

fn change_of(a: &TabInfo, b: &TabInfo) -> Map<String, Value> {
    let mut c = Map::new();
    if a.status() != b.status() {
        c.insert("status".into(), json!(b.status()));
    }
    if a.audible != b.audible {
        c.insert("audible".into(), json!(b.audible));
    }
    if a.muted != b.muted {
        c.insert("mutedInfo".into(), if b.muted { json!({ "muted": true, "reason": "user" }) } else { json!({ "muted": false }) });
    }
    if a.pinned != b.pinned {
        c.insert("pinned".into(), json!(b.pinned));
    }
    if a.discarded != b.discarded {
        c.insert("discarded".into(), json!(b.discarded));
    }
    if a.auto_discardable != b.auto_discardable {
        c.insert("autoDiscardable".into(), json!(b.auto_discardable));
    }
    if a.group_id != b.group_id {
        c.insert("groupId".into(), json!(b.group_id));
    }
    if a.url != b.url {
        c.insert("url".into(), json!(b.url));
    }
    if a.title != b.title {
        c.insert("title".into(), json!(b.title));
    }
    if a.fav_icon_url != b.fav_icon_url {
        c.insert("favIconUrl".into(), json!(b.fav_icon_url));
    }
    c
}

fn group_members(tabs: &[TabInfo], group: i64) -> Vec<i64> {
    tabs.iter().filter(|t| t.group_id == group).map(|t| t.id).collect()
}

/// Compares two looks. A change of space swaps the whole tab list: it is taken in silently (the new active tab is announced).
pub fn diff(before: &Seen, now: &Seen) -> Diff {
    let mut d = Diff::default();
    let active_of = |s: &Seen| s.tabs.iter().find(|t| t.active).map(|t| (t.id, t.window_id));
    let by_id = |s: &Seen, id: i64| s.tabs.iter().find(|t| t.id == id).cloned();
    let same_space = before.space == now.space;
    for t in &before.tabs {
        if by_id(now, t.id).is_none() {
            d.gone.push(t.id);
            if same_space {
                d.events.push(TabEvent::Removed { tab_id: t.id, window_id: t.window_id, window_closing: false });
            }
        }
    }
    for t in &now.tabs {
        if by_id(before, t.id).is_none() {
            d.created.push(t.clone());
            if same_space {
                d.events.push(TabEvent::Created(t.clone()));
            }
        }
    }
    if same_space {
        for t in &now.tabs {
            let Some(old) = by_id(before, t.id) else { continue };
            let change = change_of(&old, t);
            if !change.is_empty() {
                d.events.push(TabEvent::Updated { tab: t.clone(), change });
            }
            if let (Some(a), Some(b)) = (old.zoom, t.zoom) {
                if (a - b).abs() > 1e-6 {
                    d.events.push(TabEvent::ZoomChange { tab_id: t.id, old: a, new: b, settings: t.zoom_settings.clone() });
                }
            }
        }
        let ids = |s: &Seen| s.tabs.iter().map(|t| t.id).collect::<Vec<_>>();
        for (id, from, to) in moved_tabs(&ids(before), &ids(now)) {
            if let Some(t) = by_id(now, id) {
                d.events.push(TabEvent::Moved { tab_id: id, window_id: t.window_id, from: from as i64, to: to as i64 });
            }
        }
    }
    if let Some((tab_id, window_id)) = active_of(now).filter(|a| Some(*a) != active_of(before)) {
        d.events.push(TabEvent::Activated { tab_id, window_id });
        d.events.push(TabEvent::Highlighted { window_id, tab_ids: vec![tab_id] });
    }
    if same_space {
        let tabs_changed = !d.created.is_empty() || !d.gone.is_empty();
        for g in &now.groups {
            match before.groups.iter().find(|o| o.id == g.id) {
                None => d.events.push(TabEvent::GroupCreated(g.clone())),
                Some(old) if old != g => d.events.push(TabEvent::GroupUpdated(g.clone())),
                Some(_) => {}
            }
            let (a, b) = (group_members(&before.tabs, g.id), group_members(&now.tabs, g.id));
            let start = |tabs: &[TabInfo], m: &[i64]| m.first().and_then(|id| tabs.iter().position(|t| t.id == *id));
            if !tabs_changed && !a.is_empty() && a == b && start(&before.tabs, &a) != start(&now.tabs, &b) {
                d.events.push(TabEvent::GroupMoved(g.clone()));
            }
        }
        for g in &before.groups {
            if !now.groups.iter().any(|n| n.id == g.id) {
                d.events.push(TabEvent::GroupRemoved(g.clone()));
            }
        }
    }
    for w in &now.windows {
        match before.windows.iter().find(|o| o.id == w.id) {
            None => d.events.push(TabEvent::WindowCreated(w.clone())),
            Some(old) if (old.left, old.top, old.width, old.height, &old.state) != (w.left, w.top, w.width, w.height, &w.state) => d.events.push(TabEvent::WindowBounds(w.clone())),
            Some(_) => {}
        }
    }
    for w in &before.windows {
        if !now.windows.iter().any(|n| n.id == w.id) {
            d.events.push(TabEvent::WindowRemoved(w.id));
        }
    }
    let focus = |s: &Seen| s.windows.iter().find(|w| w.focused).map(|w| w.id).unwrap_or(-1);
    if focus(before) != focus(now) {
        d.events.push(TabEvent::WindowFocus(focus(now)));
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tab_events::TabEvent;
    use crate::tabs::{GroupInfo, TabInfo, WindowInfo};

    fn tab(id: i64, index: i64) -> TabInfo {
        TabInfo { id, index, window_id: 1, group_id: -1, auto_discardable: true, ..Default::default() }
    }

    fn seen(tabs: Vec<TabInfo>) -> Seen {
        Seen { space: "s".into(), tabs, groups: vec![], windows: vec![WindowInfo::main(1)] }
    }

    fn names(d: &Diff) -> Vec<String> {
        d.events
            .iter()
            .map(|e| match e {
                TabEvent::Created(t) => format!("created {}", t.id),
                TabEvent::Removed { tab_id, .. } => format!("removed {tab_id}"),
                TabEvent::Updated { tab, change } => format!("updated {} {}", tab.id, change.keys().cloned().collect::<Vec<_>>().join(",")),
                TabEvent::Moved { tab_id, from, to, .. } => format!("moved {tab_id} {from}->{to}"),
                TabEvent::Activated { tab_id, .. } => format!("activated {tab_id}"),
                TabEvent::Highlighted { tab_ids, .. } => format!("highlighted {tab_ids:?}"),
                TabEvent::ZoomChange { tab_id, .. } => format!("zoom {tab_id}"),
                TabEvent::GroupCreated(g) => format!("group created {}", g.id),
                TabEvent::GroupUpdated(g) => format!("group updated {}", g.id),
                TabEvent::GroupMoved(g) => format!("group moved {}", g.id),
                TabEvent::GroupRemoved(g) => format!("group removed {}", g.id),
                TabEvent::WindowCreated(w) => format!("window created {}", w.id),
                TabEvent::WindowRemoved(id) => format!("window removed {id}"),
                TabEvent::WindowFocus(id) => format!("focus {id}"),
                TabEvent::WindowBounds(w) => format!("bounds {}", w.id),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn item_positions_fall_before_the_item_that_starts_there_and_after_one_that_holds_the_spot() {
        // tab, split of two, tab
        let counts = [1, 2, 1];
        assert_eq!(item_index_for_counts(&counts, 0), 0);
        assert_eq!(item_index_for_counts(&counts, 1), 1);
        assert_eq!(item_index_for_counts(&counts, 2), 2, "in the middle of the split: right after it");
        assert_eq!(item_index_for_counts(&counts, 3), 2);
        assert_eq!(item_index_for_counts(&counts, 4), 3);
        assert_eq!(item_index_for_counts(&counts, usize::MAX), 3);
        assert_eq!(item_index_for_counts(&[], 5), 0);
    }

    #[test]
    fn only_the_tabs_that_changed_place_are_reported_as_moved() {
        assert!(moved_tabs(&[1, 2, 3], &[1, 2, 3]).is_empty());
        assert_eq!(moved_tabs(&[1, 2, 3, 4], &[1, 3, 4, 2]), [(2, 1, 3)]);
        assert_eq!(moved_tabs(&[1, 2, 3, 4], &[4, 1, 2, 3]), [(4, 3, 0)]);
        // a new tab and a closed one are not moves
        assert!(moved_tabs(&[1, 2, 3], &[1, 9, 3]).is_empty());
        // a swap moves one of the two
        assert_eq!(moved_tabs(&[1, 2], &[2, 1]).len(), 1);
    }

    #[test]
    fn creation_removal_and_changes_become_events_in_order() {
        let mut b = tab(2, 1);
        let before = seen(vec![tab(1, 0), b.clone()]);
        b.title = "New".into();
        b.audible = true;
        let now = seen(vec![b, tab(3, 1)]);
        let d = diff(&before, &now);
        assert_eq!(names(&d), ["removed 1", "created 3", "updated 2 audible,title"]);
        assert_eq!((d.gone.clone(), d.created.iter().map(|t| t.id).collect::<Vec<_>>()), (vec![1], vec![3]));
    }

    #[test]
    fn a_moved_tab_gets_one_event_with_its_indexes() {
        let before = seen(vec![tab(1, 0), tab(2, 1), tab(3, 2)]);
        let now = seen(vec![tab(2, 0), tab(3, 1), tab(1, 2)]);
        assert_eq!(names(&diff(&before, &now)), ["moved 1 0->2"]);
    }

    #[test]
    fn activation_raises_activated_and_highlighted_once() {
        let mut a = tab(1, 0);
        a.active = true;
        let before = seen(vec![a.clone(), tab(2, 1)]);
        let mut now = before.clone();
        now.tabs[0].active = false;
        now.tabs[1].active = true;
        assert_eq!(names(&diff(&before, &now)), ["activated 2", "highlighted [2]"]);
        assert!(diff(&now, &now).events.is_empty());
    }

    #[test]
    fn a_change_of_space_is_taken_in_silently_but_the_new_active_tab_is_announced() {
        let before = seen(vec![tab(1, 0)]);
        let mut a = tab(5, 0);
        a.active = true;
        let mut now = seen(vec![a]);
        now.space = "other".into();
        let d = diff(&before, &now);
        assert_eq!(names(&d), ["activated 5", "highlighted [5]"]);
        assert_eq!((d.gone, d.created.len()), (vec![1], 1), "navigation tracking still hears about it");
    }

    #[test]
    fn zoom_changes_and_group_membership_changes_are_events() {
        let mut a = tab(1, 0);
        a.zoom = Some(1.0);
        let before = seen(vec![a.clone()]);
        a.zoom = Some(1.2);
        a.group_id = 7;
        let mut now = seen(vec![a]);
        now.groups = vec![GroupInfo { id: 7, window_id: 1, title: "G".into(), color: "blue".into(), collapsed: false }];
        assert_eq!(names(&diff(&before, &now)), ["updated 1 groupId", "zoom 1", "group created 7"]);
    }

    #[test]
    fn group_updates_removals_and_moves() {
        let g = |title: &str| GroupInfo { id: 7, window_id: 1, title: title.into(), color: "blue".into(), collapsed: false };
        let t = |id: i64, index: i64, group: i64| TabInfo { group_id: group, ..tab(id, index) };
        let before = Seen { groups: vec![g("A")], ..seen(vec![t(1, 0, 7), t(2, 1, 7), t(3, 2, -1)]) };
        let renamed = Seen { groups: vec![g("B")], ..before.clone() };
        assert_eq!(names(&diff(&before, &renamed)), ["group updated 7"]);
        let gone = Seen { groups: vec![], ..seen(vec![t(1, 0, -1), t(2, 1, -1), t(3, 2, -1)]) };
        assert!(names(&diff(&before, &gone)).contains(&"group removed 7".to_string()));
        // the group's tabs jump behind tab 3
        let moved = Seen { groups: vec![g("A")], ..seen(vec![t(3, 0, -1), t(1, 1, 7), t(2, 2, 7)]) };
        let n = names(&diff(&before, &moved));
        assert!(n.contains(&"group moved 7".to_string()), "{n:?}");
    }

    #[test]
    fn window_events_cover_open_close_focus_and_bounds() {
        let before = Seen { windows: vec![], ..seen(vec![]) };
        let now = seen(vec![]);
        assert_eq!(names(&diff(&before, &now)), ["window created 1", "focus 1"]);
        assert_eq!(names(&diff(&now, &before)), ["window removed 1", "focus -1"]);
        let mut resized = now.clone();
        resized.windows[0].width = Some(900);
        assert_eq!(names(&diff(&now, &resized)), ["bounds 1"]);
        let mut blurred = now.clone();
        blurred.windows[0].focused = false;
        assert_eq!(names(&diff(&now, &blurred)), ["focus -1"]);
    }
}
