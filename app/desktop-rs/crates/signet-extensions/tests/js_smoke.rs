//! Runs the page-side scripts in Node against a fake bridge (skipped when `node` is not installed).

use serde_json::json;
use signet_extensions::host::{ExtensionHost, HostConfig};
use std::fs;
use std::process::Command;

fn node_available() -> bool {
    Command::new("node").arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

#[test]
fn the_context_script_builds_a_working_chrome_object() {
    if !node_available() {
        eprintln!("node not found: skipping");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let ext = tempfile::tempdir().unwrap();
    fs::create_dir_all(ext.path().join("_locales/en")).unwrap();
    fs::write(ext.path().join("_locales/en/messages.json"), r#"{ "Hello": { "message": "Hello $WHO$ $1", "placeholders": { "who": { "content": "world" } } } }"#).unwrap();
    fs::write(
        ext.path().join("manifest.json"),
        json!({ "manifest_version": 3, "name": "Smoke", "version": "1.0", "default_locale": "en", "permissions": ["storage", "alarms", "contextMenus", "tabs", "gcm"], "action": {}, "background": { "service_worker": "sw.js" } }).to_string(),
    )
    .unwrap();
    // This test covers the old installer (SIGNET_API_BINDER=0); the binder has its own tests.
    let mut cfg = HostConfig::new(data.path());
    cfg.api_binder = false;
    let mut host = ExtensionHost::new(cfg);
    host.add_unpacked(ext.path()).unwrap();
    let id = host.registry.list()[0].id.clone();
    let script = host.page_script(&id, "page", "page-1", None, 0).expect("script");
    assert!(host.implemented_methods().iter().any(|m| m == "storage.local.get"));

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("context.js"), &script).unwrap();
    fs::write(
        dir.path().join("driver.js"),
        format!(
            r#"
const posted = [];
globalThis.location = {{ href: 'chrome-extension://{id}/popup.html', origin: 'chrome-extension://{id}' }};
globalThis.__signetPost = (channel, json) => {{
  const msg = JSON.parse(json);
  posted.push(msg.method);
  let result = {{ ok: true }};
  if (msg.method === 'storage.local.get') result = {{ ok: true, value: {{ a: 1 }} }};
  if (msg.method === 'alarms.create') result = {{ ok: false, error: 'boom' }};
  setTimeout(() => globalThis.__signetCrxDispatch('signet-crx-reply', JSON.stringify({{ id: msg.id, result }})), 0);
}};
require('./context.js');
const assert = require('assert');
(async () => {{
  assert.strictEqual(chrome, browser, 'browser is chrome');
  assert.strictEqual(chrome.runtime.id, '{id}');
  assert.strictEqual(chrome.runtime.getURL('/a.html'), 'chrome-extension://{id}/a.html');
  assert.strictEqual(chrome.runtime.getManifest().name, 'Smoke');
  assert.deepStrictEqual(await chrome.storage.local.get('a'), {{ a: 1 }});
  // callback style + lastError
  await new Promise((resolve) => chrome.alarms.create('x', {{ delayInMinutes: 1 }}, () => {{
    assert.strictEqual(chrome.runtime.lastError.message, 'boom');
    resolve();
  }}));
  assert.strictEqual(chrome.runtime.lastError, undefined);
  assert.strictEqual(chrome.i18n.getMessage('hello', 'there'), 'Hello world there');
  // safety net: not implemented members reject, events exist
  await assert.rejects(chrome.gcm.register(['x']), /chrome\.gcm\.register is not supported in Signet/);
  assert.strictEqual(typeof chrome.tabs.onUpdated.addListener, 'function');
  assert.strictEqual(chrome.proxy, undefined, 'no proxy permission, no proxy namespace');
  assert.ok(Object.isFrozen(chrome));
  // events pushed by the host reach listeners
  let got;
  chrome.storage.onChanged.addListener((c, area) => (got = [c, area]));
  globalThis.__signetCrxDispatch('signet-crx-event', JSON.stringify({{ name: 'storage.onChanged', args: [{{ k: {{ newValue: 1 }} }}, 'local'] }}));
  assert.deepStrictEqual(got, [{{ k: {{ newValue: 1 }} }}, 'local']);
  // events of namespaces Signet only stubs as methods are still delivered (tabs, alarms...)
  let upd, alarm;
  chrome.tabs.onUpdated.addListener((id, change, tab) => (upd = [id, change, tab]));
  chrome.alarms.onAlarm.addListener((a) => (alarm = a));
  globalThis.__signetCrxDispatch('signet-crx-event', JSON.stringify({{ name: 'tabs.onUpdated', args: [5, {{ url: 'https://x.test/' }}, {{ id: 5 }}] }}));
  globalThis.__signetCrxDispatch('signet-crx-event', JSON.stringify({{ name: 'alarms.onAlarm', args: [{{ name: 'a1' }}] }}));
  assert.deepStrictEqual(upd, [5, {{ url: 'https://x.test/' }}, {{ id: 5 }}]);
  assert.deepStrictEqual(alarm, {{ name: 'a1' }});
  // runtime messaging: a listener answers through sendResponse
  chrome.runtime.onMessage.addListener((m, s, send) => {{ send({{ echo: m }}); return true; }});
  globalThis.__signetCrxDispatch('signet-crx-ctx', JSON.stringify({{ name: 'runtime.onMessage', args: ['hi', {{}}, 7] }}));
  await new Promise((r) => setTimeout(r, 5));
  assert.ok(posted.includes('runtime.__reply'));
  assert.ok(posted.includes('__installed'), 'reports its installation');
  assert.ok(posted.includes('runtime.__openContext'));
  console.log('JS OK');
}})().catch((e) => {{ console.error(e); process.exit(1); }});
"#
        ),
    )
    .unwrap();
    let out = Command::new("node").arg("driver.js").current_dir(dir.path()).output().expect("run node");
    assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("JS OK"));
}

/// Chromium installs its own `chrome.webstorePrivate` after the page script ran: Signet's must keep winning, and every
/// method must work both with a callback and as a Promise (the store pages use both).
#[test]
fn the_store_script_wins_over_the_native_web_store_api() {
    if !node_available() {
        eprintln!("node not found: skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("store.js"), signet_extensions::assets::webstore_script()).unwrap();
    fs::write(
        dir.path().join("driver.js"),
        r#"
const posted = [];
globalThis.document = { addEventListener() {} };
globalThis.addEventListener = () => {};
globalThis.__signetCrx = {
  call: (method) => { posted.push(method); return Promise.resolve({ ok: true, value: method.endsWith('getExtensionStatus') ? 'installable' : '' }); }
};
globalThis.chrome = {};
require('./store.js');
const assert = require('assert');
(async () => {
  // Chromium's bindings arrive later and assign or define the native object.
  chrome.webstorePrivate = { beginInstallWithManifest3() { throw new Error('native'); } };
  try { Object.defineProperty(chrome, 'webstorePrivate', { value: { native: true } }); } catch (e) {}
  await new Promise((r) => setTimeout(r, 60));
  assert.ok(!chrome.webstorePrivate.native, 'ours wins');
  assert.strictEqual(await chrome.webstorePrivate.getExtensionStatus('abc'), 'installable');
  await new Promise((r) => chrome.webstorePrivate.getExtensionStatus('abc', '{}', (s) => { assert.strictEqual(s, 'installable'); r(); }));
  assert.strictEqual(await chrome.webstorePrivate.getBrowserLogin(), '');
  assert.ok(posted.includes('webstorePrivate.getExtensionStatus'));
  console.log('JS OK');
  process.exit(0);
})().catch((e) => { console.error(e); process.exit(1); });
"#,
    )
    .unwrap();
    let out = Command::new("node").arg("driver.js").current_dir(dir.path()).output().expect("run node");
    assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("JS OK"));
}

/// What a store page does after "Add to Chrome": the install promise resolves, the install events and
/// `management.onInstalled` fire, and `management.getAll/get` answer with the real installed set (so the page switches
/// to "Remove from Chrome"). Unknown methods must settle too, never hang.
#[test]
fn the_store_script_resolves_installs_and_answers_management() {
    if !node_available() {
        eprintln!("node not found: skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("store.js"), signet_extensions::assets::webstore_script()).unwrap();
    fs::write(
        dir.path().join("driver.js"),
        r#"
const installed = new Map();
const posted = [];
globalThis.document = { addEventListener() {} };
globalThis.addEventListener = () => {};
globalThis.__signetCrx = {
  call: (method, args) => {
    posted.push(method);
    const ok = (value) => Promise.resolve(value === undefined ? { ok: true } : { ok: true, value });
    switch (method) {
      case 'webstorePrivate.completeInstall': installed.set(args[0], { id: args[0], name: 'N', enabled: true }); return ok();
      case 'management.getAll': return ok([...installed.values()]);
      case 'management.get': return installed.has(args[0]) ? ok(installed.get(args[0])) : Promise.resolve({ ok: false, error: 'Failed to find extension.' });
      case 'management.uninstall': installed.delete(args[0]); return ok();
      case 'webstorePrivate.getExtensionStatus': return ok(installed.has(args[0]) ? 'enabled' : 'installable');
      default: return ok();
    }
  }
};
globalThis.chrome = { runtime: {} };
require('./store.js');
const assert = require('assert');
(async () => {
  const ws = chrome.webstorePrivate, mg = chrome.management;
  const id = 'a'.repeat(32);
  const events = [];
  ws.onInstallStageChanged.addListener((s) => events.push('stage:' + s));
  ws.onDownloadProgress.addListener((i, p) => events.push('progress:' + p));
  mg.onInstalled.addListener((info) => events.push('installed:' + info.id));
  mg.onUninstalled.addListener((i) => events.push('uninstalled:' + i));

  assert.deepStrictEqual(await mg.getAll(), []);
  assert.strictEqual(await ws.getExtensionStatus(id), 'installable');

  // Promise form of completeInstall resolves (with nothing), and so does the callback form.
  assert.strictEqual(await ws.completeInstall(id), undefined);
  assert.ok(events.includes('stage:installing') && events.includes('progress:1') && events.includes('installed:' + id), events.join());
  await new Promise((r) => ws.completeInstall(id, function () { assert.strictEqual(arguments.length, 0); r(); }));

  assert.strictEqual(await ws.getExtensionStatus(id), 'enabled');
  assert.deepStrictEqual((await mg.getAll()).map((e) => e.id), [id]);
  assert.strictEqual((await mg.get(id)).id, id);
  await new Promise((r) => mg.getAll((list) => { assert.strictEqual(list.length, 1); r(); }));

  // A missing extension: rejected promise, or lastError in the callback.
  await assert.rejects(mg.get('b'.repeat(32)), /Failed to find/);
  await new Promise((r) => mg.get('b'.repeat(32), (v) => { assert.strictEqual(v, undefined); assert.match(chrome.runtime.lastError.message, /Failed to find/); r(); }));
  assert.strictEqual(chrome.runtime.lastError, undefined);

  // Unknown methods and events settle.
  assert.strictEqual(await ws.requestExtension('x'), undefined);
  await new Promise((r) => mg.launchApp(id, () => r()));
  assert.strictEqual(typeof ws.onSomethingNew.addListener, 'function');

  await mg.uninstall(id, { showConfirmDialog: true });
  assert.ok(events.includes('uninstalled:' + id));
  assert.deepStrictEqual(await mg.getAll(), []);
  assert.ok(posted.includes('management.uninstall'));
  console.log('JS OK');
  process.exit(0);
})().catch((e) => { console.error(e); process.exit(1); });
"#,
    )
    .unwrap();
    let out = Command::new("node").arg("driver.js").current_dir(dir.path()).output().expect("run node");
    assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("JS OK"));
}
