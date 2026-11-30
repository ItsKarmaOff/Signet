//! `chrome.userScripts` (MV3): registered user scripts, world configurations and `execute`. New code.
//!
//! CEF has no extra isolated world, so the `USER_SCRIPT` world is emulated like the `ISOLATED` one: each script runs in its
//! own function scope and gets no `chrome` object. `csp` and `messaging` of a world are stored and reported but not
//! enforced (the page keeps its own CSP; user scripts cannot message the extension).

use crate::common::{ApiError, ApiResult};
use crate::contentscripts::FrameContext;
use crate::manifest::{ContentScript, RunAt, World};
use crate::scripting::{dynamic_applies, id_ok, ids_of, invalid_arg, parse_target, read_extension_file, run_at_of, strs, Body, ExecSpec, ExecWorld, FrameSelect, Source, Target};
use crate::urlmatch::{is_valid_pattern, Access};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::Path;

/// One `ScriptSource`: exactly one of `code` and `file`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserScript {
    pub id: String,
    pub matches: Vec<String>,
    #[serde(default)]
    pub exclude_matches: Vec<String>,
    #[serde(default)]
    pub include_globs: Vec<String>,
    #[serde(default)]
    pub exclude_globs: Vec<String>,
    pub js: Vec<UserSource>,
    #[serde(default)]
    pub all_frames: bool,
    #[serde(default)]
    pub match_origin_as_fallback: bool,
    pub run_at: String,
    /// `USER_SCRIPT` or `MAIN`.
    pub world: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csp: Option<String>,
    #[serde(default)]
    pub messaging: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UserState {
    #[serde(default)]
    pub scripts: Vec<UserScript>,
    #[serde(default)]
    pub worlds: Vec<WorldConfig>,
}

fn sources(raw: &Value) -> ApiResult<Vec<UserSource>> {
    let list = raw.as_array().ok_or_else(|| invalid_arg("Property 'js': Value must be an array."))?;
    list.iter()
        .map(|s| {
            let code = s.get("code").and_then(|c| c.as_str()).map(String::from);
            let file = s.get("file").and_then(|c| c.as_str()).map(String::from);
            if code.is_some() == file.is_some() {
                return Err(ApiError::new("Exactly one of 'code' or 'file' must be specified for each script source."));
            }
            Ok(UserSource { code, file })
        })
        .collect()
}

/// Chrome limits world ids to 32 characters and keeps `_` for itself.
fn check_world_id(id: &str) -> ApiResult<()> {
    if id.is_empty() {
        return Err(ApiError::new("World ID must be non-empty."));
    }
    if id.starts_with('_') {
        return Err(ApiError::new("World IDs starting with '_' are reserved."));
    }
    if id.chars().count() > 32 {
        return Err(ApiError::new("World ID must be at most 32 characters."));
    }
    Ok(())
}

impl UserScript {
    pub fn from_json(raw: &Value, base: Option<&UserScript>) -> ApiResult<UserScript> {
        let id = raw.get("id").and_then(|i| i.as_str()).ok_or_else(|| invalid_arg("Property 'id': Missing required property."))?.to_string();
        id_ok(&id)?;
        let mut u = base.cloned().unwrap_or(UserScript {
            id: id.clone(),
            matches: vec![],
            exclude_matches: vec![],
            include_globs: vec![],
            exclude_globs: vec![],
            js: vec![],
            all_frames: false,
            match_origin_as_fallback: false,
            run_at: "document_idle".into(),
            world: "USER_SCRIPT".into(),
            world_id: None,
        });
        let given = |k: &str| raw.get(k).filter(|v| !v.is_null());
        if let Some(v) = given("matches") {
            u.matches = strs(v, "matches")?;
        }
        if let Some(v) = given("excludeMatches") {
            u.exclude_matches = strs(v, "excludeMatches")?;
        }
        if let Some(v) = given("includeGlobs") {
            u.include_globs = strs(v, "includeGlobs")?;
        }
        if let Some(v) = given("excludeGlobs") {
            u.exclude_globs = strs(v, "excludeGlobs")?;
        }
        if let Some(v) = given("js") {
            u.js = sources(v)?;
        }
        if let Some(b) = given("allFrames").and_then(|v| v.as_bool()) {
            u.all_frames = b;
        }
        if let Some(b) = given("matchOriginAsFallback").and_then(|v| v.as_bool()) {
            u.match_origin_as_fallback = b;
        }
        if let Some(r) = given("runAt") {
            let name = r.as_str().filter(|n| run_at_of(n).is_some()).ok_or_else(|| invalid_arg("Property 'runAt': Value must be one of: [document_start, document_end, document_idle]."))?;
            u.run_at = name.to_string();
        }
        if let Some(w) = given("world") {
            u.world = match w.as_str() {
                Some("MAIN") => "MAIN".into(),
                Some("USER_SCRIPT") => "USER_SCRIPT".into(),
                _ => return Err(invalid_arg("Property 'world': Value must be one of: [USER_SCRIPT, MAIN].")),
            };
        }
        if let Some(w) = given("worldId") {
            let w = w.as_str().ok_or_else(|| invalid_arg("Property 'worldId': Value must be a string."))?;
            check_world_id(w)?;
            u.world_id = Some(w.to_string());
        }
        if u.world_id.is_some() && u.world != "USER_SCRIPT" {
            return Err(ApiError::new("'worldId' can only be specified for the USER_SCRIPT world."));
        }
        Ok(u)
    }

    pub fn validate(&self, dir: &Path, ext: &str) -> ApiResult<()> {
        if self.matches.is_empty() {
            return Err(ApiError::new(format!("Script with ID '{}' must specify at least one match pattern.", self.id)));
        }
        for p in self.matches.iter().chain(self.exclude_matches.iter()) {
            if !is_valid_pattern(p) {
                return Err(ApiError::new(format!("Script with ID '{}' has an invalid match pattern '{p}'.", self.id)));
            }
        }
        if self.js.is_empty() {
            return Err(ApiError::new(format!("Script with ID '{}' must specify at least one js source.", self.id)));
        }
        for s in &self.js {
            if let Some(f) = &s.file {
                read_extension_file(dir, ext, f)?;
            }
        }
        Ok(())
    }

    /// `RegisteredUserScript` as `getScripts` reports it.
    pub fn to_chrome(&self) -> Value {
        let mut o = Map::new();
        o.insert("id".into(), json!(self.id));
        o.insert("matches".into(), json!(self.matches));
        if !self.exclude_matches.is_empty() {
            o.insert("excludeMatches".into(), json!(self.exclude_matches));
        }
        if !self.include_globs.is_empty() {
            o.insert("includeGlobs".into(), json!(self.include_globs));
        }
        if !self.exclude_globs.is_empty() {
            o.insert("excludeGlobs".into(), json!(self.exclude_globs));
        }
        o.insert("js".into(), serde_json::to_value(&self.js).unwrap_or(Value::Null));
        o.insert("allFrames".into(), json!(self.all_frames));
        o.insert("matchOriginAsFallback".into(), json!(self.match_origin_as_fallback));
        o.insert("runAt".into(), json!(self.run_at));
        o.insert("world".into(), json!(self.world));
        if let Some(w) = &self.world_id {
            o.insert("worldId".into(), json!(w));
        }
        Value::Object(o)
    }

    fn as_content_script(&self) -> ContentScript {
        ContentScript {
            matches: self.matches.clone(),
            exclude_matches: self.exclude_matches.clone(),
            include_globs: self.include_globs.clone(),
            exclude_globs: self.exclude_globs.clone(),
            js: vec![],
            css: vec![],
            run_at: run_at_of(&self.run_at).unwrap_or(RunAt::DocumentIdle),
            all_frames: self.all_frames,
            match_about_blank: false,
            match_origin_as_fallback: self.match_origin_as_fallback,
            world: World::Main,
        }
    }

    /// The program to inject for this script in a frame, None when it does not apply or has no readable source.
    pub fn injection(&self, dir: &Path, ext: &str, frame: &FrameContext, origins: &Access, phase: Option<RunAt>) -> Option<(RunAt, String)> {
        let cs = self.as_content_script();
        if phase.is_some_and(|p| p != cs.run_at) || !dynamic_applies(&cs, frame, ext, origins) {
            return None;
        }
        let mut list = Vec::new();
        for (i, s) in self.js.iter().enumerate() {
            match (&s.code, &s.file) {
                (Some(c), _) => list.push(format!("{c}\n//# sourceURL=chrome-extension://{ext}/user-script-{}-{i}.js\n", self.id)),
                (None, Some(f)) => {
                    if let Ok(text) = read_extension_file(dir, ext, f) {
                        list.push(format!("{text}\n//# sourceURL=chrome-extension://{ext}/{f}\n"));
                    }
                }
                _ => {}
            }
        }
        if list.is_empty() {
            return None;
        }
        // MAIN scripts run in the page's world; the others in their own USER_SCRIPT world (see `isolation`).
        let world = if self.world == "MAIN" { crate::isolation::WorldTag::Main } else { crate::isolation::WorldTag::User(self.world_id.clone()) };
        Some((cs.run_at, crate::isolation::tag_js(&world, &format!("(function(){{\n{}\n}})();", list.join(";\n")))))
    }
}

impl UserState {
    pub fn register(&mut self, dir: &Path, ext: &str, raw: &Value) -> ApiResult<()> {
        let list = raw.as_array().ok_or_else(|| invalid_arg("Value must be an array."))?;
        let mut fresh: Vec<UserScript> = Vec::new();
        for item in list {
            let u = UserScript::from_json(item, None)?;
            if fresh.iter().any(|s| s.id == u.id) || self.scripts.iter().any(|s| s.id == u.id) {
                return Err(ApiError::new(format!("Duplicate script ID '{}'.", u.id)));
            }
            u.validate(dir, ext)?;
            fresh.push(u);
        }
        self.scripts.extend(fresh);
        Ok(())
    }

    pub fn update(&mut self, dir: &Path, ext: &str, raw: &Value) -> ApiResult<()> {
        let list = raw.as_array().ok_or_else(|| invalid_arg("Value must be an array."))?;
        let mut updated = Vec::new();
        for item in list {
            let id = item.get("id").and_then(|i| i.as_str()).unwrap_or("");
            let base = self.scripts.iter().find(|s| s.id == id).ok_or_else(|| ApiError::new(format!("Nonexistent script ID '{id}'.")))?;
            let u = UserScript::from_json(item, Some(base))?;
            u.validate(dir, ext)?;
            updated.push(u);
        }
        for u in updated {
            if let Some(slot) = self.scripts.iter_mut().find(|s| s.id == u.id) {
                *slot = u;
            }
        }
        Ok(())
    }

    pub fn unregister(&mut self, filter: &Value) -> ApiResult<()> {
        let ids = ids_of(filter)?;
        if let Some(ids) = &ids {
            if let Some(missing) = ids.iter().find(|i| !self.scripts.iter().any(|s| &s.id == *i)) {
                return Err(ApiError::new(format!("Nonexistent script ID '{missing}'.")));
            }
        }
        self.scripts.retain(|s| ids.as_ref().is_some_and(|ids| !ids.contains(&s.id)));
        Ok(())
    }

    pub fn list(&self, filter: &Value) -> ApiResult<Value> {
        let ids = ids_of(filter)?;
        Ok(Value::Array(self.scripts.iter().filter(|s| ids.as_ref().is_none_or(|ids| ids.contains(&s.id))).map(|s| s.to_chrome()).collect()))
    }

    /// `configureWorld`: the default world when no `worldId` is given.
    pub fn configure_world(&mut self, raw: &Value) -> ApiResult<()> {
        let world_id = match raw.get("worldId").filter(|v| !v.is_null()) {
            Some(w) => {
                let w = w.as_str().ok_or_else(|| invalid_arg("Property 'worldId': Value must be a string."))?;
                check_world_id(w)?;
                Some(w.to_string())
            }
            None => None,
        };
        let csp = match raw.get("csp").filter(|v| !v.is_null()) {
            Some(c) => Some(c.as_str().ok_or_else(|| invalid_arg("Property 'csp': Value must be a string."))?.to_string()),
            None => None,
        };
        let messaging = raw.get("messaging").and_then(|m| m.as_bool()).unwrap_or(false);
        let cfg = WorldConfig { world_id: world_id.clone(), csp, messaging };
        match self.worlds.iter_mut().find(|w| w.world_id == world_id) {
            Some(slot) => *slot = cfg,
            None => self.worlds.push(cfg),
        }
        Ok(())
    }

    pub fn world_configurations(&self) -> Value {
        serde_json::to_value(&self.worlds).unwrap_or_else(|_| json!([]))
    }

    pub fn reset_world(&mut self, raw: &Value) -> ApiResult<()> {
        let world_id = match raw.get("worldId").filter(|v| !v.is_null()) {
            Some(w) => Some(w.as_str().ok_or_else(|| invalid_arg("Property 'worldId': Value must be a string."))?.to_string()),
            None => None,
        };
        self.worlds.retain(|w| w.world_id != world_id);
        Ok(())
    }
}

/// `userScripts.execute(injection)`: the target and the spec (js sources run in the user script world or MAIN).
pub fn parse_execute(dir: &Path, ext: &str, raw: &Value) -> ApiResult<(Target, ExecSpec)> {
    let target = parse_target(raw)?;
    let world = match raw.get("world").and_then(|w| w.as_str()) {
        None | Some("USER_SCRIPT") => ExecWorld::UserScript,
        Some("MAIN") => ExecWorld::Main,
        Some(_) => return Err(invalid_arg("Property 'world': Value must be one of: [USER_SCRIPT, MAIN].")),
    };
    if let Some(w) = raw.get("worldId").filter(|w| !w.is_null()) {
        check_world_id(w.as_str().ok_or_else(|| invalid_arg("Property 'worldId': Value must be a string."))?)?;
        if world != ExecWorld::UserScript {
            return Err(ApiError::new("'worldId' can only be specified for the USER_SCRIPT world."));
        }
    }
    let list = sources(raw.get("js").unwrap_or(&Value::Null))?;
    if list.is_empty() {
        return Err(ApiError::new("At least one js source must be specified."));
    }
    let mut files = Vec::new();
    for s in list {
        match (s.code, s.file) {
            (Some(code), _) => files.push(Source { name: None, code }),
            (None, Some(f)) => files.push(Source { code: read_extension_file(dir, ext, &f)?, name: Some(f) }),
            _ => {}
        }
    }
    let documents = match &target.frames {
        FrameSelect::Documents(d) => Some(d.clone()),
        _ => None,
    };
    Ok((target, ExecSpec { world, body: Body::Files(files), immediate: raw.get("injectImmediately").and_then(|v| v.as_bool()) == Some(true), documents }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("u.js"), "window.U=1;").unwrap();
        d
    }

    fn access() -> Access {
        Access { permissions: vec![], origins: vec!["https://a.test/*".into()] }
    }

    #[test]
    fn register_update_get_unregister() {
        let d = dir();
        let mut s = UserState::default();
        s.register(d.path(), ID, &json!([{ "id": "a", "matches": ["https://a.test/*"], "js": [{ "code": "1" }, { "file": "u.js" }], "worldId": "w1" }])).unwrap();
        assert!(s.register(d.path(), ID, &json!([{ "id": "a", "matches": ["<all_urls>"], "js": [{ "code": "1" }] }])).unwrap_err().0.contains("Duplicate"));
        assert!(s.register(d.path(), ID, &json!([{ "id": "b", "matches": ["<all_urls>"], "js": [{ "code": "1", "file": "u.js" }] }])).is_err());
        assert!(s.register(d.path(), ID, &json!([{ "id": "b", "matches": ["<all_urls>"], "js": [] }])).is_err());
        assert!(s.register(d.path(), ID, &json!([{ "id": "b", "matches": ["<all_urls>"], "js": [{ "code": "1" }], "world": "MAIN", "worldId": "x" }])).is_err());
        assert!(s.register(d.path(), ID, &json!([{ "id": "b", "matches": ["<all_urls>"], "js": [{ "file": "gone.js" }] }])).is_err());
        let got = s.list(&json!({})).unwrap();
        assert_eq!(got[0]["world"], "USER_SCRIPT");
        assert_eq!(got[0]["worldId"], "w1");
        assert_eq!(got[0]["js"][1], json!({ "file": "u.js" }));
        s.update(d.path(), ID, &json!([{ "id": "a", "runAt": "document_start", "allFrames": true }])).unwrap();
        assert_eq!(s.list(&json!({ "ids": ["a"] })).unwrap()[0]["runAt"], "document_start");
        assert!(s.update(d.path(), ID, &json!([{ "id": "zzz" }])).is_err());
        assert!(s.unregister(&json!({ "ids": ["zzz"] })).is_err());
        s.unregister(&json!({})).unwrap();
        assert!(s.scripts.is_empty());
    }

    #[test]
    fn worlds_are_configured_listed_and_reset() {
        let mut s = UserState::default();
        s.configure_world(&json!({ "csp": "script-src 'self'", "messaging": true })).unwrap();
        s.configure_world(&json!({ "worldId": "w", "messaging": false })).unwrap();
        s.configure_world(&json!({ "worldId": "w", "csp": "x" })).unwrap();
        assert_eq!(s.world_configurations(), json!([{ "csp": "script-src 'self'", "messaging": true }, { "worldId": "w", "csp": "x", "messaging": false }]));
        assert!(s.configure_world(&json!({ "worldId": "_bad" })).is_err());
        assert!(s.configure_world(&json!({ "worldId": "" })).is_err());
        assert!(s.configure_world(&json!({ "worldId": "x".repeat(33) })).is_err());
        s.reset_world(&json!({ "worldId": "w" })).unwrap();
        assert_eq!(s.worlds.len(), 1);
        s.reset_world(&json!({})).unwrap();
        assert!(s.worlds.is_empty());
    }

    #[test]
    fn injection_matches_frames_and_wraps_code_without_chrome() {
        let d = dir();
        let mut s = UserState::default();
        s.register(d.path(), ID, &json!([{ "id": "a", "matches": ["https://a.test/*"], "js": [{ "code": "var x=1;" }, { "file": "u.js" }], "runAt": "document_start" }])).unwrap();
        let f = FrameContext { url: "https://a.test/p", is_main_frame: true, fallback_url: None };
        let (run, js) = s.scripts[0].injection(d.path(), ID, &f, &access(), None).unwrap();
        assert_eq!(run, RunAt::DocumentStart);
        assert!(js.starts_with("/*@signet-world:user:*/(function(){") && js.contains("var x=1;") && js.contains("window.U=1;") && !js.contains("chrome,"));
        assert!(s.scripts[0].injection(d.path(), ID, &f, &access(), Some(RunAt::DocumentEnd)).is_none());
        let other = FrameContext { url: "https://b.test/", is_main_frame: true, fallback_url: None };
        assert!(s.scripts[0].injection(d.path(), ID, &other, &access(), None).is_none());
        let none = Access::default();
        assert!(s.scripts[0].injection(d.path(), ID, &f, &none, None).is_none());
    }

    #[test]
    fn execute_parses_sources_and_worlds() {
        let d = dir();
        let t = json!({ "tabId": 2 });
        let (_, spec) = parse_execute(d.path(), ID, &json!({ "target": t, "js": [{ "code": "1" }, { "file": "u.js" }] })).unwrap();
        assert_eq!(spec.world, ExecWorld::UserScript);
        assert!(matches!(&spec.body, Body::Files(f) if f.len() == 2 && f[1].name.as_deref() == Some("u.js")));
        let (_, spec) = parse_execute(d.path(), ID, &json!({ "target": t, "js": [{ "code": "1" }], "world": "MAIN" })).unwrap();
        assert_eq!(spec.world, ExecWorld::Main);
        assert!(parse_execute(d.path(), ID, &json!({ "target": t, "js": [] })).is_err());
        assert!(parse_execute(d.path(), ID, &json!({ "target": t, "js": [{ "code": "1" }], "world": "ISOLATED" })).is_err());
        assert!(parse_execute(d.path(), ID, &json!({ "target": t, "js": [{ "code": "1" }], "world": "MAIN", "worldId": "w" })).is_err());
    }
}
