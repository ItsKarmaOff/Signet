//! The schema-driven binder: its Node tests (tests/js/*.test.js), the assembled script through the real entry point, and the
//! freshness of the generated schema. Each part is skipped when `node` or `python3` is missing.

use serde_json::json;
use signet_extensions::host::{ExtensionHost, HostConfig};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn available(tool: &str) -> bool {
    Command::new(tool).arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn the_binder_node_tests_pass() {
    if !available("node") {
        eprintln!("node not found: skipping");
        return;
    }
    let out = Command::new("node").arg("--test").arg("tests/js/").current_dir(crate_dir()).output().expect("run node --test");
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{text}");
    assert!(text.contains("# fail 0") || text.contains("fail 0"), "{text}");
}

#[test]
fn the_generated_schema_and_status_files_are_up_to_date() {
    if !available("python3") {
        eprintln!("python3 not found: skipping");
        return;
    }
    for flag in ["--check", "--lint-status"] {
        let out = Command::new("python3").arg("-I").arg("tools/gen_api_schema.py").arg(flag).current_dir(crate_dir()).output().expect("run generator");
        assert!(out.status.success(), "gen_api_schema.py {flag}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
}

/// The whole assembled script (config, bridge, installer, binder, custom bindings, entry point) with the flag on.
#[test]
fn the_entry_point_builds_chrome_with_the_binder() {
    if !available("node") {
        eprintln!("node not found: skipping");
        return;
    }
    let data = tempfile::tempdir().unwrap();
    let ext = tempfile::tempdir().unwrap();
    fs::create_dir_all(ext.path().join("_locales/en")).unwrap();
    fs::write(ext.path().join("_locales/en/messages.json"), r#"{ "Hello": { "message": "Hello $WHO$ $1", "placeholders": { "who": { "content": "world" } } } }"#).unwrap();
    fs::write(
        ext.path().join("manifest.json"),
        json!({ "manifest_version": 3, "name": "Smoke", "version": "1.0", "default_locale": "en", "permissions": ["storage", "alarms", "contextMenus", "tabs"], "action": {}, "background": { "service_worker": "sw.js" } }).to_string(),
    )
    .unwrap();
    let mut host = ExtensionHost::new(HostConfig::new(data.path()));
    host.add_unpacked(ext.path()).unwrap();
    let id = host.registry.list()[0].id.clone();
    // The same config as ExtensionHost::page_script builds, without its catalog (the binder reads the schema).
    let raw: serde_json::Value = serde_json::from_str(&fs::read_to_string(ext.path().join("manifest.json")).unwrap()).unwrap();
    let config = json!({
        "id": id,
        "manifest": raw,
        "messages": { "locale": "en", "messages": { "hello": { "message": "Hello $WHO$ $1", "placeholders": { "who": { "content": "world" } } } } },
        "implemented": host.implemented_methods(),
        "plan": signet_extensions::shared::install_plan(),
        "context": { "kind": "page", "id": "page-1", "tabId": null, "frameId": 0 },
    });
    let script = signet_extensions::assets::binder_context_script(&config);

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
  assert.strictEqual(chrome, browser);
  assert.strictEqual(chrome.runtime.id, '{id}');
  assert.strictEqual(chrome.runtime.getURL('/a.html'), 'chrome-extension://{id}/a.html');
  assert.strictEqual(chrome.runtime.OnInstalledReason.INSTALL, 'install');
  assert.deepStrictEqual(await chrome.storage.local.get('a'), {{ a: 1 }});
  await new Promise((resolve) => chrome.alarms.create('x', {{ delayInMinutes: 1 }}, () => {{
    assert.strictEqual(chrome.runtime.lastError.message, 'boom');
    resolve();
  }}));
  assert.strictEqual(chrome.runtime.lastError, undefined);
  assert.strictEqual(chrome.i18n.getMessage('hello', 'there'), 'Hello world there');
  assert.throws(() => chrome.tabs.get('x'), /Error in invocation of tabs\.get\(integer tabId, optional function callback\)/);
  assert.strictEqual(chrome.proxy, undefined, 'no proxy permission, no proxy namespace');
  assert.strictEqual(chrome.dns, undefined, 'ChromeOS and dev namespaces are absent');
  assert.strictEqual(globalThis.__signetApiSchema, undefined, 'the schema global is removed after the install');
  let got;
  chrome.storage.onChanged.addListener((c, area) => (got = [c, area]));
  globalThis.__signetCrxDispatch('signet-crx-event', JSON.stringify({{ name: 'storage.onChanged', args: [{{ k: {{ newValue: 1 }} }}, 'local'] }}));
  assert.deepStrictEqual(got, [{{ k: {{ newValue: 1 }} }}, 'local']);
  chrome.runtime.onMessage.addListener((m, s, send) => {{ send({{ echo: m }}); return true; }});
  globalThis.__signetCrxDispatch('signet-crx-ctx', JSON.stringify({{ name: 'runtime.onMessage', args: ['hi', {{}}, 7] }}));
  await new Promise((r) => setTimeout(r, 5));
  assert.ok(posted.includes('runtime.__reply'));
  assert.ok(posted.includes('__installed'), 'reports its installation');
  assert.ok(posted.includes('runtime.__openContext'));
  // a method the host does not implement fails with the one uniform text
  await assert.rejects(chrome.tabs.group({{ tabIds: [1] }}), /chrome\.tabs\.group is not supported in Signet\./);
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
