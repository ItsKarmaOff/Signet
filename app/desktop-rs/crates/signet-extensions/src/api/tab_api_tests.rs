//! The `tabs`, `windows` and `tabGroups` namespaces through the gate, over a fake browser.

use super::browser::BrowserOp;
use super::tab_events::TabEvent;
use super::tab_ops::{GroupOp, TabOp, WindowOp};
use crate::common::{ApiContext, ContextKind, CrxResult};
use crate::host::{Call, Effect, ExtensionHost, HostConfig};
use crate::tabs::{GroupInfo, TabHost, TabInfo, WindowInfo, ZoomSettings};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

struct Fake;

fn tab(id: i64, index: i64, url: &str) -> TabInfo {
    TabInfo { id, window_id: 1, index, url: url.into(), title: format!("T{id}"), group_id: -1, auto_discardable: true, can_go_back: id == 2, last_accessed: Some(id as f64), zoom: Some(1.0), ..Default::default() }
}

impl Fake {
    fn all() -> Vec<TabInfo> {
        let mut t = vec![tab(1, 0, "https://a.test/"), tab(2, 1, "https://b.test/"), tab(3, 2, "https://c.test/"), tab(4, 3, "https://c.test/x"), tab(5, 4, "https://d.test/")];
        t[1].active = true;
        t[2].group_id = 100;
        t[3].group_id = 100;
        t[4].discarded = true;
        t[0].zoom_settings = ZoomSettings { mode: "disabled".into(), scope: "per-tab".into(), default_zoom_factor: 1.0 };
        t
    }
}

impl TabHost for Fake {
    fn tab(&self, id: i64) -> Option<TabInfo> {
        Fake::all().into_iter().find(|t| t.id == id)
    }
    fn active_tab(&self, _: Option<i64>) -> Option<TabInfo> {
        self.tab(2)
    }
    fn all_tab_ids(&self) -> Vec<i64> {
        vec![1, 2, 3, 4, 5]
    }
    fn insert_css(&self, _: i64, _: &str, _: &str) -> Result<String, String> {
        Ok("k".into())
    }
    fn remove_css(&self, _: i64, _: &str) {}
    fn activate_at(&self, _: i64, _: Option<i64>) -> Option<Value> {
        None
    }
    fn read_extension_file(&self, _: &str, _: &str) -> Result<String, String> {
        Err("none".into())
    }
    fn windows(&self) -> Vec<WindowInfo> {
        vec![WindowInfo::main(1), WindowInfo { id: 2, focused: false, kind: "popup".into(), ..WindowInfo::main(2) }]
    }
    fn groups(&self) -> Vec<GroupInfo> {
        vec![GroupInfo { id: 100, window_id: 1, title: "Work".into(), color: "blue".into(), collapsed: false }]
    }
}

fn setup(extra: Value) -> (tempfile::TempDir, ExtensionHost, String) {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = ExtensionHost::new(HostConfig::new(d.path()));
    let dir = d.path().join("dev");
    fs::create_dir_all(&dir).expect("dir");
    let mut m = json!({ "manifest_version": 3, "name": "Dev", "version": "1.0" });
    for (k, v) in extra.as_object().expect("object") {
        m[k] = v.clone();
    }
    fs::write(dir.join("manifest.json"), m.to_string()).expect("manifest");
    h.add_unpacked(&dir).expect("load");
    let id = crate::id::id_from_path(Path::new(&dir));
    (d, h, id)
}

fn call(h: &mut ExtensionHost, id: &str, n: u64, method: &str, args: Value) -> Vec<Effect> {
    h.call(Call { id: n, extension_id: id.into(), context: ApiContext::new(ContextKind::Worker, "w", ""), method: json!(method), args }, &Fake)
}

fn reply(fx: &[Effect], n: u64) -> Option<CrxResult> {
    fx.iter().find_map(|e| if let Effect::Reply { call_id, result } = e { (*call_id == n).then(|| result.clone()) } else { None })
}

fn value(fx: &[Effect], n: u64) -> Value {
    match reply(fx, n) {
        Some(CrxResult::Ok(v)) => v.unwrap_or(Value::Null),
        other => panic!("expected a value, got {other:?}"),
    }
}

fn error(fx: &[Effect], n: u64) -> String {
    match reply(fx, n) {
        Some(CrxResult::Err(e)) => e,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn op(fx: &[Effect]) -> BrowserOp {
    fx.iter().find_map(|e| if let Effect::Browser { op, .. } = e { Some(op.clone()) } else { None }).unwrap_or_else(|| panic!("no browser operation in {fx:?}"))
}

fn tab_op(fx: &[Effect]) -> TabOp {
    match op(fx) {
        BrowserOp::Tab(t) => t,
        other => panic!("not a tab operation: {other:?}"),
    }
}

fn full() -> Value {
    json!({ "permissions": ["tabs", "tabGroups"], "host_permissions": ["<all_urls>"] })
}

#[test]
fn create_resolves_the_url_checks_window_and_opener_and_leaves_as_an_operation() {
    let (_d, mut h, id) = setup(full());
    let fx = call(&mut h, &id, 1, "tabs.create", json!([{ "url": "page.html", "index": 2, "openerTabId": 2, "active": false, "pinned": true }]));
    match tab_op(&fx) {
        TabOp::Create { url, active, pinned, index, window_id, opener } => {
            assert_eq!(url.as_deref(), Some(format!("chrome-extension://{id}/page.html").as_str()));
            assert_eq!((active, pinned, index, window_id, opener), (false, true, Some(2), 1, Some(2)));
        }
        other => panic!("{other:?}"),
    }
    assert!(reply(&fx, 1).is_none());
    assert_eq!(error(&call(&mut h, &id, 2, "tabs.create", json!([{ "windowId": 9 }])), 2), "No window with id: 9.");
    assert_eq!(error(&call(&mut h, &id, 3, "tabs.create", json!([{ "openerTabId": 99 }])), 3), "No tab with id: 99.");
    assert!(error(&call(&mut h, &id, 4, "tabs.create", json!([{ "url": "javascript:1" }])), 4).contains("can't do that"));
    // a deprecated `selected: false` means not active
    let fx = call(&mut h, &id, 5, "tabs.create", json!([{ "selected": false }]));
    assert!(matches!(tab_op(&fx), TabOp::Create { active: false, url: None, .. }));
}

#[test]
fn the_answer_of_a_tab_operation_hides_the_page_from_an_extension_that_may_not_see_it() {
    let (_d, mut h, id) = setup(json!({}));
    let fx = call(&mut h, &id, 1, "tabs.duplicate", json!([1]));
    assert!(matches!(tab_op(&fx), TabOp::Duplicate { tab_id: 1 }));
    let fx = h.browser_done(1, Ok(json!({ "id": 9, "index": 1, "windowId": 1, "url": "https://a.test/", "title": "A" })));
    assert_eq!(value(&fx, 1), json!({ "id": 9, "index": 1, "windowId": 1 }));
    let (_d2, mut h2, id2) = setup(json!({ "permissions": ["tabs"] }));
    call(&mut h2, &id2, 1, "tabs.duplicate", json!([1]));
    let fx = h2.browser_done(1, Ok(json!({ "id": 9, "index": 1, "windowId": 1, "url": "https://a.test/" })));
    assert_eq!(value(&fx, 1)["url"], "https://a.test/");
}

#[test]
fn update_validates_the_tab_the_url_and_the_opener() {
    let (_d, mut h, id) = setup(full());
    let fx = call(&mut h, &id, 1, "tabs.update", json!([3, { "url": "https://x.test/", "muted": true, "highlighted": true, "autoDiscardable": false, "openerTabId": 1 }]));
    match tab_op(&fx) {
        TabOp::Update { tab_id, url, muted, active, auto_discardable, opener, .. } => {
            assert_eq!((tab_id, url.as_deref(), muted, active, auto_discardable, opener), (3, Some("https://x.test/"), Some(true), true, Some(false), Some(1)));
        }
        other => panic!("{other:?}"),
    }
    // without an id: the active tab
    assert!(matches!(tab_op(&call(&mut h, &id, 2, "tabs.update", json!([null, { "pinned": true }]))), TabOp::Update { tab_id: 2, .. }));
    assert_eq!(error(&call(&mut h, &id, 3, "tabs.update", json!([77, {}])), 3), "No tab with id: 77.");
    // an opener of -1 clears it
    assert!(matches!(tab_op(&call(&mut h, &id, 4, "tabs.update", json!([3, { "openerTabId": -1 }]))), TabOp::Update { opener: Some(-1), .. }));
}

#[test]
fn remove_closes_the_tabs_before_an_unknown_one_and_then_fails() {
    let (_d, mut h, id) = setup(full());
    match tab_op(&call(&mut h, &id, 1, "tabs.remove", json!([[3, 99, 4]]))) {
        TabOp::Remove { ids, then } => assert_eq!((ids, then), (vec![3], Some("No tab with id: 99.".to_string()))),
        other => panic!("{other:?}"),
    }
    assert_eq!(error(&call(&mut h, &id, 2, "tabs.remove", json!([99])), 2), "No tab with id: 99.");
    assert!(matches!(tab_op(&call(&mut h, &id, 3, "tabs.remove", json!([3]))), TabOp::Remove { ids, then: None } if ids == [3]));
}

#[test]
fn history_navigation_needs_a_page_to_go_to() {
    let (_d, mut h, id) = setup(full());
    assert_eq!(error(&call(&mut h, &id, 1, "tabs.goForward", json!([2])), 1), "Cannot find a next page in history.");
    assert_eq!(error(&call(&mut h, &id, 2, "tabs.goBack", json!([3])), 2), "Cannot find a previous page in history.");
    assert!(matches!(tab_op(&call(&mut h, &id, 3, "tabs.goBack", json!([2]))), TabOp::GoBack { tab_id: 2 }));
    assert!(matches!(tab_op(&call(&mut h, &id, 4, "tabs.reload", json!([null, { "bypassCache": true }]))), TabOp::Reload { tab_id: 2, bypass_cache: true }));
}

#[test]
fn move_resolves_the_window_and_answers_one_tab_for_a_number() {
    let (_d, mut h, id) = setup(full());
    assert!(matches!(tab_op(&call(&mut h, &id, 1, "tabs.move", json!([3, { "index": 0 }]))), TabOp::Move { ids, window_id: 1, index: 0, single: true } if ids == [3]));
    assert!(matches!(tab_op(&call(&mut h, &id, 2, "tabs.move", json!([[3, 4], { "index": -1 }]))), TabOp::Move { single: false, index: -1, .. }));
    assert_eq!(error(&call(&mut h, &id, 3, "tabs.move", json!([[3, 99], { "index": 0 }])), 3), "No tab with id: 99.");
    assert_eq!(error(&call(&mut h, &id, 4, "tabs.move", json!([3, { "index": 0, "windowId": 9 }])), 4), "No window with id: 9.");
}

#[test]
fn group_and_ungroup_follow_the_signet_group_model() {
    let (_d, mut h, id) = setup(full());
    assert!(matches!(tab_op(&call(&mut h, &id, 1, "tabs.group", json!([{ "tabIds": [1, 2] }]))), TabOp::Group { group_id: None, window_id: 1, .. }));
    assert!(matches!(tab_op(&call(&mut h, &id, 2, "tabs.group", json!([{ "tabIds": 1, "groupId": 100 }]))), TabOp::Group { group_id: Some(100), .. }));
    assert!(error(&call(&mut h, &id, 3, "tabs.group", json!([{ "tabIds": 1 }])), 3).contains("at least two tabs"));
    assert_eq!(error(&call(&mut h, &id, 4, "tabs.group", json!([{ "tabIds": [1], "groupId": 7 }])), 4), "No group with id: 7.");
    assert_eq!(error(&call(&mut h, &id, 5, "tabs.group", json!([{ "tabIds": [1, 98] }])), 5), "No tab with id: 98.");
    assert!(matches!(tab_op(&call(&mut h, &id, 6, "tabs.ungroup", json!([[3, 4]]))), TabOp::Ungroup { ids } if ids == [3, 4]));
    assert_eq!(error(&call(&mut h, &id, 7, "tabs.ungroup", json!([98])), 7), "No tab with id: 98.");
}

#[test]
fn discard_refuses_the_active_tab_and_picks_the_longest_unused_one() {
    let (_d, mut h, id) = setup(full());
    assert_eq!(error(&call(&mut h, &id, 1, "tabs.discard", json!([2])), 1), "Cannot discard tab with id: 2.");
    assert!(matches!(tab_op(&call(&mut h, &id, 2, "tabs.discard", json!([3]))), TabOp::Discard { tab_id: 3 }));
    // already sleeping: answered with the tab, nothing to do
    assert_eq!(value(&call(&mut h, &id, 3, "tabs.discard", json!([5])), 3)["discarded"], true);
    // no id: tab 1 has the oldest `lastAccessed`
    assert!(matches!(tab_op(&call(&mut h, &id, 4, "tabs.discard", json!([null]))), TabOp::Discard { tab_id: 1 }));
}

#[test]
fn zoom_is_read_validated_and_set() {
    let (_d, mut h, id) = setup(full());
    assert_eq!(value(&call(&mut h, &id, 1, "tabs.getZoom", json!([null])), 1), json!(1.0));
    assert_eq!(value(&call(&mut h, &id, 2, "tabs.getZoomSettings", json!([null])), 2), json!({ "mode": "automatic", "scope": "per-origin", "defaultZoomFactor": 1.0 }));
    assert!(matches!(tab_op(&call(&mut h, &id, 3, "tabs.setZoom", json!([null, 1.5]))), TabOp::Zoom { tab_id: 2, factor } if factor == 1.5));
    assert!(matches!(tab_op(&call(&mut h, &id, 4, "tabs.setZoom", json!([2, 0]))), TabOp::Zoom { factor, .. } if factor == 0.0));
    assert!(error(&call(&mut h, &id, 5, "tabs.setZoom", json!([2, 9.0])), 5).contains("allowed range"));
    assert_eq!(error(&call(&mut h, &id, 6, "tabs.setZoom", json!([1, 1.5])), 6), "Cannot zoom a tab with disabled zoom.");
    assert_eq!(error(&call(&mut h, &id, 7, "tabs.setZoomSettings", json!([null, { "mode": "manual", "scope": "per-origin" }])), 7), "Can only set scope to \"per-origin\" in \"automatic\" mode.");
    // manual mode defaults to per-tab scope
    assert!(matches!(tab_op(&call(&mut h, &id, 8, "tabs.setZoomSettings", json!([null, { "mode": "manual" }]))), TabOp::ZoomSettings { mode, scope, .. } if mode == "manual" && scope == "per-tab"));
}

#[test]
fn highlight_validates_every_index_and_activates_the_first() {
    let (_d, mut h, id) = setup(full());
    assert!(matches!(tab_op(&call(&mut h, &id, 1, "tabs.highlight", json!([{ "tabs": [2, 0] }]))), TabOp::Highlight { tab_id: 3, window_id: 1 }));
    assert_eq!(error(&call(&mut h, &id, 2, "tabs.highlight", json!([{ "tabs": [0, 40] }])), 2), "No tab at index: 40.");
    assert_eq!(error(&call(&mut h, &id, 3, "tabs.highlight", json!([{ "tabs": [] }])), 3), "No highlighted tab");
}

#[test]
fn query_filters_and_hides_what_the_extension_may_not_read() {
    let (_d, mut h, id) = setup(full());
    let ids = |fx: &[Effect], n: u64| value(fx, n).as_array().expect("list").iter().map(|t| t["id"].as_i64().unwrap_or(-1)).collect::<Vec<_>>();
    assert_eq!(ids(&call(&mut h, &id, 1, "tabs.query", json!([{ "groupId": 100 }])), 1), [3, 4]);
    assert_eq!(ids(&call(&mut h, &id, 2, "tabs.query", json!([{ "url": "*://c.test/*" }])), 2), [3, 4]);
    assert_eq!(ids(&call(&mut h, &id, 3, "tabs.query", json!([{ "status": "unloaded" }])), 3), [5]);
    assert_eq!(ids(&call(&mut h, &id, 4, "tabs.query", json!([{ "active": true, "currentWindow": true }])), 4), [2]);
    assert!(error(&call(&mut h, &id, 5, "tabs.query", json!([{ "url": "bogus" }])), 5).contains("Invalid url pattern"));
    // no `tabs` permission and no host access: matching on the address finds nothing, plain queries hide the page
    let (_d2, mut h2, id2) = setup(json!({}));
    assert!(ids(&call(&mut h2, &id2, 1, "tabs.query", json!([{ "url": "*://c.test/*" }])), 1).is_empty());
    let all = value(&call(&mut h2, &id2, 2, "tabs.query", json!([{}])), 2);
    assert_eq!(all.as_array().map(Vec::len), Some(5));
    assert!(all[0].get("url").is_none());
}

#[test]
fn send_message_and_connect_need_an_existing_tab() {
    let (_d, mut h, id) = setup(full());
    assert_eq!(error(&call(&mut h, &id, 1, "tabs.sendMessage", json!([99, "hi", null])), 1), "No tab with id: 99.");
    assert_eq!(error(&call(&mut h, &id, 2, "tabs.connect", json!([99, null])), 2), "No tab with id: 99.");
    // tab 2 exists but has no content script: Chrome's wording
    assert!(error(&call(&mut h, &id, 3, "tabs.connect", json!([2, { "name": "x" }])), 3).contains("Receiving end does not exist"));
}

#[test]
fn windows_are_read_with_populate_and_type_filters() {
    let (_d, mut h, id) = setup(json!({ "permissions": ["tabs"] }));
    let all = value(&call(&mut h, &id, 1, "windows.getAll", json!([null])), 1);
    assert_eq!(all.as_array().map(Vec::len), Some(2), "normal and popup by default");
    let normal = value(&call(&mut h, &id, 2, "windows.getAll", json!([{ "windowTypes": ["normal"], "populate": true }])), 2);
    assert_eq!(normal[0]["tabs"].as_array().map(Vec::len), Some(5));
    assert_eq!(normal[0]["tabs"][0]["url"], "https://a.test/");
    assert_eq!(value(&call(&mut h, &id, 3, "windows.get", json!([-2, null])), 3)["id"], 1);
    assert_eq!(value(&call(&mut h, &id, 4, "windows.getLastFocused", json!([null])), 4)["focused"], true);
    assert_eq!(error(&call(&mut h, &id, 5, "windows.get", json!([9, null])), 5), "No window with id: 9.");
    assert_eq!(error(&call(&mut h, &id, 6, "windows.get", json!([-1, null])), 6), "No window with id: -1.");
    assert_eq!(error(&call(&mut h, &id, 7, "windows.get", json!([1, { "windowTypes": ["popup"] }])), 7), "No window with id: 1.");
    // without the tabs permission, the populated tabs hide their page
    let (_d2, mut h2, id2) = setup(json!({}));
    let w = value(&call(&mut h2, &id2, 1, "windows.getCurrent", json!([{ "populate": true }])), 1);
    assert!(w["tabs"][0].get("url").is_none());
}

#[test]
fn window_create_update_and_remove_validate_then_leave() {
    let (_d, mut h, id) = setup(full());
    let win = |fx: &[Effect]| match op(fx) {
        BrowserOp::Window(w) => w,
        other => panic!("{other:?}"),
    };
    match win(&call(&mut h, &id, 1, "windows.create", json!([{ "url": ["https://a.test/", "p.html"], "focused": false, "type": "popup", "width": 300 }]))) {
        WindowOp::Create { urls, focused, incognito, kind, bounds, .. } => {
            assert_eq!(urls, ["https://a.test/".to_string(), format!("chrome-extension://{id}/p.html")]);
            assert_eq!((focused, incognito, kind.as_str(), bounds.width), (false, false, "popup", Some(300)));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(win(&call(&mut h, &id, 2, "windows.create", json!([{ "incognito": true }]))), WindowOp::Create { incognito: true, .. }));
    assert_eq!(error(&call(&mut h, &id, 3, "windows.create", json!([{ "tabId": 99 }])), 3), "No tab with id: 99.");
    assert!(error(&call(&mut h, &id, 4, "windows.create", json!([{ "tabId": 1, "url": "https://a.test/" }])), 4).contains("Both tabId and url"));
    assert!(error(&call(&mut h, &id, 5, "windows.update", json!([1, { "state": "maximized", "width": 400 }])), 5).contains("cannot be combined"));
    assert!(matches!(win(&call(&mut h, &id, 6, "windows.update", json!([1, { "state": "fullscreen", "focused": true }]))), WindowOp::Update { window_id: 1, state: Some(s), focused: Some(true), .. } if s == "fullscreen"));
    assert_eq!(error(&call(&mut h, &id, 7, "windows.update", json!([9, {}])), 7), "No window with id: 9.");
    assert!(matches!(win(&call(&mut h, &id, 8, "windows.remove", json!([-2]))), WindowOp::Remove { window_id: 1 }));
    // the answer of a window operation is scrubbed like a tab's
    let fx = h.browser_done(1, Ok(json!({ "id": 1, "tabs": [{ "id": 1, "index": 0, "windowId": 1, "url": "https://a.test/" }] })));
    assert_eq!(value(&fx, 1)["tabs"][0]["url"], "https://a.test/");
}

#[test]
fn tab_groups_are_read_updated_and_moved() {
    let (_d, mut h, id) = setup(full());
    assert_eq!(value(&call(&mut h, &id, 1, "tabGroups.get", json!([100])), 1), json!({ "id": 100, "windowId": 1, "title": "Work", "color": "blue", "collapsed": false, "shared": false }));
    assert_eq!(error(&call(&mut h, &id, 2, "tabGroups.get", json!([5])), 2), "No group with id: 5.");
    assert_eq!(value(&call(&mut h, &id, 3, "tabGroups.query", json!([{ "color": "blue" }])), 3).as_array().map(Vec::len), Some(1));
    assert_eq!(value(&call(&mut h, &id, 4, "tabGroups.query", json!([{ "title": "Play*" }])), 4).as_array().map(Vec::len), Some(0));
    let fx = call(&mut h, &id, 5, "tabGroups.update", json!([100, { "title": "Play", "color": "red", "collapsed": true }]));
    assert!(matches!(op(&fx), BrowserOp::Group(GroupOp::Update { group_id: 100, title: Some(t), color: Some(c), collapsed: Some(true) }) if t == "Play" && c == "red"));
    assert!(matches!(op(&call(&mut h, &id, 6, "tabGroups.move", json!([100, { "index": 0 }]))), BrowserOp::Group(GroupOp::Move { group_id: 100, index: 0, window_id: 1 })));
    assert!(error(&call(&mut h, &id, 7, "tabGroups.move", json!([100, { "index": 0, "windowId": 2 }])), 7).contains("single window"));
    // the namespace needs its permission
    let (_d2, mut h2, id2) = setup(json!({ "permissions": ["tabs"] }));
    assert!(error(&call(&mut h2, &id2, 1, "tabGroups.get", json!([100])), 1).contains("permission"));
}

#[test]
fn tab_events_reach_the_extensions_that_hold_the_right_permissions() {
    let (_d, mut h, _id) = setup(json!({ "permissions": ["tabs"] }));
    let fx = h.emit_tab_event(&TabEvent::Created(tab(9, 5, "https://z.test/")));
    let names = delivered(&fx);
    assert!(names.contains(&"tabs.onCreated".to_string()), "{fx:?}");
    // group events need tabGroups
    let g = GroupInfo { id: 1, window_id: 1, title: String::new(), color: "grey".into(), collapsed: false };
    assert!(delivered(&h.emit_tab_event(&TabEvent::GroupCreated(g))).is_empty());
}

fn delivered(fx: &[Effect]) -> Vec<String> {
    use crate::router::RouterAction;
    fx.iter()
        .flat_map(|e| match e {
            Effect::Router(RouterAction::DeliverRunning { name, .. }) => vec![name.clone()],
            Effect::Router(RouterAction::DeliverToWorker { events, .. }) => events.iter().map(|(n, _)| n.clone()).collect(),
            Effect::Router(RouterAction::StartWorker { .. }) => vec![],
            _ => vec![],
        })
        .collect()
}
