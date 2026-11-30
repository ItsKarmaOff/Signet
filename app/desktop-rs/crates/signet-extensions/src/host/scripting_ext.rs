//! `chrome.scripting` and `chrome.userScripts` calls of the host, and the dynamic content scripts it injects.
//! A child module of `host` so it can reach the host's private state.

use super::*;
use crate::contentscripts::FrameContext;
use crate::scripting::{self, FrameResult, ScriptJob, ScriptOp};

enum ScriptOpKind {
    Exec(scripting::ExecSpec),
    Insert(String, String),
    Remove(String),
}

impl ExtensionHost {
    pub(super) fn register_scripting_methods(&mut self) {
        for m in ["executeScript", "insertCSS", "removeCSS", "registerContentScripts", "getRegisteredContentScripts", "updateContentScripts", "unregisterContentScripts"] {
            self.table.register(&["scripting"], &format!("scripting.{m}"));
        }
        for m in ["register", "getScripts", "update", "unregister", "configureWorld", "getWorldConfigurations", "resetWorldConfiguration", "execute"] {
            self.table.register(&["userScripts"], &format!("userScripts.{m}"));
        }
    }

    /// Queues a job for the app. `None` is returned when it was queued (the answer comes with `script_finished`).
    fn queue_script_job(&mut self, call_id: u64, ext: &str, access: &Access, tabs: &dyn TabHost, parsed: ApiResult<(scripting::Target, ScriptOpKind)>, fx: &mut Vec<Effect>) -> Option<CrxResult> {
        let (target, kind) = match parsed {
            Ok(p) => p,
            Err(e) => return Some(CrxResult::err(e.0)),
        };
        if tabs.tab(target.tab_id).is_none() {
            return Some(CrxResult::err(format!("No tab with id: {}.", target.tab_id)));
        }
        let (op, exec) = match kind {
            ScriptOpKind::Exec(spec) => (ScriptOp::Execute { spec, token: self.scripts.token(ext) }, true),
            ScriptOpKind::Insert(css, key) => (ScriptOp::InsertCss { css, key }, false),
            ScriptOpKind::Remove(key) => (ScriptOp::RemoveCss { key }, false),
        };
        self.script_calls.insert(call_id, exec);
        fx.push(Effect::Scripting { call_id, job: Box::new(ScriptJob { tab_id: target.tab_id, extension_id: ext.to_string(), access: access.clone(), frames: target.frames, op }) });
        None
    }

    /// `scripting.*` and `userScripts.*`. Calls that touch pages answer later through `script_finished`.
    pub(super) fn scripting_call(&mut self, call: &Call, method: &str, args: &[Value], manifest: &Value, tabs: &dyn TabHost, fx: &mut Vec<Effect>) -> Option<CrxResult> {
        let ext = call.extension_id.as_str();
        let a = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
        let Some(dir) = self.registry.get(ext).map(|i| i.dir.clone()) else { return Some(CrxResult::err("Extension is not loaded.")) };
        let access = self.access_of(ext, manifest);
        let name = method.split_once('.').map(|(_, n)| n).unwrap_or("");
        let id = call.id;
        Some(match name {
            "executeScript" => return self.queue_script_job(id, ext, &access, tabs, scripting::parse_execute(&dir, ext, &a(0)).map(|(t, s)| (t, ScriptOpKind::Exec(s))), fx),
            "execute" => return self.queue_script_job(id, ext, &access, tabs, crate::userscripts::parse_execute(&dir, ext, &a(0)).map(|(t, s)| (t, ScriptOpKind::Exec(s))), fx),
            "insertCSS" => return self.queue_script_job(id, ext, &access, tabs, scripting::parse_css(&dir, ext, &a(0)).map(|(t, css, key)| (t, ScriptOpKind::Insert(css, key))), fx),
            "removeCSS" => return self.queue_script_job(id, ext, &access, tabs, scripting::parse_css(&dir, ext, &a(0)).map(|(t, _, key)| (t, ScriptOpKind::Remove(key))), fx),
            "registerContentScripts" => finish(self.scripts.register(ext, &dir, &a(0)).map(|_| Value::Null)),
            "updateContentScripts" => finish(self.scripts.update(ext, &dir, &a(0)).map(|_| Value::Null)),
            "unregisterContentScripts" => finish(self.scripts.unregister(ext, &a(0)).map(|_| Value::Null)),
            "getRegisteredContentScripts" => finish(self.scripts.list(ext, &a(0))),
            "register" => finish(self.scripts.entry(ext).user.register(&dir, ext, &a(0)).map(|_| Value::Null)),
            "update" => finish(self.scripts.entry(ext).user.update(&dir, ext, &a(0)).map(|_| Value::Null)),
            "unregister" => finish(self.scripts.entry(ext).user.unregister(&a(0)).map(|_| Value::Null)),
            "getScripts" => finish(self.scripts.get(ext).map(|e| e.user.list(&a(0))).unwrap_or_else(|| Ok(json!([])))),
            "configureWorld" => finish(self.scripts.entry(ext).user.configure_world(&a(0)).map(|_| Value::Null)),
            "getWorldConfigurations" => ok_val(self.scripts.get(ext).map(|e| e.user.world_configurations()).unwrap_or_else(|| json!([]))),
            "resetWorldConfiguration" => finish(self.scripts.entry(ext).user.reset_world(&a(0)).map(|_| Value::Null)),
            _ => CrxResult::err(format!("Unknown Extension API - {method}")),
        })
    }

    /// The answer to an `Effect::Scripting`: what each frame reported, or why the job failed.
    pub fn script_finished(&mut self, call_id: u64, outcome: Result<Vec<FrameResult>, String>) -> Vec<Effect> {
        let Some(exec) = self.script_calls.remove(&call_id) else { return vec![] };
        let result = match outcome {
            Err(e) => CrxResult::err(e),
            Ok(r) if exec => CrxResult::ok(scripting::results_json(&r)),
            Ok(_) => CrxResult::Ok(None),
        };
        vec![reply(call_id, result)]
    }

    /// Registered content scripts and user scripts that apply to a frame (after the manifest ones).
    pub(super) fn dynamic_injections(&self, ext: &str, dir: &Path, frame: &FrameContext, phase: Option<RunAt>) -> Vec<Injection> {
        let Some(scripts) = self.scripts.get(ext) else { return vec![] };
        if scripts.content.is_empty() && scripts.user.scripts.is_empty() {
            return vec![];
        }
        let Some(manifest) = self.registry.get(ext).map(|i| i.manifest.raw.clone()) else { return vec![] };
        let access = self.access_of(ext, &manifest);
        let has_perm = |p: &str| access.permissions.iter().any(|x| x == p);
        let mut out = Vec::new();
        if has_perm("scripting") {
            for (i, sc) in scripts.content.iter().enumerate() {
                let cs = sc.as_content_script();
                if phase.is_some_and(|p| p != cs.run_at) || !scripting::dynamic_applies(&cs, frame, ext, &access) {
                    continue;
                }
                let plan = scripting::plan_of(ext, i, sc);
                let (js, css) = plan.load(dir);
                out.push(Injection { extension_id: ext.to_string(), run_at: plan.run_at, css: plan.css_source(&css), js: plan.js_source(&js) });
            }
        }
        if has_perm("userScripts") {
            for u in &scripts.user.scripts {
                if let Some((run_at, js)) = u.injection(dir, ext, frame, &access, phase) {
                    out.push(Injection { extension_id: ext.to_string(), run_at, css: String::new(), js });
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Tabs;
    impl TabHost for Tabs {
        fn tab(&self, id: i64) -> Option<crate::tabs::TabInfo> {
            (id == 7).then(|| crate::tabs::TabInfo { id: 7, url: "https://a.test/".into(), ..Default::default() })
        }
        fn active_tab(&self, _: Option<i64>) -> Option<crate::tabs::TabInfo> {
            self.tab(7)
        }
        fn capture(&self, _: i64, _: &str, _: i64) -> Result<String, String> {
            Err(String::new())
        }
        fn insert_css(&self, _: i64, _: &str, _: &str) -> Result<String, String> {
            Err(String::new())
        }
        fn remove_css(&self, _: i64, _: &str) {}
        fn page_language(&self, _: i64) -> Result<String, String> {
            Err(String::new())
        }
        fn activate_at(&self, _: i64, _: Option<i64>) -> Option<Value> {
            None
        }
        fn read_extension_file(&self, _: &str, _: &str) -> Result<String, String> {
            Err(String::new())
        }
    }

    fn setup(perms: Value) -> (tempfile::TempDir, tempfile::TempDir, ExtensionHost, String) {
        let data = tempfile::tempdir().unwrap();
        let ext = tempfile::tempdir().unwrap();
        fs::write(ext.path().join("manifest.json"), json!({ "manifest_version": 3, "name": "S", "version": "1", "permissions": perms, "host_permissions": ["https://a.test/*"], "background": { "service_worker": "sw.js" } }).to_string()).unwrap();
        fs::write(ext.path().join("c.js"), "window.C=1;").unwrap();
        fs::write(ext.path().join("c.css"), "p{}").unwrap();
        let mut h = ExtensionHost::new(HostConfig::new(data.path()));
        h.add_unpacked(ext.path()).unwrap();
        let id = h.registry.list()[0].id.clone();
        (data, ext, h, id)
    }

    fn run(h: &mut ExtensionHost, id: &str, n: u64, method: &str, args: Value) -> Vec<Effect> {
        h.call(Call { id: n, extension_id: id.into(), context: ApiContext::unknown(), method: json!(method), args }, &Tabs)
    }

    fn reply_of(fx: &[Effect], n: u64) -> Option<CrxResult> {
        fx.iter().find_map(|e| if let Effect::Reply { call_id, result } = e { (*call_id == n).then(|| result.clone()) } else { None })
    }

    fn job_of(fx: &[Effect]) -> Option<(u64, ScriptJob)> {
        fx.iter().find_map(|e| if let Effect::Scripting { call_id, job } = e { Some((*call_id, (**job).clone())) } else { None })
    }

    #[test]
    fn the_scripting_permission_is_required() {
        let (_d, _e, mut h, id) = setup(json!(["storage"]));
        let fx = run(&mut h, &id, 1, "scripting.executeScript", json!([{ "target": { "tabId": 7 }, "func": "()=>1" }]));
        assert!(matches!(reply_of(&fx, 1), Some(CrxResult::Err(e)) if e.contains("'scripting' permission")));
        let fx = run(&mut h, &id, 2, "userScripts.getScripts", json!([]));
        assert!(matches!(reply_of(&fx, 2), Some(CrxResult::Err(e)) if e.contains("'userScripts' permission")));
        assert!(h.implemented_methods().iter().any(|m| m == "scripting.executeScript"));
    }

    #[test]
    fn execute_script_becomes_a_job_and_replies_when_the_app_is_done() {
        let (_d, _e, mut h, id) = setup(json!(["scripting"]));
        let fx = run(&mut h, &id, 1, "scripting.executeScript", json!([{ "target": { "tabId": 7, "allFrames": true }, "func": "()=>1" }]));
        let (call_id, job) = job_of(&fx).expect("a job");
        assert_eq!((call_id, job.tab_id, job.frames.clone()), (1, 7, scripting::FrameSelect::All));
        assert!(matches!(job.op, ScriptOp::Execute { .. }));
        assert!(reply_of(&fx, 1).is_none());
        let fx = h.script_finished(1, Ok(vec![FrameResult { frame_id: 0, document_id: "D".into(), result: Some(json!(1)), error: None }]));
        assert_eq!(reply_of(&fx, 1), Some(CrxResult::ok(json!([{ "frameId": 0, "documentId": "D", "result": 1 }]))));
        assert!(h.script_finished(1, Ok(vec![])).is_empty(), "answered once");
        let fx = run(&mut h, &id, 2, "scripting.executeScript", json!([{ "target": { "tabId": 99 }, "files": ["c.js"] }]));
        assert!(matches!(reply_of(&fx, 2), Some(CrxResult::Err(e)) if e.contains("No tab with id: 99")));
        let fx = run(&mut h, &id, 3, "scripting.executeScript", json!([{ "target": { "tabId": 7 } }]));
        assert!(matches!(reply_of(&fx, 3), Some(CrxResult::Err(e)) if e.contains("Exactly one of")));
        let fx = run(&mut h, &id, 4, "scripting.executeScript", json!([{ "target": { "tabId": 7 }, "files": ["c.js"] }]));
        let (_, job) = job_of(&fx).unwrap();
        assert!(matches!(&job.op, ScriptOp::Execute { spec, .. } if matches!(&spec.body, scripting::Body::Files(f) if f[0].code == "window.C=1;")));
        let fx = h.script_finished(4, Err("boom".into()));
        assert_eq!(reply_of(&fx, 4), Some(CrxResult::err("boom")));
    }

    #[test]
    fn css_jobs_reply_with_nothing() {
        let (_d, _e, mut h, id) = setup(json!(["scripting"]));
        let fx = run(&mut h, &id, 1, "scripting.insertCSS", json!([{ "target": { "tabId": 7 }, "files": ["c.css"] }]));
        let (_, job) = job_of(&fx).unwrap();
        let ScriptOp::InsertCss { css, key } = job.op else { panic!("insert") };
        assert_eq!(css, "p{}");
        assert_eq!(reply_of(&h.script_finished(1, Ok(vec![])), 1), Some(CrxResult::Ok(None)));
        let fx = run(&mut h, &id, 2, "scripting.removeCSS", json!([{ "target": { "tabId": 7 }, "css": "p{}" }]));
        assert!(matches!(job_of(&fx).unwrap().1.op, ScriptOp::RemoveCss { key: k } if k == key));
    }

    #[test]
    fn registered_scripts_are_injected_where_the_extension_has_host_access() {
        let (data, ext_dir, mut h, id) = setup(json!(["scripting"]));
        let fx = run(&mut h, &id, 1, "scripting.registerContentScripts", json!([[{ "id": "s", "matches": ["https://a.test/*", "https://b.test/*"], "js": ["c.js"], "css": ["c.css"], "runAt": "document_start" }]]));
        assert_eq!(reply_of(&fx, 1), Some(CrxResult::Ok(None)));
        let fx = run(&mut h, &id, 2, "scripting.getRegisteredContentScripts", json!([{ "ids": ["s"] }]));
        assert!(matches!(reply_of(&fx, 2), Some(CrxResult::Ok(Some(v))) if v[0]["id"] == "s"));
        let frame = |url: &'static str| Frame { url, is_main_frame: true, fallback_url: None };
        let inj = h.injections(&frame("https://a.test/x"), Some(RunAt::DocumentStart));
        assert_eq!(inj.len(), 1);
        assert!(inj[0].js.contains("window.C=1;") && inj[0].css.contains("p{}"));
        assert!(h.injections(&frame("https://a.test/x"), Some(RunAt::DocumentEnd)).is_empty());
        assert!(h.injections(&frame("https://b.test/x"), None).is_empty(), "no host permission for b.test");
        h.flush();
        let mut h2 = ExtensionHost::new(HostConfig::new(data.path()));
        h2.add_unpacked(ext_dir.path()).unwrap();
        assert_eq!(h2.injections(&frame("https://a.test/x"), None).len(), 1, "persisted across a restart");
        run(&mut h, &id, 3, "scripting.unregisterContentScripts", json!([]));
        assert!(h.injections(&frame("https://a.test/x"), None).is_empty());
    }

    #[test]
    fn user_scripts_need_their_own_permission_and_inject() {
        let (_d, _e, mut h, id) = setup(json!(["userScripts"]));
        let fx = run(&mut h, &id, 1, "userScripts.register", json!([[{ "id": "u", "matches": ["https://a.test/*"], "js": [{ "code": "var q=1;" }] }]]));
        assert_eq!(reply_of(&fx, 1), Some(CrxResult::Ok(None)));
        let inj = h.injections(&Frame { url: "https://a.test/", is_main_frame: true, fallback_url: None }, None);
        assert_eq!(inj.len(), 1);
        assert!(inj[0].js.contains("var q=1;"));
        let fx = run(&mut h, &id, 2, "userScripts.configureWorld", json!([{ "csp": "script-src 'self'", "messaging": true }]));
        assert_eq!(reply_of(&fx, 2), Some(CrxResult::Ok(None)));
        let fx = run(&mut h, &id, 3, "userScripts.getWorldConfigurations", json!([]));
        assert!(matches!(reply_of(&fx, 3), Some(CrxResult::Ok(Some(v))) if v[0]["messaging"] == true));
        let fx = run(&mut h, &id, 4, "userScripts.execute", json!([{ "target": { "tabId": 7 }, "js": [{ "code": "1" }] }]));
        assert!(job_of(&fx).is_some());
    }

    #[test]
    fn uninstall_forgets_the_scripts() {
        let (_d, _e, mut h, id) = setup(json!(["scripting"]));
        run(&mut h, &id, 1, "scripting.registerContentScripts", json!([[{ "id": "s", "matches": ["https://a.test/*"], "js": ["c.js"] }]]));
        h.remove_extension(&id);
        assert!(h.scripts.get(&id).is_none());
    }
}
