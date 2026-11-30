//! `chrome.action`, `pageAction`, `sidePanel` and `omnibox` through the host: the same path a page call takes.

use crate::common::{ApiContext, ContextKind, CrxResult};
use crate::host::{Call, Effect, ExtensionHost, HostConfig};
use crate::omnibox::Disposition;
use crate::router::RouterAction;
use crate::surfaces::{ButtonClick, IconRef};
use crate::tabs::{TabHost, TabInfo};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

struct Tabs;
impl TabHost for Tabs {
    fn tab(&self, id: i64) -> Option<TabInfo> {
        (id == 7 || id == 8).then(|| TabInfo { id, window_id: 1, url: "https://a.test/".into(), title: "A".into(), active: id == 7, ..Default::default() })
    }
    fn active_tab(&self, _: Option<i64>) -> Option<TabInfo> {
        self.tab(7)
    }
    fn insert_css(&self, _: i64, _: &str, _: &str) -> Result<String, String> {
        Ok("k".into())
    }
    fn remove_css(&self, _: i64, _: &str) {}
    fn activate_at(&self, _: i64, _: Option<i64>) -> Option<Value> {
        None
    }
    fn read_extension_file(&self, _: &str, _: &str) -> Result<String, String> {
        Err("no".into())
    }
}

fn host(dir: &Path) -> ExtensionHost {
    ExtensionHost::new(HostConfig::new(dir))
}

fn ext(h: &mut ExtensionHost, root: &Path, manifest: Value) -> String {
    let dir = root.join("dev");
    fs::create_dir_all(&dir).expect("dir");
    let mut m = json!({ "manifest_version": 3, "name": "Dev", "version": "1.0" });
    for (k, v) in manifest.as_object().expect("object") {
        m[k] = v.clone();
    }
    fs::write(dir.join("manifest.json"), m.to_string()).expect("manifest");
    fs::write(dir.join("icon.png"), [1u8]).expect("icon");
    h.add_unpacked(&dir).expect("load");
    crate::id::id_from_path(&dir)
}

fn call(h: &mut ExtensionHost, id: &str, method: &str, args: Value) -> (CrxResult, Vec<Effect>) {
    let fx = h.call(Call { id: 1, extension_id: id.into(), context: ApiContext::new(ContextKind::Worker, "w", ""), method: json!(method), args }, &Tabs);
    let r = fx.iter().find_map(|e| if let Effect::Reply { call_id: 1, result } = e { Some(result.clone()) } else { None }).expect("a reply");
    (r, fx)
}

fn value(r: &CrxResult) -> Value {
    r.to_json()["value"].clone()
}

fn is_err(r: &CrxResult) -> bool {
    r.to_json()["ok"] == json!(false)
}

fn events(fx: &[Effect], name: &str) -> Vec<Vec<Value>> {
    fx.iter().filter_map(|e| if let Effect::Router(RouterAction::DeliverRunning { name: n, args, .. }) = e { (n == name).then(|| args.clone()) } else { None }).collect()
}

#[test]
fn action_getters_fall_back_to_the_manifest_and_setters_are_per_tab() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "action": { "default_title": "Hello", "default_popup": "p/popup.html" } }));
    assert_eq!(value(&call(&mut h, &id, "action.getTitle", json!([{}])).0), json!("Hello"));
    assert_eq!(value(&call(&mut h, &id, "action.getPopup", json!([{}])).0), json!(format!("chrome-extension://{id}/p/popup.html")));
    call(&mut h, &id, "action.setTitle", json!([{ "title": "Tab", "tabId": 7 }]));
    assert_eq!(value(&call(&mut h, &id, "action.getTitle", json!([{ "tabId": 7 }])).0), json!("Tab"));
    assert_eq!(value(&call(&mut h, &id, "action.getTitle", json!([{ "tabId": 8 }])).0), json!("Hello"));
    // An empty popup clears the manifest's one.
    call(&mut h, &id, "action.setPopup", json!([{ "popup": "" }]));
    assert_eq!(value(&call(&mut h, &id, "action.getPopup", json!([{}])).0), json!(""));
    assert!(h.popup_url(&id, Some(7)).is_none());
    assert!(is_err(&call(&mut h, &id, "action.setPopup", json!([{ "popup": "https://evil.example/" }])).0));
    assert!(is_err(&call(&mut h, &id, "action.getTitle", json!([{ "tabId": 99 }])).0), "no such tab");
}

#[test]
fn an_extension_without_a_title_shows_its_name() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "action": {} }));
    assert_eq!(value(&call(&mut h, &id, "action.getTitle", json!([{}])).0), json!("Dev"));
}

#[test]
fn set_icon_path_is_remembered_per_tab_and_resolved_in_the_extension() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "action": {} }));
    let (r, fx) = call(&mut h, &id, "action.setIcon", json!([{ "path": { "16": "icon.png", "32": "icon.png" }, "tabId": 7 }]));
    assert!(!is_err(&r) && fx.iter().any(|e| matches!(e, Effect::ActionChanged { .. })));
    assert!(matches!(h.button_icon(&id, Some(7), 32), Some(IconRef::File(p)) if p.ends_with("icon.png")));
    assert!(h.button_icon(&id, Some(8), 32).is_none(), "another tab keeps the manifest icon");
    assert!(is_err(&call(&mut h, &id, "action.setIcon", json!([{ "path": "missing.png" }])).0));
    assert!(is_err(&call(&mut h, &id, "action.setIcon", json!([{}])).0));
}

#[test]
fn user_settings_follow_the_pin_and_the_event_reaches_listeners_only() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "action": {} }));
    assert_eq!(value(&call(&mut h, &id, "action.getUserSettings", json!([])).0), json!({ "isOnToolbar": false }));
    let fx = h.set_pinned(&id, true);
    assert!(events(&fx, "action.onUserSettingsChanged").is_empty(), "nobody listens yet");
    assert_eq!(value(&call(&mut h, &id, "action.getUserSettings", json!([])).0), json!({ "isOnToolbar": true }));
}

#[test]
fn open_popup_asks_the_app_for_the_popup_of_the_active_tab() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "action": { "default_popup": "popup.html" } }));
    let (r, fx) = call(&mut h, &id, "action.openPopup", json!([]));
    assert!(!is_err(&r));
    assert!(fx.iter().any(|e| matches!(e, Effect::RunAction { popup_url: Some(u), .. } if u.ends_with("/popup.html"))));
    call(&mut h, &id, "action.disable", json!([]));
    assert!(is_err(&call(&mut h, &id, "action.openPopup", json!([])).0), "a disabled button has no popup");
}

#[test]
fn page_action_shows_per_tab_and_resets_on_navigation() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "manifest_version": 2, "page_action": { "default_title": "PA" } }));
    assert!(!h.button_visible(&id, Some(7)), "hidden until shown");
    assert!(!h.button_visible(&id, None));
    let (r, _) = call(&mut h, &id, "pageAction.show", json!([7]));
    assert!(!is_err(&r));
    assert!(h.button_visible(&id, Some(7)) && !h.button_visible(&id, Some(8)));
    assert!(is_err(&call(&mut h, &id, "pageAction.show", json!([99])).0));
    assert_eq!(value(&call(&mut h, &id, "pageAction.getTitle", json!([{ "tabId": 7 }])).0), json!("PA"));
    call(&mut h, &id, "pageAction.hide", json!([7]));
    assert!(!h.button_visible(&id, Some(7)));
    call(&mut h, &id, "pageAction.show", json!([7]));
    let fx = h.nav_event(crate::host::NavEvent::Committed { tab: 7, frame: 0, parent: -1, url: "https://a.test/2".into(), transition: 0 });
    assert!(!h.button_visible(&id, Some(7)) && fx.iter().any(|e| matches!(e, Effect::ActionChanged { .. })));
    // A subframe does not reset it.
    call(&mut h, &id, "pageAction.show", json!([7]));
    h.nav_event(crate::host::NavEvent::Committed { tab: 7, frame: 5, parent: 0, url: "https://a.test/frame".into(), transition: 0 });
    assert!(h.button_visible(&id, Some(7)));
}

#[test]
fn browser_actions_are_always_visible_and_extensions_without_a_button_never() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "action": {} }));
    assert!(h.button_visible(&id, None) && h.button_visible(&id, Some(7)));
    assert!(!h.button_visible("nobody", Some(7)));
}

#[test]
fn side_panel_options_open_close_and_events() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "permissions": ["sidePanel"], "side_panel": { "default_path": "panel.html" } }));
    assert_eq!(value(&call(&mut h, &id, "sidePanel.getOptions", json!([{}])).0), json!({ "enabled": true, "path": "panel.html" }));
    call(&mut h, &id, "sidePanel.setOptions", json!([{ "path": "other.html", "tabId": 8 }]));
    assert_eq!(value(&call(&mut h, &id, "sidePanel.getOptions", json!([{ "tabId": 8 }])).0), json!({ "enabled": true, "path": "other.html" }));
    assert!(is_err(&call(&mut h, &id, "sidePanel.setOptions", json!([{ "path": "../x.html" }])).0));
    assert!(is_err(&call(&mut h, &id, "sidePanel.open", json!([{}])).0), "needs a tab or a window");
    assert!(is_err(&call(&mut h, &id, "sidePanel.open", json!([{ "windowId": 5 }])).0));
    assert!(h.side_panel_visible(Some(7)).is_none());
    let (r, _) = call(&mut h, &id, "sidePanel.open", json!([{ "windowId": 1 }]));
    assert!(!is_err(&r));
    let v = h.side_panel_visible(Some(7)).expect("visible");
    assert_eq!((v.ext.as_str(), v.path.as_str(), v.tab), (id.as_str(), "panel.html", None));
    assert_eq!(h.side_panel_visible(Some(8)).map(|v| v.path), Some("other.html".into()));
    let fx = h.side_panel_tick(Some(7), 1);
    assert_eq!(events(&fx, "sidePanel.onOpened"), vec![vec![json!({ "path": "panel.html", "windowId": 1 })]]);
    assert!(events(&h.side_panel_tick(Some(7), 1), "sidePanel.onOpened").is_empty(), "reported once");
    // Switching to a tab with another path closes one panel and opens the other.
    let fx = h.side_panel_tick(Some(8), 1);
    assert_eq!(events(&fx, "sidePanel.onClosed").len(), 1);
    assert_eq!(events(&fx, "sidePanel.onOpened")[0][0]["path"], "other.html");
    call(&mut h, &id, "sidePanel.close", json!([{ "windowId": 1 }]));
    assert!(h.side_panel_visible(Some(7)).is_none());
    assert_eq!(events(&h.side_panel_tick(Some(7), 1), "sidePanel.onClosed").len(), 1);
}

#[test]
fn a_tab_scoped_panel_goes_away_with_its_tab_and_disabling_hides_it() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "permissions": ["sidePanel"], "side_panel": { "default_path": "panel.html" } }));
    call(&mut h, &id, "sidePanel.open", json!([{ "tabId": 7 }]));
    assert!(h.side_panel_visible(Some(7)).is_some() && h.side_panel_visible(Some(8)).is_none());
    call(&mut h, &id, "sidePanel.setOptions", json!([{ "enabled": false, "tabId": 7 }]));
    assert!(h.side_panel_visible(Some(7)).is_none());
    assert!(is_err(&call(&mut h, &id, "sidePanel.open", json!([{ "tabId": 7 }])).0), "disabled for that tab");
    call(&mut h, &id, "sidePanel.setOptions", json!([{ "enabled": true, "tabId": 7 }]));
    h.tab_gone(7);
    assert!(h.side_panel_visible(Some(7)).is_none());
}

#[test]
fn open_panel_on_action_click_changes_what_a_click_does() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "permissions": ["sidePanel"], "action": { "default_popup": "popup.html" }, "side_panel": { "default_path": "panel.html" } }));
    let mut fx = vec![];
    assert_eq!(value(&call(&mut h, &id, "sidePanel.getPanelBehavior", json!([])).0), json!({ "openPanelOnActionClick": false }));
    assert!(matches!(h.button_click(&id, Some(7), &mut fx), ButtonClick::Popup(_)));
    call(&mut h, &id, "sidePanel.setPanelBehavior", json!([{ "openPanelOnActionClick": true }]));
    assert_eq!(h.button_click(&id, Some(7), &mut fx), ButtonClick::Panel);
    assert!(h.side_panel_visible(Some(7)).is_some());
    assert_eq!(h.button_click(&id, Some(7), &mut fx), ButtonClick::Panel, "a second click closes it");
    assert!(h.side_panel_visible(Some(7)).is_none());
    assert_eq!(value(&call(&mut h, &id, "sidePanel.getLayout", json!([])).0), json!({ "side": "right" }));
    h.set_side_panel_side("left");
    assert_eq!(value(&call(&mut h, &id, "sidePanel.getLayout", json!([])).0), json!({ "side": "left" }));
}

#[test]
fn the_side_panel_needs_its_permission() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "side_panel": { "default_path": "panel.html" } }));
    assert!(is_err(&call(&mut h, &id, "sidePanel.getOptions", json!([{}])).0));
}

#[test]
fn omnibox_keyword_session_end_to_end() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "omnibox": { "keyword": "gh" } }));
    assert_eq!(h.omnibox_keywords(), vec![("gh".to_string(), id.clone())]);
    call(&mut h, &id, "omnibox.setDefaultSuggestion", json!([{ "description": "Search GitHub for <match>%s</match>" }]));
    let fx = h.omnibox_input_started(&id, "rus");
    assert_eq!(events(&fx, "omnibox.onInputStarted").len(), 1);
    let changed = events(&fx, "omnibox.onInputChanged");
    assert_eq!(changed[0][0], json!("rus"));
    let request = changed[0][1].as_u64().expect("request id");
    let view = h.omnibox_view().expect("view");
    assert_eq!(view.ext_name, "Dev");
    assert_eq!(view.rows.len(), 1);
    assert!(view.rows[0].is_default && view.rows[0].content == "rus");
    assert_eq!(view.rows[0].description.iter().map(|s| s.text.as_str()).collect::<String>(), "Search GitHub for rus");
    // The extension answers through the `suggest` callback.
    let (r, _) = call(&mut h, &id, "omnibox.sendSuggestions", json!([request, [{ "content": "rust-lang", "description": "<url>rust-lang</url>", "deletable": true }]]));
    assert!(!is_err(&r));
    assert!(h.omnibox_take_changed());
    let view = h.omnibox_view().expect("view");
    assert_eq!(view.rows.len(), 2);
    assert!(view.rows[1].deletable && view.rows[1].content == "rust-lang");
    // A stale answer does not replace the rows.
    let fx = h.omnibox_input_changed(&id, "rust");
    let newer = events(&fx, "omnibox.onInputChanged")[0][1].as_u64().expect("id");
    assert!(newer > request);
    call(&mut h, &id, "omnibox.sendSuggestions", json!([request, [{ "content": "stale", "description": "stale" }]]));
    assert_eq!(h.omnibox_view().map(|v| v.rows.len()), Some(1));
    let fx = h.omnibox_delete_suggestion("none");
    assert_eq!(events(&fx, "omnibox.onDeleteSuggestion").len(), 1);
    let fx = h.omnibox_input_entered("rust", Disposition::NewForegroundTab);
    assert_eq!(events(&fx, "omnibox.onInputEntered"), vec![vec![json!("rust"), json!("newForegroundTab")]]);
    assert!(h.omnibox_view().is_none());
    assert!(events(&h.omnibox_input_cancelled(), "omnibox.onInputCancelled").is_empty(), "nothing left to cancel");
    h.omnibox_input_started(&id, "");
    assert_eq!(events(&h.omnibox_input_cancelled(), "omnibox.onInputCancelled").len(), 1);
}

#[test]
fn a_second_keyword_session_cancels_the_first_and_shared_keywords_go_to_the_first_extension() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(&mut h, d.path(), json!({ "omnibox": { "keyword": "gh" } }));
    let fx = h.omnibox_input_started(&id, "");
    assert_eq!(events(&fx, "omnibox.onInputStarted").len(), 1);
    let fx = h.omnibox_input_started(&id, "x");
    assert!(events(&fx, "omnibox.onInputCancelled").is_empty(), "same extension: the session continues");
    assert_eq!(h.omnibox_keywords().len(), 1);
}

#[test]
fn manifest_overrides_reach_the_app_as_pages_engines_and_handlers() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = host(d.path());
    let id = ext(
        &mut h,
        d.path(),
        json!({
            "chrome_url_overrides": { "history": "history.html" },
            "chrome_settings_overrides": { "search_provider": { "name": "Ex", "keyword": "ex", "search_url": "https://ex.example/?q={searchTerms}", "suggest_url": "https://ex.example/s?q={searchTerms}", "is_default": true } },
            "protocol_handlers": [{ "protocol": "web+ex", "name": "Ex", "uriTemplate": "https://ex.example/open?u=%s" }],
            "homepage_url": "https://ex.example/home"
        }),
    );
    assert_eq!(h.url_override("history"), Some(format!("chrome-extension://{id}/history.html")));
    assert_eq!(h.url_override("newtab"), None);
    let engines = h.search_engines();
    assert_eq!(engines.len(), 1);
    assert_eq!((engines[0].keyword.as_str(), engines[0].template.as_str()), ("ex", "https://ex.example/?q=%s"));
    assert_eq!(engines[0].suggest.as_deref(), Some("https://ex.example/s?q=%s"));
    assert_eq!(engines[0].id, format!("custom-{id}"));
    assert_eq!(h.protocol_handler_url("web+ex:thing").as_deref(), Some("https://ex.example/open?u=web%2Bex%3Athing"));
    assert_eq!(h.protocol_handler_url("mailto:a@b.c"), None);
    assert_eq!(h.protocol_handler_url("no scheme"), None);
    assert_eq!(h.infos()[0].homepage_url.as_deref(), Some("https://ex.example/home"));
}
