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
