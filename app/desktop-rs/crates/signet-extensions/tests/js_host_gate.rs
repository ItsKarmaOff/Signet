//! The binder and the host agree: every call the page-side binder makes for a broad set of `chrome.*` calls is replayed
//! into the real `ExtensionHost`, and none may be turned away by the gate (unavailable, wrong arguments, unsupported).
//! Skipped when `node` is not installed.

use serde_json::{json, Value};
use signet_extensions::common::{ApiContext, ContextKind, CrxResult};
use signet_extensions::host::{Call, Effect, ExtensionHost, HostConfig};
use signet_extensions::tabs::{TabHost, TabInfo};
use std::fs;
use std::process::Command;

struct Tabs;
impl TabHost for Tabs {
    fn tab(&self, id: i64) -> Option<TabInfo> {
        (id == 1).then(|| TabInfo { id: 1, window_id: 1, url: "https://a.test/".into(), active: true, ..Default::default() })
    }
    fn active_tab(&self, _: Option<i64>) -> Option<TabInfo> {
        self.tab(1)
    }
    fn all_tab_ids(&self) -> Vec<i64> {
        vec![1]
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

const DRIVER: &str = r#"
const posted = [];
globalThis.location = { href: 'chrome-extension://ID/sw.js', origin: 'chrome-extension://ID' };
globalThis.__signetPost = (channel, json) => {
  const msg = JSON.parse(json);
  posted.push({ method: msg.method, args: msg.args });
  setTimeout(() => globalThis.__signetCrxDispatch('signet-crx-reply', JSON.stringify({ id: msg.id, result: { ok: true } })), 0);
};
require('./context.js');
const other = 'b'.repeat(32);
const tries = [
  () => chrome.storage.local.get('a'), () => chrome.storage.local.set({ a: 1 }), () => chrome.storage.local.remove('a'), () => chrome.storage.local.clear(),
  () => chrome.storage.local.getBytesInUse(null), () => chrome.storage.sync.get(null), () => chrome.storage.session.get(null),
  () => chrome.alarms.create('x', { delayInMinutes: 1 }), () => chrome.alarms.create({ delayInMinutes: 1 }), () => chrome.alarms.get('x'),
  () => chrome.alarms.getAll(), () => chrome.alarms.clear('x'), () => chrome.alarms.clearAll(),
  () => chrome.tabs.query({}), () => chrome.tabs.get(1), () => chrome.tabs.create({ url: 'a.html' }), () => chrome.tabs.update({ url: 'https://x.test/' }),
  () => chrome.tabs.update(1, { muted: true }), () => chrome.tabs.remove(1), () => chrome.tabs.remove([1]), () => chrome.tabs.reload(), () => chrome.tabs.reload(1, { bypassCache: true }),
  () => chrome.tabs.sendMessage(1, { hi: 1 }), () => chrome.tabs.sendMessage(1, { hi: 1 }, { frameId: 0 }), () => chrome.tabs.captureVisibleTab(), () => chrome.tabs.captureVisibleTab({ format: 'png' }),
  () => chrome.tabs.detectLanguage(), () => chrome.tabs.duplicate(1), () => chrome.tabs.goBack(), () => chrome.tabs.getCurrent(),
  () => chrome.runtime.sendMessage('hi'), () => chrome.runtime.sendMessage(other, 'hi'), () => chrome.runtime.sendMessage({ a: 1 }),
  () => chrome.runtime.getContexts({}), () => chrome.runtime.getPlatformInfo(), () => chrome.runtime.setUninstallURL('https://x.test/'),
  () => chrome.runtime.openOptionsPage(), () => chrome.runtime.connect({ name: 'p' }).postMessage(1), () => chrome.runtime.connect(other, { name: 'q' }),
  () => chrome.action.setBadgeText({ text: '1' }), () => chrome.action.getBadgeText({}), () => chrome.action.setTitle({ title: 't' }), () => chrome.action.getTitle({}),
  () => chrome.action.enable(), () => chrome.action.disable(), () => chrome.action.isEnabled(), () => chrome.action.setPopup({ popup: 'p.html' }), () => chrome.action.getPopup({}),
  () => chrome.action.setBadgeBackgroundColor({ color: '#f00' }), () => chrome.action.setIcon({ imageData: { 16: { width: 1, height: 1, data: [0, 0, 0, 0] } } }),
  () => chrome.contextMenus.create({ id: 'a', title: 't' }), () => chrome.contextMenus.update('a', { title: 'u' }), () => chrome.contextMenus.remove('a'), () => chrome.contextMenus.removeAll(),
  () => chrome.notifications.create('n', { type: 'basic', title: 't', message: 'm', iconUrl: 'i.png' }), () => chrome.notifications.getAll(), () => chrome.notifications.clear('n'),
  () => chrome.windows.getAll(), () => chrome.windows.getCurrent(), () => chrome.windows.get(1), () => chrome.management.getSelf(),
  () => chrome.permissions.getAll(), () => chrome.permissions.contains({ permissions: ['tabs'] }), () => chrome.permissions.remove({ permissions: ['cookies'] }),
  () => chrome.proxy.settings.get({}), () => chrome.privacy.network.webRTCIPHandlingPolicy.get({}),
  () => chrome.declarativeNetRequest.getDynamicRules(), () => chrome.declarativeNetRequest.getEnabledRulesets(),
  () => chrome.scripting.executeScript({ target: { tabId: 1 }, func: () => 1 }), () => chrome.scripting.getRegisteredContentScripts(),
  () => chrome.cookies.getAll({}), () => chrome.history.search({ text: '' }), () => chrome.bookmarks.getTree(), () => chrome.sessions.getRecentlyClosed(),
  () => chrome.topSites.get(), () => chrome.search.query({ text: 'a', disposition: 'CURRENT_TAB', tabId: 1 }), () => chrome.readingList.query({}), () => chrome.browsingData.settings(),
  () => chrome.contentSettings.popups.get({ primaryUrl: 'https://a.test/' }), () => chrome.offscreen.hasDocument(),
  () => chrome.downloads.search({}), () => chrome.webNavigation.getAllFrames({ tabId: 1 }),
];
for (const t of tries) { try { const r = t(); if (r && r.catch) r.catch(() => {}); } catch (e) { posted.push({ error: String(e) }); } }
// listeners
chrome.alarms.onAlarm.addListener(() => {});
chrome.tabs.onUpdated.addListener(() => {});
chrome.runtime.onMessage.addListener(() => {});
chrome.runtime.onMessageExternal.addListener(() => {});
chrome.storage.onChanged.addListener(() => {});
chrome.downloads.onCreated.addListener(() => {});
setTimeout(() => { console.log('POSTED' + JSON.stringify(posted)); }, 50);
"#;

#[test]
fn every_call_the_binder_makes_passes_the_host_gate() {
    if !Command::new("node").arg("--version").output().map(|o| o.status.success()).unwrap_or(false) {
        eprintln!("node not found: skipping");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let ext = tempfile::tempdir().unwrap();
    let perms = [
        "storage", "alarms", "contextMenus", "tabs", "notifications", "declarativeNetRequest", "proxy", "privacy", "cookies", "history", "bookmarks", "scripting", "webRequest", "webNavigation", "downloads",
        "management", "sessions", "search", "topSites", "readingList", "browsingData", "contentSettings", "offscreen", "activeTab",
    ];
    fs::write(
        ext.path().join("manifest.json"),
        json!({ "manifest_version": 3, "name": "Gate", "version": "1.0", "permissions": perms, "host_permissions": ["<all_urls>"], "action": {}, "background": { "service_worker": "sw.js" } }).to_string(),
    )
    .unwrap();
    let mut host = ExtensionHost::new(HostConfig::new(data.path()));
    host.add_unpacked(ext.path()).unwrap();
    let id = host.registry.list()[0].id.clone();
    let script = host.page_script(&id, "worker", "worker-1", None, 0).expect("script");
    assert!(script.contains("\"argStyle\":\"full\""), "the binder is the default");

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("context.js"), &script).unwrap();
    fs::write(dir.path().join("driver.js"), DRIVER.replace("ID", &id)).unwrap();
    let out = Command::new("node").arg("driver.js").current_dir(dir.path()).output().expect("run node");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    let line = stdout.lines().find_map(|l| l.strip_prefix("POSTED")).expect("posted calls");
    let posted: Vec<Value> = serde_json::from_str(line).unwrap();
    assert!(posted.len() > 60, "the driver made {} calls", posted.len());
    assert!(!posted.iter().any(|p| p.get("error").is_some()), "a call threw in the page: {:?}", posted.iter().filter(|p| p.get("error").is_some()).collect::<Vec<_>>());

    let ctx = ApiContext::new(ContextKind::Worker, "worker-1", "");
    let gate = ["is not available in this context", "No matching signature", "is not supported in Signet", "permission is required", "context invalidated"];
    let mut checked = 0;
    for (n, p) in posted.iter().enumerate() {
        let method = p["method"].as_str().unwrap_or("");
        let fx = host.call(Call { id: n as u64 + 1, extension_id: id.clone(), context: ctx.clone(), method: json!(method), args: p["args"].clone() }, &Tabs);
        let denied = fx.iter().find_map(|e| match e {
            Effect::Reply { call_id, result: CrxResult::Err(m) } if *call_id == n as u64 + 1 && gate.iter().any(|g| m.contains(g)) => Some(m.clone()),
            _ => None,
        });
        assert!(denied.is_none(), "{method} {} was refused by the gate: {denied:?}", p["args"]);
        checked += 1;
    }
    assert!(checked > 60);
}

// ---------------------------------------------------------------------------------------------------------------------
// The gate per kind of context (package S x the dispatcher)

use signet_extensions::context_kind::PageType;

fn host_with_extension() -> (tempfile::TempDir, tempfile::TempDir, ExtensionHost, String) {
    let data = tempfile::tempdir().unwrap();
    let ext = tempfile::tempdir().unwrap();
    fs::write(
        ext.path().join("manifest.json"),
        json!({ "manifest_version": 3, "name": "Gate", "version": "1.0", "permissions": ["storage", "tabs", "cookies"], "host_permissions": ["<all_urls>"], "background": { "service_worker": "sw.js" } }).to_string(),
    )
    .unwrap();
    let mut host = ExtensionHost::new(HostConfig::new(data.path()));
    host.add_unpacked(ext.path()).unwrap();
    let id = host.registry.list()[0].id.clone();
    (data, ext, host, id)
}

/// The text of the error reply to one call (`None` for a success or a call still pending).
fn error_of(host: &mut ExtensionHost, id: &str, ctx: &ApiContext, method: &str, args: Value) -> Option<String> {
    let fx = host.call(Call { id: 7, extension_id: id.into(), context: ctx.clone(), method: json!(method), args }, &Tabs);
    fx.into_iter().find_map(|e| match e {
        Effect::Reply { call_id: 7, result: CrxResult::Err(m) } => Some(m),
        _ => None,
    })
}

fn unavailable(method: &str) -> Option<String> {
    Some(format!("chrome.{method} is not available in this context."))
}

#[test]
fn a_content_script_keeps_storage_and_loses_tabs_and_cookies() {
    let (_d, _e, mut host, id) = host_with_extension();
    let cs = ApiContext::new(ContextKind::ContentScript, &format!("{id}:content-1"), "https://a.test/");
    assert_eq!(error_of(&mut host, &id, &cs, "tabs.query", json!([{}])), unavailable("tabs.query"));
    assert_eq!(error_of(&mut host, &id, &cs, "cookies.get", json!([{ "url": "https://a.test/", "name": "a" }])), unavailable("cookies.get"));
    assert_eq!(error_of(&mut host, &id, &cs, "scripting.executeScript", json!([{}])), unavailable("scripting.executeScript"));
    assert_eq!(error_of(&mut host, &id, &cs, "storage.local.get", json!(["a"])), None);
    assert_eq!(error_of(&mut host, &id, &cs, "storage.local.set", json!([{ "a": 1 }])), None);
    // Internal calls of other namespaces are not for content scripts either.
    assert!(error_of(&mut host, &id, &cs, "webRequest.__addListener", json!([])).is_some());
}

#[test]
fn user_scripts_and_web_pages_only_keep_their_messaging() {
    let (_d, _e, mut host, id) = host_with_extension();
    for kind in [ContextKind::UserScript, ContextKind::WebPage] {
        let cx = ApiContext::new(kind, &format!("{id}:user-1"), "https://a.test/");
        for m in ["tabs.query", "cookies.get", "storage.local.get"] {
            assert_eq!(error_of(&mut host, &id, &cx, m, json!([{}])), unavailable(m), "{kind:?} {m}");
        }
        assert!(error_of(&mut host, &id, &cx, "__listen", json!(["tabs.onUpdated", 1, null])).is_some(), "{kind:?}");
    }
    let user = ApiContext::new(ContextKind::UserScript, &format!("{id}:user-1"), "https://a.test/");
    let e = error_of(&mut host, &id, &user, "runtime.sendMessage", json!([null, "hi", null]));
    assert!(e.is_none_or(|m| !m.contains("not available in this context")), "a user script may message");
}

#[test]
fn extension_pages_are_gated_by_their_page_type() {
    let (_d, _e, mut host, id) = host_with_extension();
    let page = |t: PageType| {
        let mut cx = ApiContext::new(ContextKind::ExtensionPage, &format!("{id}:page-1"), &format!("chrome-extension://{id}/p.html"));
        cx.page_type = Some(t);
        cx
    };
    for t in [PageType::Tab, PageType::Popup, PageType::Options, PageType::SidePanel] {
        assert_eq!(error_of(&mut host, &id, &page(t), "tabs.query", json!([{}])), None, "{t:?}");
        assert_eq!(error_of(&mut host, &id, &page(t), "storage.local.get", json!(["a"])), None, "{t:?}");
    }
    // An offscreen document only has `runtime` (and the few namespaces Chrome gives it).
    let off = page(PageType::Offscreen);
    assert_eq!(error_of(&mut host, &id, &off, "tabs.query", json!([{}])), unavailable("tabs.query"));
    assert_eq!(error_of(&mut host, &id, &off, "cookies.get", json!([{ "url": "https://a.test/", "name": "a" }])), unavailable("cookies.get"));
    let e = error_of(&mut host, &id, &off, "runtime.sendMessage", json!([null, "hi", null]));
    assert!(e.is_none_or(|m| !m.contains("not available in this context")), "an offscreen document keeps runtime messaging");
}

#[test]
fn file_scheme_access_follows_the_toggle() {
    let (_d, _e, mut host, id) = host_with_extension();
    // Chrome exposes it to extension pages only, not to content scripts.
    let cs = ApiContext::new(ContextKind::Worker, "worker-1", "");
    let ask = |host: &mut ExtensionHost| {
        let fx = host.call(Call { id: 9, extension_id: id.clone(), context: cs.clone(), method: json!("extension.isAllowedFileSchemeAccess"), args: json!([]) }, &Tabs);
        fx.into_iter().find_map(|e| match e {
            Effect::Reply { call_id: 9, result: CrxResult::Ok(v) } => Some(v),
            Effect::Reply { call_id: 9, result: CrxResult::Err(m) } => panic!("{m}"),
            _ => None,
        })
    };
    signet_extensions::isolation::set_file_scheme_allowed(&id, false);
    assert_eq!(ask(&mut host), Some(Some(json!(false))));
    signet_extensions::isolation::set_file_scheme_allowed(&id, true);
    assert_eq!(ask(&mut host), Some(Some(json!(true))));
    signet_extensions::isolation::set_file_scheme_allowed(&id, false);
}

#[test]
fn javascript_urls_get_chromes_text_from_every_tab_entry_point() {
    let (_d, _e, mut host, id) = host_with_extension();
    let worker = ApiContext::new(ContextKind::Worker, "worker-1", "");
    for (m, a) in [("tabs.create", json!([{ "url": "javascript:alert(1)" }])), ("tabs.update", json!([1, { "url": "JavaScript:alert(1)" }])), ("windows.create", json!([{ "url": ["https://a.test/", "javascript:1"] }]))] {
        assert_eq!(error_of(&mut host, &id, &worker, m, a), Some(signet_extensions::isolation::JAVASCRIPT_URL_ERROR.to_string()), "{m}");
    }
    assert_ne!(error_of(&mut host, &id, &worker, "tabs.create", json!([{ "url": "https://a.test/" }])).as_deref(), Some(signet_extensions::isolation::JAVASCRIPT_URL_ERROR));
}

const CONTENT_DRIVER: &str = r#"
const posted = [];
globalThis.location = { href: 'https://a.test/', origin: 'https://a.test' };
globalThis.__signetPost = (channel, json) => {
  const msg = JSON.parse(json);
  posted.push({ method: msg.method, args: msg.args });
  setTimeout(() => globalThis.__signetCrxDispatch('signet-crx-reply', JSON.stringify({ id: msg.id, result: { ok: true } })), 0);
};
require('./context.js');
const chrome = globalThis.__signetContent['ID'];
const tries = [
  () => chrome.storage.local.get('a'), () => chrome.storage.local.set({ a: 1 }), () => chrome.storage.sync.get(null),
  () => chrome.runtime.sendMessage('hi'), () => chrome.runtime.connect({ name: 'p' }).postMessage(1),
];
for (const t of tries) { try { const r = t(); if (r && r.catch) r.catch(() => {}); } catch (e) { posted.push({ error: String(e) }); } }
chrome.storage.onChanged.addListener(() => {});
chrome.runtime.onMessage.addListener(() => {});
setTimeout(() => { console.log('POSTED' + JSON.stringify({ posted, ns: Object.keys(chrome).sort(), tabs: typeof chrome.tabs, cookies: typeof chrome.cookies })); }, 50);
"#;

#[test]
fn what_the_content_script_binder_posts_passes_the_content_gate() {
    if !Command::new("node").arg("--version").output().map(|o| o.status.success()).unwrap_or(false) {
        eprintln!("node not found: skipping");
        return;
    }
    let (_d, _e, mut host, id) = host_with_extension();
    let script = host.page_script(&id, "content", &format!("{id}:content-1"), Some(1), 0).expect("script");
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("context.js"), &script).unwrap();
    fs::write(dir.path().join("driver.js"), CONTENT_DRIVER.replace("ID", &id)).unwrap();
    let out = Command::new("node").arg("driver.js").current_dir(dir.path()).output().expect("run node");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    let line = stdout.lines().find_map(|l| l.strip_prefix("POSTED")).expect("posted calls");
    let all: Value = serde_json::from_str(line).unwrap();
    // The binder itself does not build tabs or cookies for a content script.
    assert_eq!((all["tabs"].as_str(), all["cookies"].as_str()), (Some("undefined"), Some("undefined")), "{}", all["ns"]);
    let posted = all["posted"].as_array().cloned().unwrap_or_default();
    assert!(posted.len() >= 4, "{posted:?}");
    assert!(!posted.iter().any(|p| p.get("error").is_some()), "{posted:?}");
    let cs = ApiContext::new(ContextKind::ContentScript, &format!("{id}:content-1"), "https://a.test/");
    for (n, p) in posted.iter().enumerate() {
        let method = p["method"].as_str().unwrap_or("");
        let e = error_of(&mut host, &id, &cs, method, p["args"].clone());
        assert!(e.is_none_or(|m| !m.contains("is not available in this context") && !m.contains("No matching signature")), "{method} #{n} was refused for a content script");
    }
}
