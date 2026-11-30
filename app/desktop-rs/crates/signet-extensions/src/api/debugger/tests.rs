//! `chrome.debugger` and `chrome.pageCapture` through the gate, over a fake browser and a fake CDP transport (the app's
//! side is played by the test: it answers `browser_done`).

use super::*;
use crate::common::{ApiContext, ContextKind, CrxResult};
use crate::host::{Call, HostConfig};
use crate::tabs::{TabHost, TabInfo};
use std::fs;
use std::path::Path;

struct Fake;

fn tab(id: i64, url: &str) -> TabInfo {
    TabInfo { id, window_id: 1, index: id - 1, url: url.into(), title: format!("T{id}"), group_id: -1, auto_discardable: true, ..Default::default() }
}

impl TabHost for Fake {
    fn tab(&self, id: i64) -> Option<TabInfo> {
        self.all_tab_ids().contains(&id).then(|| match id {
            1 => tab(1, "https://a.test/"),
            2 => tab(2, "chrome://settings"),
            3 => tab(3, "chrome-extension://aaaabbbbccccddddeeeeffffgggghhhh/page.html"),
            4 => tab(4, "https://chromewebstore.google.com/detail/x"),
            _ => tab(5, "https://b.test/"),
        })
    }
    fn active_tab(&self, _: Option<i64>) -> Option<TabInfo> {
        self.tab(1)
    }
    fn all_tab_ids(&self) -> Vec<i64> {
        vec![1, 2, 3, 4, 5]
    }
    fn insert_css(&self, _: i64, _: &str, _: &str) -> Result<String, String> {
        Ok("k".into())
    }
    fn remove_css(&self, _: i64, _: &str) {}
    fn activate_at(&self, _: i64, _: Option<i64>) -> Option<serde_json::Value> {
        None
    }
    fn read_extension_file(&self, _: &str, _: &str) -> Result<String, String> {
        Err("none".into())
    }
}

fn setup() -> (tempfile::TempDir, ExtensionHost, String) {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = ExtensionHost::new(HostConfig::new(d.path()));
    let dir = d.path().join("dev");
    fs::create_dir_all(&dir).expect("dir");
    let m = json!({ "manifest_version": 3, "name": "Dev", "version": "1.0", "permissions": ["debugger", "pageCapture"] });
    fs::write(dir.join("manifest.json"), m.to_string()).expect("manifest");
    h.add_unpacked(&dir).expect("load");
    let id = crate::id::id_from_path(Path::new(&dir));
    (d, h, id)
}

fn call(h: &mut ExtensionHost, id: &str, n: u64, method: &str, args: Value) -> Vec<Effect> {
    h.call(Call { id: n, extension_id: id.into(), context: ApiContext::new(ContextKind::Worker, "w", ""), method: json!(method), args }, &Fake)
}

fn error(fx: &[Effect], n: u64) -> String {
    fx.iter()
        .find_map(|e| match e {
            Effect::Reply { call_id, result: CrxResult::Err(e) } if *call_id == n => Some(e.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no error for call {n} in {fx:?}"))
}

fn value(fx: &[Effect], n: u64) -> Value {
    fx.iter()
        .find_map(|e| match e {
            Effect::Reply { call_id, result: CrxResult::Ok(v) } if *call_id == n => Some(v.clone().unwrap_or(Value::Null)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no value for call {n} in {fx:?}"))
}

fn cdp(fx: &[Effect]) -> CdpOp {
    fx.iter()
        .find_map(|e| match e {
            Effect::Browser { op: BrowserOp::Cdp(op), .. } => Some(op.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no protocol operation in {fx:?}"))
}

fn banners(fx: &[Effect]) -> Vec<usize> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Debugger(DebuggerEffect::Banner { targets, .. }) => Some(*targets),
            _ => None,
        })
        .collect()
}

/// Attach to a tab and let the fake app answer.
fn attach(h: &mut ExtensionHost, id: &str, n: u64, tab_id: i64) -> Vec<Effect> {
    let mut fx = call(h, id, n, "debugger.attach", json!([{ "tabId": tab_id }, "1.3"]));
    fx.extend(h.browser_done(n, Ok(Value::Null)));
    fx
}

/// Events the host queued for the extension, as (name, args).
fn emitted(h: &ExtensionHost) -> Vec<(String, Vec<Value>)> {
    h.out.drain().into_iter().map(|e| (e.name, e.args)).collect()
}

#[test]
fn attach_checks_the_target_and_the_version_with_chromes_texts() {
    let (_d, mut h, id) = setup();
    let e = |h: &mut ExtensionHost, n: u64, args: Value| error(&call(h, &id, n, "debugger.attach", args), n);
    assert_eq!(e(&mut h, 1, json!([{ "tabId": 99 }, "1.3"])), "No tab with given id 99.");
    assert_eq!(e(&mut h, 2, json!([{ "tabId": 2 }, "1.3"])), "Cannot access a chrome:// URL");
    assert_eq!(e(&mut h, 3, json!([{ "tabId": 3 }, "1.3"])), "Cannot access a chrome-extension:// URL of different extension");
    assert_eq!(e(&mut h, 4, json!([{ "tabId": 4 }, "1.3"])), "Cannot attach to this target.");
    assert_eq!(e(&mut h, 5, json!([{ "tabId": 1 }, "2.0"])), "Requested protocol version is not supported: 2.0.");
    assert_eq!(e(&mut h, 6, json!([{}, "1.3"])), "Invalid target.");
    assert_eq!(e(&mut h, 7, json!([{ "extensionId": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" }, "1.3"])), "Cannot attach to this target.");
    assert_eq!(e(&mut h, 8, json!([{ "targetId": "unknown" }, "1.3"])), "No target with given id found.");
}

#[test]
fn attach_shows_the_warning_and_a_second_debugger_is_refused() {
    let (_d, mut h, id) = setup();
    let fx = call(&mut h, &id, 1, "debugger.attach", json!([{ "tabId": 1 }, "1.3"]));
    assert_eq!(cdp(&fx), CdpOp::Attach { target: DebugTarget::Tab(1) });
    assert_eq!(banners(&fx), vec![1]);
    let fx = h.browser_done(1, Ok(Value::Null));
    assert!(matches!(&fx[0], Effect::Reply { call_id: 1, result: CrxResult::Ok(None) }));
    assert_eq!(error(&call(&mut h, &id, 2, "debugger.attach", json!([{ "tabId": 1 }, "1.3"])), 2), "Another debugger is already attached to the tab with id: 1.");
    // a failure of the engine undoes the attachment and the warning
    call(&mut h, &id, 3, "debugger.attach", json!([{ "tabId": 5 }, "1.3"]));
    let fx = h.browser_done(3, Err("view not ready".into()));
    assert_eq!(banners(&fx), vec![1]);
    assert_eq!(error(&fx, 3), "view not ready");
    assert!(attach(&mut h, &id, 4, 5).iter().any(|e| matches!(e, Effect::Reply { call_id: 4, result: CrxResult::Ok(None) })));
}

#[test]
fn detach_and_send_need_an_attachment() {
    let (_d, mut h, id) = setup();
    assert_eq!(error(&call(&mut h, &id, 1, "debugger.detach", json!([{ "tabId": 1 }])), 1), "Debugger is not attached to the tab with id: 1.");
    assert_eq!(error(&call(&mut h, &id, 2, "debugger.sendCommand", json!([{ "tabId": 1 }, "Page.reload", null])), 2), "Debugger is not attached to the tab with id: 1.");
    attach(&mut h, &id, 3, 1);
    let fx = call(&mut h, &id, 4, "debugger.detach", json!([{ "tabId": 1 }]));
    assert!(fx.iter().any(|e| matches!(e, Effect::Debugger(DebuggerEffect::Release { target: DebugTarget::Tab(1) }))));
    assert_eq!(banners(&fx), vec![0]);
    // asked by the extension: no onDetach
    assert!(emitted(&h).iter().all(|(n, _)| n != "debugger.onDetach"));
}

#[test]
fn commands_reach_the_app_and_the_result_comes_back() {
    let (_d, mut h, id) = setup();
    attach(&mut h, &id, 1, 1);
    let fx = call(&mut h, &id, 2, "debugger.sendCommand", json!([{ "tabId": 1 }, "Runtime.evaluate", { "expression": "1+1" }]));
    assert_eq!(cdp(&fx), CdpOp::Send { target: DebugTarget::Tab(1), session: None, method: "Runtime.evaluate".into(), params: json!({ "expression": "1+1" }) });
    let fx = h.browser_done(2, Ok(json!({ "result": { "type": "number", "value": 2 } })));
    assert_eq!(value(&fx, 2), json!({ "result": { "type": "number", "value": 2 } }));
    // a protocol error is the error of the call
    call(&mut h, &id, 3, "debugger.sendCommand", json!([{ "tabId": 1 }, "Nope.nope", null]));
    assert_eq!(error(&h.browser_done(3, Err("'Nope.nope' wasn't found".into())), 3), "'Nope.nope' wasn't found");
}

#[test]
fn the_commands_that_would_hurt_the_shared_connection_are_guarded() {
    let mut s = Session::default();
    assert_eq!(plan_command(&mut s, true, "Page.disable", &json!({})), Plan::Swallow(json!({})));
    assert_eq!(plan_command(&mut s, true, "Runtime.disable", &json!({})), Plan::Swallow(json!({})));
    assert_eq!(plan_command(&mut s, true, "Target.setAutoAttach", &json!({ "autoAttach": false })), Plan::Swallow(json!({})));
    assert_eq!(
        plan_command(&mut s, true, "Target.setAutoAttach", &json!({ "autoAttach": true, "waitForDebuggerOnStart": true })),
        Plan::Send(json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }))
    );
    // in a child session the commands go through untouched
    assert_eq!(plan_command(&mut s, false, "Page.disable", &json!({})), Plan::Send(json!({})));
    assert_eq!(plan_command(&mut s, false, "Target.setAutoAttach", &json!({ "autoAttach": false })), Plan::Send(json!({ "autoAttach": false })));
}

#[test]
fn only_the_events_of_enabled_domains_reach_the_extension() {
    let (_d, mut h, id) = setup();
    attach(&mut h, &id, 1, 1);
    let t = DebugTarget::Tab(1);
    // Signet's own machine enabled Page: the extension must not see it
    assert!(!h.route_debugger_event(&t, None, "Page.frameNavigated", json!({})));
    call(&mut h, &id, 2, "debugger.sendCommand", json!([{ "tabId": 1 }, "Network.enable", null]));
    h.browser_done(2, Ok(json!({})));
    assert!(h.route_debugger_event(&t, None, "Network.requestWillBeSent", json!({ "requestId": "7" })));
    assert!(h.route_debugger_event(&t, None, "Inspector.detached", json!({})));
    assert!(!h.route_debugger_event(&t, None, "Page.frameNavigated", json!({})));
    let ev = emitted(&h);
    assert_eq!(ev[0].0, "debugger.onEvent");
    assert_eq!(ev[0].1, vec![json!({ "tabId": 1 }), json!("Network.requestWillBeSent"), json!({ "requestId": "7" })]);
    // after disable it stops
    call(&mut h, &id, 3, "debugger.sendCommand", json!([{ "tabId": 1 }, "Network.disable", null]));
    h.browser_done(3, Ok(json!({})));
    assert!(!h.route_debugger_event(&t, None, "Network.requestWillBeSent", json!({})));
    // a tab nobody debugs has no listener
    assert!(!h.route_debugger_event(&DebugTarget::Tab(5), None, "Network.requestWillBeSent", json!({})));
}

#[test]
fn child_sessions_are_known_only_after_the_extensions_own_auto_attach() {
    let (_d, mut h, id) = setup();
    attach(&mut h, &id, 1, 1);
    let t = DebugTarget::Tab(1);
    // not asked: the announcement of a session (Signet's machine) is hidden, and so are its events
    assert!(!h.route_debugger_event(&t, None, "Target.attachedToTarget", json!({ "sessionId": "S1" })));
    assert!(!h.route_debugger_event(&t, Some("S1".into()), "Network.dataReceived", json!({})));
    assert!(error(&call(&mut h, &id, 2, "debugger.sendCommand", json!([{ "tabId": 1, "sessionId": "S1" }, "Network.enable", null])), 2).contains("not found"));
    let fx = call(&mut h, &id, 3, "debugger.sendCommand", json!([{ "tabId": 1 }, "Target.setAutoAttach", { "autoAttach": true, "flatten": false }]));
    assert!(matches!(cdp(&fx), CdpOp::Send { params, .. } if params["flatten"] == json!(true) && params["waitForDebuggerOnStart"] == json!(false)));
    h.browser_done(3, Ok(json!({})));
    assert!(h.route_debugger_event(&t, None, "Target.attachedToTarget", json!({ "sessionId": "S2" })));
    // the child session answers to commands and its events carry the session id
    let fx = call(&mut h, &id, 4, "debugger.sendCommand", json!([{ "tabId": 1, "sessionId": "S2" }, "Network.enable", null]));
    assert!(matches!(cdp(&fx), CdpOp::Send { session: Some(s), .. } if s == "S2"));
    h.browser_done(4, Ok(json!({})));
    emitted(&h);
    assert!(h.route_debugger_event(&t, Some("S2".into()), "Network.dataReceived", json!({})));
    assert_eq!(emitted(&h)[0].1[0], json!({ "tabId": 1, "sessionId": "S2" }));
    assert!(h.route_debugger_event(&t, None, "Target.detachedFromTarget", json!({ "sessionId": "S2" })));
    assert!(!h.route_debugger_event(&t, Some("S2".into()), "Network.dataReceived", json!({})));
}

#[test]
fn closing_the_tab_or_unloading_or_cancelling_detaches() {
    let (_d, mut h, id) = setup();
    attach(&mut h, &id, 1, 1);
    attach(&mut h, &id, 2, 5);
    emitted(&h);
    h.tab_gone(1);
    let fx = h.debugger.take_fx();
    assert!(fx.iter().any(|e| matches!(e, Effect::Debugger(DebuggerEffect::Release { target: DebugTarget::Tab(1) }))));
    assert_eq!(emitted(&h), vec![("debugger.onDetach".to_string(), vec![json!({ "tabId": 1 }), json!("target_closed")])]);
    // Cancel on the warning
    let fx = h.debugger_cancel(&id);
    assert!(fx.iter().any(|e| matches!(e, Effect::Debugger(DebuggerEffect::Banner { targets: 0, .. }))), "{fx:?}");
    assert!(!h.debugger.attached.contains_key(&DebugTarget::Tab(5)));
    // an unload drops the rest without telling the extension that is gone
    attach(&mut h, &id, 3, 1);
    emitted(&h);
    h.debugger_extension_gone(&id);
    assert!(h.debugger.attached.is_empty());
    assert!(emitted(&h).is_empty());
}

#[test]
fn get_targets_lists_pages_and_the_background_page_and_feeds_attach_by_target_id() {
    let (_d, mut h, id) = setup();
    attach(&mut h, &id, 1, 5);
    let fx = call(&mut h, &id, 2, "debugger.getTargets", json!([]));
    let CdpOp::TargetIds { tabs, extension } = cdp(&fx) else { panic!("{fx:?}") };
    assert_eq!(tabs, vec![1, 2, 3, 4, 5]);
    assert_eq!(extension.as_deref(), Some(id.as_str()));
    let fx = h.browser_done(2, Ok(json!(["T-1", "T-2", "T-3", "T-4", "T-5", "BG"])));
    let list = value(&fx, 2);
    let list = list.as_array().expect("array");
    assert_eq!(list.len(), 6);
    assert_eq!(list[0]["id"], "T-1");
    assert_eq!((list[0]["type"].as_str(), list[0]["attached"].as_bool()), (Some("page"), Some(false)));
    assert_eq!(list[4]["attached"], true);
    assert_eq!((list[5]["type"].as_str(), list[5]["id"].as_str()), (Some("background_page"), Some("BG")));
    let fx = call(&mut h, &id, 3, "debugger.attach", json!([{ "targetId": "T-1" }, "1.3"]));
    assert_eq!(cdp(&fx), CdpOp::Attach { target: DebugTarget::Tab(1) });
}

#[test]
fn page_capture_asks_for_a_snapshot_of_a_tab() {
    let (_d, mut h, id) = setup();
    let fx = call(&mut h, &id, 1, "pageCapture.saveAsMHTML", json!([{ "tabId": 1 }]));
    assert_eq!(cdp(&fx), CdpOp::Mhtml { tab_id: 1 });
    let fx = h.browser_done(1, Ok(json!("MIME-Version: 1.0")));
    assert_eq!(value(&fx, 1), json!("MIME-Version: 1.0"));
    assert_eq!(error(&call(&mut h, &id, 2, "pageCapture.saveAsMHTML", json!([{ "tabId": 99 }])), 2), "No tab with id: 99.");
    assert_eq!(error(&call(&mut h, &id, 3, "pageCapture.saveAsMHTML", json!([{ "tabId": 2 }])), 3), "Cannot access a chrome:// URL");
}

#[test]
fn restricted_urls() {
    assert_eq!(restricted("https://chrome.google.com/webstore/detail/x", "e"), Some("Cannot attach to this target."));
    assert_eq!(restricted("https://chrome.google.com/other", "e"), None);
    assert_eq!(restricted("chrome-extension://abc/x.html", "abc"), None);
    assert_eq!(restricted("CHROME://flags", "abc"), Some("Cannot access a chrome:// URL"));
    assert!(version_supported("1.3") && version_supported("0.1") && version_supported("tot") && !version_supported("1.4") && !version_supported(""));
}

#[test]
fn an_extension_without_the_permission_has_no_debugger() {
    let d = tempfile::tempdir().expect("tempdir");
    let mut h = ExtensionHost::new(HostConfig::new(d.path()));
    let dir = d.path().join("dev");
    fs::create_dir_all(&dir).expect("dir");
    fs::write(dir.join("manifest.json"), json!({ "manifest_version": 3, "name": "Dev", "version": "1.0" }).to_string()).expect("manifest");
    h.add_unpacked(&dir).expect("load");
    let id = crate::id::id_from_path(Path::new(&dir));
    assert!(error(&call(&mut h, &id, 1, "debugger.attach", json!([{ "tabId": 1 }, "1.3"])), 1).contains("debugger"));
}
