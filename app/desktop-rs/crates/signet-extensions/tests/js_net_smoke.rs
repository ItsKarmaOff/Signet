//! Runs the webRequest, webNavigation and downloads page script in Node (skipped when `node` is not installed).

use serde_json::json;
use signet_extensions::host::{ExtensionHost, HostConfig};
use std::fs;
use std::process::Command;

#[test]
fn net_events_register_with_the_host_and_answer_blocking_requests() {
    run(false);
}

#[test]
fn the_binder_wires_the_net_events_the_same_way() {
    run(true);
}

fn run(binder: bool) {
    if !Command::new("node").arg("--version").output().map(|o| o.status.success()).unwrap_or(false) {
        eprintln!("node not found: skipping");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let ext = tempfile::tempdir().unwrap();
    fs::write(
        ext.path().join("manifest.json"),
        json!({ "manifest_version": 2, "name": "Net", "version": "1.0", "permissions": ["webRequest", "webRequestBlocking", "webNavigation", "downloads", "<all_urls>"], "background": { "scripts": ["bg.js"] } }).to_string(),
    )
    .unwrap();
    let mut cfg = HostConfig::new(data.path());
    cfg.api_binder = binder;
    let mut host = ExtensionHost::new(cfg);
    host.add_unpacked(ext.path()).unwrap();
    let id = host.registry.list()[0].id.clone();
    let script = host.page_script(&id, "worker", "worker-1", None, 0).expect("script");
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("context.js"), &script).unwrap();
    fs::write(
        dir.path().join("driver.js"),
        format!(
            r#"
const posted = [];
globalThis.location = {{ href: 'chrome-extension://{id}/bg.html', origin: 'chrome-extension://{id}' }};
globalThis.__signetPost = (channel, json) => {{
  const msg = JSON.parse(json);
  posted.push(msg);
  setTimeout(() => globalThis.__signetCrxDispatch('signet-crx-reply', JSON.stringify({{ id: msg.id, result: {{ ok: true }} }})), 0);
}};
require('./context.js');
const assert = require('assert');
const dispatch = (name, args) => globalThis.__signetCrxDispatch('signet-crx-event', JSON.stringify({{ name, args }}));
const calls = (m) => posted.filter((p) => p.method === m);
(async () => {{
  const wr = chrome.webRequest;
  assert.strictEqual(typeof wr.onBeforeRequest.addListener, 'function');
  assert.strictEqual(wr.MAX_HANDLER_BEHAVIOR_CHANGED_CALLS_PER_10_MINUTES, 20);
  // synchronous validation like Chrome
  assert.throws(() => wr.onBeforeRequest.addListener(() => {{}}), /No matching signature/);
  assert.throws(() => wr.onBeforeRequest.addListener(() => {{}}, {{}}), /Property 'urls'/);
  assert.throws(() => wr.onBeforeRequest.addListener(() => {{}}, {{ urls: ['nope'] }}), /Invalid url pattern 'nope'/);
  assert.throws(() => wr.onSendHeaders.addListener(() => {{}}, {{ urls: ['<all_urls>'] }}, ['blocking']), /Value must be one of/);
  // a blocking listener registers, gets the event, and its answer goes back with the key
  const fn = (d) => (d.url.includes('ads') ? {{ cancel: true }} : undefined);
  wr.onBeforeRequest.addListener(fn, {{ urls: ['<all_urls>'] }}, ['blocking']);
  assert.ok(wr.onBeforeRequest.hasListener(fn) && wr.onBeforeRequest.hasListeners());
  const add = calls('webRequest.__addListener')[0];
  assert.strictEqual(add.args[0].event, 'webRequest.onBeforeRequest');
  assert.deepStrictEqual(add.args[0].extraInfoSpec, ['blocking']);
  dispatch('webRequest.onBeforeRequest', [add.args[0].id, {{ url: 'https://ads.test/x' }}, 'key-1']);
  const resp = calls('webRequest.__blockingResponse')[0];
  assert.deepStrictEqual(resp.args, ['key-1', add.args[0].id, {{ cancel: true }}]);
  // request bodies come back as ArrayBuffers
  let seen;
  wr.onBeforeRequest.addListener((d) => {{ seen = d; }}, {{ urls: ['<all_urls>'] }}, ['requestBody']);
  const second = calls('webRequest.__addListener')[1].args[0].id;
  dispatch('webRequest.onBeforeRequest', [second, {{ requestBody: {{ raw: [{{ bytes: {{ __b64: 'AQI=' }} }}] }} }}]);
  assert.deepStrictEqual(Array.from(new Uint8Array(seen.requestBody.raw[0].bytes)), [1, 2]);
  wr.onBeforeRequest.removeListener(fn);
  assert.strictEqual(calls('webRequest.__removeListener').length, 1);
  // webNavigation
  chrome.webNavigation.onCommitted.addListener(() => {{}}, {{ url: [{{ hostEquals: 'a.test' }}] }});
  assert.strictEqual(calls('webNavigation.__addListener')[0].args[0].filter.url[0].hostEquals, 'a.test');
  assert.strictEqual(typeof chrome.webNavigation.getAllFrames, 'function');
  assert.throws(() => chrome.webNavigation.onCommitted.addListener(() => {{}}, 5), /No matching signature/);
  // downloads: suggest is called once, with the answer of the listener
  chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {{ suggest({{ filename: 'x/' + item.id + '.bin' }}); }});
  assert.deepStrictEqual(calls('downloads.__filenameListener')[0].args, [1]);
  dispatch('downloads.onDeterminingFilename', [4, {{ id: 4 }}]);
  assert.deepStrictEqual(calls('downloads.__suggest')[0].args, [4, {{ filename: 'x/4.bin' }}]);
  assert.throws(() => chrome.downloads.onDeterminingFilename.addListener(() => {{}}), /at most one onDeterminingFilename/);
  // nothing of these namespaces is left to the safety net
  assert.strictEqual(typeof chrome.downloads.search, 'function');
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
