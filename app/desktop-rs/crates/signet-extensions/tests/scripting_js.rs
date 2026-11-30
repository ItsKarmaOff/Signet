//! Runs the injection programs of `scripting::build_js` in Node (skipped when `node` is missing) against a fake page.

use serde_json::json;
use signet_extensions::scripting::{build_js, Body, ExecSpec, ExecWorld, Source};
use std::fs;
use std::process::Command;

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn node_available() -> bool {
    Command::new("node").arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

fn spec(world: ExecWorld, body: Body) -> ExecSpec {
    ExecSpec { world, body, immediate: true, documents: None }
}

#[test]
fn injection_programs_report_their_results() {
    if !node_available() {
        eprintln!("node not found: skipping");
        return;
    }
    let func = |src: &str, args: Vec<serde_json::Value>| spec(ExecWorld::Isolated, Body::Func { source: src.into(), args });
    let files = |world, code: &str| spec(world, Body::Files(vec![Source { name: Some("f.js".into()), code: code.into() }]));
    let mut other_doc = func("() => 1", vec![]);
    other_doc.documents = Some(vec!["NOT-THIS-DOC".into()]);
    let cases = vec![
        ("sync", build_js(&func("(a, b) => a + b", vec![json!(2), json!(3)]), ID, "t1")),
        ("async", build_js(&func("async () => ({ ok: [1, 2] })", vec![]), ID, "t2")),
        ("undef", build_js(&func("() => {}", vec![]), ID, "t3")),
        ("throws", build_js(&func("() => { throw new Error('nope') }", vec![]), ID, "t4")),
        ("rejects", build_js(&func("() => Promise.reject(new Error('later'))", vec![]), ID, "t5")),
        ("chrome", build_js(&func("() => chrome.tag", vec![]), ID, "t6")),
        ("isofiles", build_js(&files(ExecWorld::Isolated, "var local = 1;"), ID, "t7")),
        ("mainfiles", build_js(&files(ExecWorld::Main, "var shared = 7;"), ID, "t8")),
        ("mainthrow", build_js(&files(ExecWorld::Main, "throw new Error('file boom');"), ID, "t9")),
        ("userfiles", build_js(&files(ExecWorld::UserScript, "if (typeof chrome !== 'undefined') throw new Error('has chrome');"), ID, "t10")),
        ("skip", build_js(&other_doc, ID, "t11")),
    ];
    let dir = tempfile::tempdir().unwrap();
    let programs: Vec<serde_json::Value> = cases.iter().map(|(n, js)| json!({ "name": n, "js": js })).collect();
    fs::write(dir.path().join("cases.json"), serde_json::to_string(&programs).unwrap()).unwrap();
    fs::write(
        dir.path().join("driver.js"),
        format!(
            r#"
const vm = require('vm');
const assert = require('assert');
const cases = require('./cases.json');
const posts = [];
const listeners = [];
const box = {{
  console,
  crypto: require('crypto').webcrypto,
  document: {{ readyState: 'complete', addEventListener() {{}} }},
  __signetPost: (channel, json) => posts.push([channel, JSON.parse(json)]),
  addEventListener: (t, f) => listeners.push([t, f]),
  removeEventListener: (t, f) => {{ const i = listeners.findIndex((l) => l[1] === f); if (i >= 0) listeners.splice(i, 1); }},
  __signetContent: {{ '{ID}': {{ tag: 'iso' }} }},
}};
box.globalThis = box;
const ctx = vm.createContext(box);
const by = (token) => posts.filter((p) => p[1].token === token).map((p) => p[1]);
(async () => {{
  for (const c of cases) {{
    try {{ vm.runInContext(c.js, ctx); }} catch (e) {{
      // An uncaught error of a global-scope file reaches the page as an error event.
      for (const [t, f] of listeners.slice()) if (t === 'error') f({{ error: e, message: e.message }});
    }}
  }}
  await new Promise((r) => setTimeout(r, 20));
  assert.ok(posts.every((p) => p[0] === 'signet-crx-script'));
  const doc = by('t1')[0].documentId;
  assert.ok(/^[0-9A-F]{{32}}$/.test(doc), 'document id ' + doc);
  assert.deepStrictEqual(by('t1'), [{{ token: 't1', documentId: doc, result: 5 }}]);
  assert.deepStrictEqual(by('t2'), [{{ token: 't2', documentId: doc, result: {{ ok: [1, 2] }} }}]);
  assert.deepStrictEqual(by('t3'), [{{ token: 't3', documentId: doc }}]);
  assert.deepStrictEqual(by('t4'), [{{ token: 't4', documentId: doc, error: {{ message: 'nope' }} }}]);
  assert.deepStrictEqual(by('t5'), [{{ token: 't5', documentId: doc, error: {{ message: 'later' }} }}]);
  assert.deepStrictEqual(by('t6'), [{{ token: 't6', documentId: doc, result: 'iso' }}], 'isolated world sees the content chrome');
  assert.deepStrictEqual(by('t7'), [{{ token: 't7', documentId: doc, result: null }}]);
  assert.strictEqual(box.local, undefined, 'isolated files keep their variables private');
  assert.deepStrictEqual(by('t8'), [{{ token: 't8', documentId: doc, result: null }}]);
  assert.strictEqual(box.shared, 7, 'main world files declare page globals');
  assert.deepStrictEqual(by('t9'), [{{ token: 't9', documentId: doc, error: {{ message: 'file boom' }} }}]);
  assert.deepStrictEqual(by('t10'), [{{ token: 't10', documentId: doc, result: null }}], 'user script world has no chrome');
  assert.deepStrictEqual(by('t11'), [{{ token: 't11', skip: true }}]);
  assert.strictEqual(listeners.length, 0, 'no error listener is left behind');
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
