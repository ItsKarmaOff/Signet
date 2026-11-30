//! `chrome.scripting`: argument parsing, the registered content scripts store, frame planning and the JavaScript that
//! runs an injection and reports its result. New code (Electron used Chromium's own implementation).
//!
//! The host turns a call into a [`ScriptJob`] (an `Effect::Scripting`). The app lists the frames of the tab, asks
//! [`plan_frames`] which ones may be scripted, runs [`build_js`] in each (CEF `ExecuteJavaScript` returns no value, so the
//! code reports through `__signetPost("signet-crx-script", ...)`), and gives the collected [`FrameResult`]s back to
//! `ExtensionHost::script_finished`.

use crate::common::{ApiError, ApiResult, JsonStore};
use crate::contentscripts::{applies, FrameContext, ScriptPlan};
use crate::manifest::{ContentScript, RunAt, World};
use crate::urlmatch::{can_access_url, is_valid_pattern, Access};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

pub const RESULT_CHANNEL: &str = "signet-crx-script";

// ---------------------------------------------------------------------------------------------------------------------
// Targets and jobs

/// Which frames of the tab an injection goes to.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameSelect {
    Ids(Vec<i64>),
    Documents(Vec<String>),
    All,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub tab_id: i64,
    pub frames: FrameSelect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecWorld {
    Isolated,
    Main,
    UserScript,
}

/// A script source: a name (file) for stack traces, and the text.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub name: Option<String>,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    /// `func.toString()` and its JSON arguments.
    Func { source: String, args: Vec<Value> },
    Files(Vec<Source>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecSpec {
    pub world: ExecWorld,
    pub body: Body,
    pub immediate: bool,
    /// Only the document with this id runs it (`documentIds`).
    pub documents: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScriptOp {
    Execute { spec: ExecSpec, token: String },
    InsertCss { css: String, key: String },
    RemoveCss { key: String },
}

/// Work for the app: run `op` in the frames of `tab_id` chosen by `frames`.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptJob {
    pub tab_id: i64,
    pub extension_id: String,
    pub access: Access,
    pub frames: FrameSelect,
    pub op: ScriptOp,
}

/// What one frame reported.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameResult {
    pub frame_id: i64,
    pub document_id: String,
    pub result: Option<Value>,
    pub error: Option<String>,
}

/// `InjectionResult[]`.
pub fn results_json(results: &[FrameResult]) -> Value {
    Value::Array(
        results
            .iter()
            .map(|r| {
                let mut o = json!({ "frameId": r.frame_id, "documentId": r.document_id });
                if let Some(v) = &r.result {
                    o["result"] = v.clone();
                }
                if let Some(e) = &r.error {
                    o["error"] = json!({ "message": e });
                }
                o
            })
            .collect(),
    )
}

/// A frame of the tab, as the app sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameDesc {
    pub number: i64,
    pub url: String,
    pub is_main: bool,
}

const DENIED: &str = "Cannot access contents of the page. Extension manifest must request permission to access the respective host.";

/// Why a frame at `url` cannot be scripted by the extension, None when it can. `fallback` is the URL of the main frame,
/// used for `about:blank` and `about:srcdoc` frames.
pub fn frame_access_error(access: &Access, ext: &str, url: &str, fallback: &str) -> Option<String> {
    if url.starts_with(&format!("chrome-extension://{ext}/")) {
        return None;
    }
    let effective = if url == "about:blank" || url == "about:srcdoc" { fallback } else { url };
    if crate::crx::is_store_url(effective) {
        return Some("The extensions gallery cannot be scripted.".into());
    }
    let scheme = effective.split_once(':').map(|(s, _)| s.to_ascii_lowercase()).unwrap_or_default();
    match scheme.as_str() {
        "file" if !crate::isolation::file_scheme_allowed(ext) => return Some(DENIED.into()),
        "http" | "https" | "file" | "ftp" => {}
        "chrome-extension" => return Some("Cannot access a chrome-extension:// URL of different extension.".into()),
        "" => return Some(DENIED.into()),
        s => return Some(format!("Cannot access a {s}:// URL.")),
    }
    (!can_access_url(access, ext, effective)).then(|| DENIED.to_string())
}

/// The frames (indexes into `frames`) a job runs in, or the error to give the extension.
pub fn plan_frames(select: &FrameSelect, tab_id: i64, ext: &str, access: &Access, frames: &[FrameDesc]) -> Result<Vec<usize>, String> {
    let main_url = frames.iter().find(|f| f.is_main).map(|f| f.url.as_str()).unwrap_or("");
    let allowed = |f: &FrameDesc| frame_access_error(access, ext, &f.url, main_url);
    match select {
        FrameSelect::Ids(ids) => {
            let mut out = Vec::new();
            for id in ids {
                let Some(i) = frames.iter().position(|f| f.number == *id) else {
                    return Err(format!("No frame with id {id} in tab with id {tab_id}."));
                };
                if let Some(e) = allowed(&frames[i]) {
                    return Err(e);
                }
                if !out.contains(&i) {
                    out.push(i);
                }
            }
            Ok(out)
        }
        FrameSelect::Documents(_) | FrameSelect::All => {
            let ok: Vec<usize> = (0..frames.len()).filter(|i| allowed(&frames[*i]).is_none()).collect();
            if ok.is_empty() {
                Err(frames.iter().find_map(allowed).unwrap_or_else(|| DENIED.to_string()))
            } else {
                Ok(ok)
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Argument parsing

fn invalid(what: &str) -> ApiError {
    ApiError::new(format!("Invalid value for argument 1. {what}"))
}

pub fn parse_target(raw: &Value) -> ApiResult<Target> {
    let t = raw.get("target").filter(|t| t.is_object()).ok_or_else(|| invalid("Property 'target': Missing required property."))?;
    let tab_id = t.get("tabId").and_then(|v| v.as_i64()).ok_or_else(|| invalid("Property 'target': Property 'tabId': Value must be an integer."))?;
    let frame_ids = t.get("frameIds").filter(|v| !v.is_null());
    let doc_ids = t.get("documentIds").filter(|v| !v.is_null());
    let all = t.get("allFrames").and_then(|v| v.as_bool()) == Some(true);
    if doc_ids.is_some() && (frame_ids.is_some() || all) {
        return Err(ApiError::new("Cannot specify 'documentIds' together with 'frameIds' or 'allFrames'."));
    }
    if frame_ids.is_some() && all {
        return Err(ApiError::new("Cannot specify both 'allFrames' and 'frameIds'."));
    }
    let frames = if let Some(d) = doc_ids {
        FrameSelect::Documents(d.as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default())
    } else if let Some(f) = frame_ids {
        FrameSelect::Ids(f.as_array().map(|a| a.iter().filter_map(|n| n.as_i64()).collect()).unwrap_or_default())
    } else if all {
        FrameSelect::All
    } else {
        FrameSelect::Ids(vec![0])
    };
    Ok(Target { tab_id, frames })
}

pub fn read_extension_file(dir: &Path, ext: &str, name: &str) -> ApiResult<String> {
    let path = crate::urlmatch::extension_file_path(dir, ext, name).ok_or_else(|| ApiError::new(format!("Could not load file: '{name}'.")))?;
    std::fs::read_to_string(path).map_err(|_| ApiError::new(format!("Could not load file: '{name}'.")))
}

fn world_of(raw: Option<&Value>, allowed: &[&str], default: ExecWorld) -> ApiResult<ExecWorld> {
    match raw.and_then(|w| w.as_str()) {
        None => Ok(default),
        Some(w) if allowed.contains(&w) => Ok(match w {
            "MAIN" => ExecWorld::Main,
            "USER_SCRIPT" => ExecWorld::UserScript,
            _ => ExecWorld::Isolated,
        }),
        Some(_) => Err(invalid(&format!("Property 'world': Value must be one of: [{}].", allowed.join(", ")))),
    }
}

/// `scripting.executeScript(injection)`.
pub fn parse_execute(dir: &Path, ext: &str, raw: &Value) -> ApiResult<(Target, ExecSpec)> {
    let target = parse_target(raw)?;
    let world = world_of(raw.get("world"), &["ISOLATED", "MAIN"], ExecWorld::Isolated)?;
    let func = raw.get("func").filter(|v| !v.is_null());
    let files = raw.get("files").filter(|v| !v.is_null());
    if func.is_some() == files.is_some() {
        return Err(ApiError::new("Exactly one of 'func' and 'files' must be specified."));
    }
    let body = if let Some(f) = func {
        let source = f.as_str().filter(|s| !s.trim().is_empty()).ok_or_else(|| invalid("Property 'func': Value must be a function."))?.to_string();
        let args = match raw.get("args") {
            None | Some(Value::Null) => vec![],
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err(invalid("Property 'args': Value must be an array.")),
        };
        Body::Func { source, args }
    } else {
        let names: Vec<String> = files.and_then(|f| f.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default();
        if names.is_empty() {
            return Err(ApiError::new("At least one file must be specified."));
        }
        let mut list = Vec::new();
        for n in names {
            list.push(Source { code: read_extension_file(dir, ext, &n)?, name: Some(n) });
        }
        Body::Files(list)
    };
    let documents = match &target.frames {
        FrameSelect::Documents(d) => Some(d.clone()),
        _ => None,
    };
    Ok((target, ExecSpec { world, body, immediate: raw.get("injectImmediately").and_then(|v| v.as_bool()) == Some(true), documents }))
}

/// `scripting.insertCSS` / `removeCSS`: the target, the stylesheet text and the key that identifies it.
pub fn parse_css(dir: &Path, ext: &str, raw: &Value) -> ApiResult<(Target, String, String)> {
    let target = parse_target(raw)?;
    let css = raw.get("css").and_then(|c| c.as_str());
    let file = raw.get("files").and_then(|f| f.as_array()).filter(|f| !f.is_empty());
    if css.is_some() == file.is_some() {
        return Err(ApiError::new("Exactly one of 'css' and 'files' must be specified."));
    }
    let origin = match raw.get("origin").and_then(|o| o.as_str()) {
        None | Some("AUTHOR") => "author",
        Some("USER") => "user",
        Some(_) => return Err(invalid("Property 'origin': Value must be one of: [AUTHOR, USER].")),
    };
    let text = match (css, file) {
        (Some(c), _) => c.to_string(),
        (None, Some(files)) => {
            let mut all = Vec::new();
            for f in files.iter().filter_map(|f| f.as_str()) {
                all.push(read_extension_file(dir, ext, f)?);
            }
            all.join("\n")
        }
        _ => String::new(),
    };
    let key = css_key(ext, origin, &text);
    Ok((target, text, key))
}

/// Same text and origin give the same key, so `removeCSS` finds what `insertCSS` added.
pub fn css_key(ext: &str, origin: &str, css: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("{ext}|{origin}|{css}"));
    let hex: String = h.finalize().iter().take(10).map(|b| format!("{b:02x}")).collect();
    format!("signet-scripting-{hex}")
}

// ---------------------------------------------------------------------------------------------------------------------
// The JavaScript of an injection

fn lit(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".into())
}

fn s(v: &str) -> String {
    lit(&Value::String(v.to_string()))
}

/// Starts the injected function: reads or mints the document id, answers `skip` when another document was asked for.
fn prelude(token: &str, want: &Option<Vec<String>>) -> String {
    let w = match want {
        Some(d) => lit(&json!(d)),
        None => "null".into(),
    };
    format!(
        "var T={t},W={w};var post=function(o){{o.token=T;try{{__signetPost({ch},JSON.stringify(o))}}catch(e){{}}}};\
var doc='';try{{doc=globalThis.__signetDocId;if(!doc){{var hex='',i;try{{var b=new Uint8Array(16);crypto.getRandomValues(b);for(i=0;i<16;i++)hex+=('0'+b[i].toString(16)).slice(-2)}}catch(e){{for(i=0;i<32;i++)hex+=Math.floor(Math.random()*16).toString(16)}}\
doc=hex.toUpperCase();Object.defineProperty(globalThis,'__signetDocId',{{value:doc,configurable:true}})}}}}catch(e){{}}\
var wanted=W===null||W.indexOf(doc)>=0;",
        t = s(token),
        ch = s(RESULT_CHANNEL)
    )
}

const REPORT: &str = "var done=function(o){o.documentId=doc;post(o)};\
var fail=function(e){done({error:{message:String(e&&e.message!==undefined?e.message:e)}})};\
var finish=function(v){var t;try{t=JSON.stringify(v)}catch(e){return fail(e)}done(t===undefined?{}:{result:JSON.parse(t)})};";

/// The scope that gives `chrome` to isolated scripts: the extension's content-script object of the frame.
fn chrome_scope(ext: &str) -> String {
    let e = s(ext);
    format!("(globalThis.__signetContent&&globalThis.__signetContent[{e}])")
}

fn files_text(files: &[Source], ext: &str) -> String {
    files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let name = f.name.clone().unwrap_or_else(|| format!("user-script-{i}.js"));
            format!("{}\n//# sourceURL=chrome-extension://{ext}/{name}\n", f.code)
        })
        .collect::<Vec<_>>()
        .join(";\n")
}

/// The program to run in a frame. It reports `{token, documentId, result?|error?}` (or `{token, skip}`) on
/// [`RESULT_CHANNEL`]. For ISOLATED scripts the caller must have installed the content scope of the extension first.
pub fn build_js(spec: &ExecSpec, ext: &str, token: &str) -> String {
    let pre = prelude(token, &spec.documents);
    let wait = if spec.immediate {
        "go()".to_string()
    } else {
        "if(document.readyState==='loading')document.addEventListener('DOMContentLoaded',go,{once:true});else go()".to_string()
    };
    match (&spec.body, spec.world) {
        (Body::Func { source, args }, world) => {
            let make = match world {
                ExecWorld::Isolated => format!("(function(chrome,browser){{return ({source}\n)}})({sc},{sc})", sc = chrome_scope(ext)),
                _ => format!("({source}\n)"),
            };
            format!(
                "(function(){{{pre}{REPORT}if(!wanted){{post({{skip:true}});return}}\
var go=function(){{try{{var fn={make};var r=fn.apply(null,{args});\
if(r&&typeof r.then==='function')r.then(finish,fail);else finish(r)}}catch(e){{fail(e)}}}};{wait}}})();",
                args = lit(&Value::Array(args.clone()))
            )
        }
        (Body::Files(files), ExecWorld::Main) => {
            // Global scope, so `var` and function declarations become page globals. The completion and a possible
            // uncaught error are reported by two small programs around the files.
            let flag = format!("__sg_{token}");
            format!(
                "(function(){{{pre}{REPORT}if(!wanted){{post({{skip:true}});return}}\
var h=function(e){{removeEventListener('error',h,true);delete globalThis[{f}];fail(e&&e.error!==undefined&&e.error!==null?e.error:(e&&e.message)||'Script error')}};\
addEventListener('error',h,true);Object.defineProperty(globalThis,{f},{{value:h,configurable:true}})}})();\n\
if(globalThis[{f}]){{\n{body}\n}}\n\
;(function(){{var h=globalThis[{f}];if(!h)return;removeEventListener('error',h,true);delete globalThis[{f}];{pre}{REPORT}done({{result:null}})}})();",
                f = s(&flag),
                body = files_text(files, ext)
            )
        }
        (Body::Files(files), world) => {
            let body = files_text(files, ext);
            let call = if world == ExecWorld::Isolated {
                format!("(function(chrome,browser){{\n{body}\n}})({sc},{sc})", sc = chrome_scope(ext))
            } else {
                format!("(function(){{\n{body}\n}})()")
            };
            format!(
                "(function(){{{pre}{REPORT}if(!wanted){{post({{skip:true}});return}}\
var go=function(){{try{{{call};done({{result:null}})}}catch(e){{fail(e)}}}};{wait}}})();"
            )
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Registered content scripts

pub fn run_at_of(name: &str) -> Option<RunAt> {
    match name {
        "document_start" => Some(RunAt::DocumentStart),
        "document_end" => Some(RunAt::DocumentEnd),
        "document_idle" => Some(RunAt::DocumentIdle),
        _ => None,
    }
}

pub fn run_at_name(r: RunAt) -> &'static str {
    match r {
        RunAt::DocumentStart => "document_start",
        RunAt::DocumentEnd => "document_end",
        RunAt::DocumentIdle => "document_idle",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredScript {
    pub id: String,
    pub matches: Vec<String>,
    #[serde(default)]
    pub exclude_matches: Vec<String>,
    #[serde(default)]
    pub js: Vec<String>,
    #[serde(default)]
    pub css: Vec<String>,
    #[serde(default)]
    pub all_frames: bool,
    #[serde(default)]
    pub match_origin_as_fallback: bool,
    pub run_at: String,
    /// `ISOLATED` or `MAIN`.
    pub world: String,
    pub persist_across_sessions: bool,
}

fn str_array(v: &Value, what: &str) -> ApiResult<Vec<String>> {
    let a = v.as_array().ok_or_else(|| invalid(&format!("Property '{what}': Value must be an array.")))?;
    a.iter().map(|s| s.as_str().map(String::from).ok_or_else(|| invalid(&format!("Property '{what}': Value must be a string.")))).collect()
}

fn valid_id(id: &str) -> ApiResult<()> {
    if id.is_empty() {
        return Err(ApiError::new("Script's ID must not be empty."));
    }
    if id.starts_with('_') {
        return Err(ApiError::new(format!("Script's ID '{id}' must not start with '_'.")));
    }
    Ok(())
}

impl RegisteredScript {
    /// Builds the script from `raw`, on top of `base` for an update (fields not given keep their value).
    pub fn from_json(raw: &Value, base: Option<&RegisteredScript>) -> ApiResult<RegisteredScript> {
        let id = raw.get("id").and_then(|i| i.as_str()).ok_or_else(|| invalid("Property 'id': Missing required property."))?.to_string();
        valid_id(&id)?;
        let mut sc = base.cloned().unwrap_or(RegisteredScript {
            id: id.clone(),
            matches: vec![],
            exclude_matches: vec![],
            js: vec![],
            css: vec![],
            all_frames: false,
            match_origin_as_fallback: false,
            run_at: "document_idle".into(),
            world: "ISOLATED".into(),
            persist_across_sessions: true,
        });
        let given = |k: &str| raw.get(k).filter(|v| !v.is_null());
        if let Some(v) = given("matches") {
            sc.matches = str_array(v, "matches")?;
        }
        if let Some(v) = given("excludeMatches") {
            sc.exclude_matches = str_array(v, "excludeMatches")?;
        }
        if let Some(v) = given("js") {
            sc.js = str_array(v, "js")?;
        }
        if let Some(v) = given("css") {
            sc.css = str_array(v, "css")?;
        }
        if let Some(b) = given("allFrames").and_then(|v| v.as_bool()) {
            sc.all_frames = b;
        }
        if let Some(b) = given("matchOriginAsFallback").and_then(|v| v.as_bool()) {
            sc.match_origin_as_fallback = b;
        }
        if let Some(r) = given("runAt") {
            let name = r.as_str().filter(|n| run_at_of(n).is_some()).ok_or_else(|| invalid("Property 'runAt': Value must be one of: [document_start, document_end, document_idle]."))?;
            sc.run_at = name.to_string();
        }
        if let Some(w) = given("world") {
            sc.world = match w.as_str() {
                Some("MAIN") => "MAIN".into(),
                Some("ISOLATED") => "ISOLATED".into(),
                _ => return Err(invalid("Property 'world': Value must be one of: [ISOLATED, MAIN].")),
            };
        }
        if let Some(b) = given("persistAcrossSessions").and_then(|v| v.as_bool()) {
            sc.persist_across_sessions = b;
        }
        Ok(sc)
    }

    /// Checks what Chrome checks when a script is registered: patterns, at least one source, files that exist.
    pub fn validate(&self, dir: &Path, ext: &str) -> ApiResult<()> {
        if self.matches.is_empty() {
            return Err(ApiError::new(format!("Script with ID '{}' must specify at least one match pattern.", self.id)));
        }
        for p in self.matches.iter().chain(self.exclude_matches.iter()) {
            if !is_valid_pattern(p) {
                return Err(ApiError::new(format!("Script with ID '{}' has an invalid match pattern '{p}'.", self.id)));
            }
        }
        if self.js.is_empty() && self.css.is_empty() {
            return Err(ApiError::new(format!("Script with ID '{}' must specify at least one js or css file.", self.id)));
        }
        for f in self.js.iter().chain(self.css.iter()) {
            read_extension_file(dir, ext, f)?;
        }
        Ok(())
    }

    /// `RegisteredContentScript` as `getRegisteredContentScripts` reports it.
    pub fn to_chrome(&self) -> Value {
        let mut o = Map::new();
        o.insert("id".into(), json!(self.id));
        o.insert("matches".into(), json!(self.matches));
        if !self.exclude_matches.is_empty() {
            o.insert("excludeMatches".into(), json!(self.exclude_matches));
        }
        if !self.js.is_empty() {
            o.insert("js".into(), json!(self.js));
        }
        if !self.css.is_empty() {
            o.insert("css".into(), json!(self.css));
        }
        o.insert("allFrames".into(), json!(self.all_frames));
        o.insert("matchOriginAsFallback".into(), json!(self.match_origin_as_fallback));
        o.insert("runAt".into(), json!(self.run_at));
        o.insert("world".into(), json!(self.world));
        o.insert("persistAcrossSessions".into(), json!(self.persist_across_sessions));
        Value::Object(o)
    }

    /// The manifest-style script, to reuse frame matching and the injection text.
    pub fn as_content_script(&self) -> ContentScript {
        ContentScript {
            matches: self.matches.clone(),
            exclude_matches: self.exclude_matches.clone(),
            include_globs: vec![],
            exclude_globs: vec![],
            js: self.js.clone(),
            css: self.css.clone(),
            run_at: run_at_of(&self.run_at).unwrap_or(RunAt::DocumentIdle),
            all_frames: self.all_frames,
            match_about_blank: false,
            match_origin_as_fallback: self.match_origin_as_fallback,
            world: if self.world == "MAIN" { World::Main } else { World::Isolated },
        }
    }
}

/// Does a dynamic script apply to the frame? Dynamic scripts also need a host permission for the page (`activeTab` does
/// not count for them).
pub fn dynamic_applies(cs: &ContentScript, frame: &FrameContext, ext: &str, origins: &Access) -> bool {
    let url = if frame.url == "about:blank" || frame.url == "about:srcdoc" || frame.url.starts_with("data:") { frame.fallback_url.unwrap_or(frame.url) } else { frame.url };
    crate::isolation::frame_injectable(ext, frame.url, false) && frame.fallback_url.is_none_or(|u| crate::isolation::frame_injectable(ext, u, false)) && applies(cs, frame) && can_access_url(&Access { permissions: vec![], origins: origins.origins.clone() }, ext, url)
}

/// The plan of a registered script in the shape the injector uses.
pub fn plan_of(ext: &str, index: usize, sc: &RegisteredScript) -> ScriptPlan {
    let cs = sc.as_content_script();
    ScriptPlan { extension_id: ext.into(), index, run_at: cs.run_at, world: cs.world, js: cs.js, css: cs.css }
}

// ---------------------------------------------------------------------------------------------------------------------
// Persistence

/// What is kept per extension.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtScripts {
    #[serde(default)]
    pub content: Vec<RegisteredScript>,
    #[serde(default)]
    pub user: crate::userscripts::UserState,
}

/// Registered content scripts, user scripts and world configurations, in `extension-scripts.json`.
pub struct Scripts {
    store: JsonStore,
    data: HashMap<String, ExtScripts>,
    counter: u64,
}

impl Scripts {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Scripts {
        let store = JsonStore::new(path);
        let data: HashMap<String, ExtScripts> = store.read().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
        Scripts { store, data, counter: 0 }
    }

    pub fn get(&self, ext: &str) -> Option<&ExtScripts> {
        self.data.get(ext)
    }

    pub fn entry(&mut self, ext: &str) -> &mut ExtScripts {
        self.store.request();
        self.data.entry(ext.to_string()).or_default()
    }

    pub fn known_ids(&self) -> Vec<String> {
        self.data.keys().cloned().collect()
    }

    pub fn remove(&mut self, ext: &str) {
        if self.data.remove(ext).is_some() {
            self.store.request();
        }
    }

    /// The extension was unloaded: scripts that do not persist go.
    pub fn unload(&mut self, ext: &str) {
        if let Some(e) = self.data.get_mut(ext) {
            let before = e.content.len();
            e.content.retain(|s| s.persist_across_sessions);
            if e.content.len() != before {
                self.store.request();
            }
        }
    }

    /// A token nobody can guess, for one injection.
    pub fn token(&mut self, ext: &str) -> String {
        use std::hash::{BuildHasher, Hasher};
        self.counter += 1;
        let mut out = String::new();
        for salt in 0..3u64 {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write(ext.as_bytes());
            h.write_u64(self.counter + salt);
            out.push_str(&format!("{:016x}", h.finish()));
        }
        out
    }

    pub fn flush(&mut self) {
        if !self.store.is_dirty() {
            return;
        }
        // Scripts that do not persist stay in memory only.
        let mut v = serde_json::Map::new();
        for (id, e) in &self.data {
            let mut copy = e.clone();
            copy.content.retain(|s| s.persist_across_sessions);
            if let Ok(j) = serde_json::to_value(copy) {
                v.insert(id.clone(), j);
            }
        }
        self.store.flush(&Value::Object(v));
    }

    // ---- chrome.scripting registration ----

    fn ids_filter(raw: &Value) -> ApiResult<Option<Vec<String>>> {
        match raw.get("ids").filter(|v| !v.is_null()) {
            None => Ok(None),
            Some(v) => str_array(v, "ids").map(Some),
        }
    }

    pub fn register(&mut self, ext: &str, dir: &Path, raw: &Value) -> ApiResult<()> {
        let list = raw.as_array().ok_or_else(|| invalid("Value must be an array."))?;
        let mut fresh: Vec<RegisteredScript> = Vec::new();
        for item in list {
            let sc = RegisteredScript::from_json(item, None)?;
            let dup = fresh.iter().any(|s| s.id == sc.id) || self.data.get(ext).is_some_and(|e| e.content.iter().any(|s| s.id == sc.id));
            if dup {
                return Err(ApiError::new(format!("Duplicate script ID '{}'.", sc.id)));
            }
            sc.validate(dir, ext)?;
            fresh.push(sc);
        }
        self.entry(ext).content.extend(fresh);
        Ok(())
    }

    pub fn update(&mut self, ext: &str, dir: &Path, raw: &Value) -> ApiResult<()> {
        let list = raw.as_array().ok_or_else(|| invalid("Value must be an array."))?;
        let mut updated: Vec<RegisteredScript> = Vec::new();
        for item in list {
            let id = item.get("id").and_then(|i| i.as_str()).unwrap_or("");
            let base = self.data.get(ext).and_then(|e| e.content.iter().find(|s| s.id == id)).ok_or_else(|| ApiError::new(format!("Nonexistent script ID '{id}'.")))?;
            let sc = RegisteredScript::from_json(item, Some(base))?;
            sc.validate(dir, ext)?;
            updated.push(sc);
        }
        let e = self.entry(ext);
        for sc in updated {
            if let Some(slot) = e.content.iter_mut().find(|s| s.id == sc.id) {
                *slot = sc;
            }
        }
        Ok(())
    }

    pub fn unregister(&mut self, ext: &str, filter: &Value) -> ApiResult<()> {
        let ids = Self::ids_filter(filter)?;
        let existing: Vec<String> = self.data.get(ext).map(|e| e.content.iter().map(|s| s.id.clone()).collect()).unwrap_or_default();
        if let Some(ids) = &ids {
            if let Some(missing) = ids.iter().find(|i| !existing.contains(i)) {
                return Err(ApiError::new(format!("Nonexistent script ID '{missing}'.")));
            }
        }
        let e = self.entry(ext);
        e.content.retain(|s| ids.as_ref().is_some_and(|ids| !ids.contains(&s.id)));
        Ok(())
    }

    pub fn list(&self, ext: &str, filter: &Value) -> ApiResult<Value> {
        let ids = Self::ids_filter(filter)?;
        let out: Vec<Value> = self
            .data
            .get(ext)
            .map(|e| e.content.iter().filter(|s| ids.as_ref().is_none_or(|ids| ids.contains(&s.id))).map(|s| s.to_chrome()).collect())
            .unwrap_or_default();
        Ok(Value::Array(out))
    }

    pub fn content_of(&self, ext: &str) -> &[RegisteredScript] {
        self.data.get(ext).map(|e| e.content.as_slice()).unwrap_or(&[])
    }
}

pub(crate) fn ids_of(raw: &Value) -> ApiResult<Option<Vec<String>>> {
    Scripts::ids_filter(raw)
}

pub(crate) fn id_ok(id: &str) -> ApiResult<()> {
    valid_id(id)
}

pub(crate) fn strs(v: &Value, what: &str) -> ApiResult<Vec<String>> {
    str_array(v, what)
}

pub(crate) fn invalid_arg(what: &str) -> ApiError {
    invalid(what)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn ext_dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.js"), "window.A=1;").unwrap();
        std::fs::write(d.path().join("a.css"), "p{color:red}").unwrap();
        d
    }

    fn access(origins: &[&str]) -> Access {
        Access { permissions: vec![], origins: origins.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn targets_default_to_the_main_frame_and_reject_mixes() {
        assert_eq!(parse_target(&json!({ "target": { "tabId": 3 } })).unwrap(), Target { tab_id: 3, frames: FrameSelect::Ids(vec![0]) });
        assert_eq!(parse_target(&json!({ "target": { "tabId": 3, "allFrames": true } })).unwrap().frames, FrameSelect::All);
        assert_eq!(parse_target(&json!({ "target": { "tabId": 3, "frameIds": [0, 4] } })).unwrap().frames, FrameSelect::Ids(vec![0, 4]));
        assert_eq!(parse_target(&json!({ "target": { "tabId": 3, "documentIds": ["X"] } })).unwrap().frames, FrameSelect::Documents(vec!["X".into()]));
        assert!(parse_target(&json!({ "target": { "tabId": 3, "allFrames": true, "frameIds": [0] } })).is_err());
        assert!(parse_target(&json!({ "target": { "tabId": 3, "documentIds": ["X"], "allFrames": true } })).is_err());
        assert!(parse_target(&json!({})).is_err());
        assert!(parse_target(&json!({ "target": {} })).is_err());
    }

    #[test]
    fn execute_needs_exactly_func_or_files() {
        let d = ext_dir();
        let t = json!({ "tabId": 1 });
        assert!(parse_execute(d.path(), ID, &json!({ "target": t })).unwrap_err().0.contains("Exactly one of 'func' and 'files'"));
        assert!(parse_execute(d.path(), ID, &json!({ "target": t, "func": "()=>1", "files": ["a.js"] })).is_err());
        assert!(parse_execute(d.path(), ID, &json!({ "target": t, "files": [] })).unwrap_err().0.contains("At least one file"));
        assert!(parse_execute(d.path(), ID, &json!({ "target": t, "files": ["nope.js"] })).unwrap_err().0.contains("Could not load file"));
        assert!(parse_execute(d.path(), ID, &json!({ "target": t, "files": ["../x.js"] })).is_err());
        assert!(parse_execute(d.path(), ID, &json!({ "target": t, "func": "()=>1", "world": "OTHER" })).is_err());
        let (_, spec) = parse_execute(d.path(), ID, &json!({ "target": t, "func": "(a)=>a", "args": [1], "world": "MAIN", "injectImmediately": true })).unwrap();
        assert_eq!(spec.world, ExecWorld::Main);
        assert!(spec.immediate);
        assert_eq!(spec.body, Body::Func { source: "(a)=>a".into(), args: vec![json!(1)] });
        let (_, spec) = parse_execute(d.path(), ID, &json!({ "target": t, "files": ["a.js"] })).unwrap();
        assert!(matches!(spec.body, Body::Files(f) if f[0].code == "window.A=1;"));
    }

    #[test]
    fn css_needs_exactly_css_or_files_and_keys_are_stable() {
        let d = ext_dir();
        let t = json!({ "tabId": 1 });
        assert!(parse_css(d.path(), ID, &json!({ "target": t })).is_err());
        assert!(parse_css(d.path(), ID, &json!({ "target": t, "css": "a{}", "files": ["a.css"] })).is_err());
        let (_, text, k1) = parse_css(d.path(), ID, &json!({ "target": t, "files": ["a.css"] })).unwrap();
        assert_eq!(text, "p{color:red}");
        let (_, _, k2) = parse_css(d.path(), ID, &json!({ "target": t, "css": "p{color:red}" })).unwrap();
        assert_eq!(k1, k2);
        let (_, _, k3) = parse_css(d.path(), ID, &json!({ "target": t, "css": "p{color:red}", "origin": "USER" })).unwrap();
        assert_ne!(k1, k3);
    }

    #[test]
    fn frames_are_planned_with_permissions() {
        let frames = vec![
            FrameDesc { number: 0, url: "https://a.test/".into(), is_main: true },
            FrameDesc { number: 5, url: "https://b.test/x".into(), is_main: false },
            FrameDesc { number: 6, url: "about:blank".into(), is_main: false },
        ];
        let acc = access(&["https://a.test/*"]);
        assert_eq!(plan_frames(&FrameSelect::Ids(vec![0]), 1, ID, &acc, &frames).unwrap(), vec![0]);
        assert!(plan_frames(&FrameSelect::Ids(vec![5]), 1, ID, &acc, &frames).unwrap_err().contains("Cannot access contents"));
        assert!(plan_frames(&FrameSelect::Ids(vec![9]), 1, ID, &acc, &frames).unwrap_err().contains("No frame with id 9 in tab with id 1"));
        assert_eq!(plan_frames(&FrameSelect::All, 1, ID, &acc, &frames).unwrap(), vec![0, 2]);
        assert!(plan_frames(&FrameSelect::All, 1, ID, &access(&["https://z.test/*"]), &frames).is_err());
        let all = access(&["<all_urls>"]);
        assert_eq!(plan_frames(&FrameSelect::All, 1, ID, &all, &frames).unwrap(), vec![0, 1, 2]);
    }

    #[test]
    fn restricted_pages_are_refused_even_with_all_urls() {
        let all = access(&["<all_urls>"]);
        assert!(frame_access_error(&all, ID, "chrome://settings", "").unwrap().contains("chrome://"));
        assert!(frame_access_error(&all, ID, "signet://app/x", "").is_some());
        assert!(frame_access_error(&all, ID, "https://chromewebstore.google.com/detail/x", "").unwrap().contains("gallery"));
        assert!(frame_access_error(&all, ID, "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/p.html", "").is_some());
        assert!(frame_access_error(&access(&[]), ID, &format!("chrome-extension://{ID}/p.html"), "").is_none());
        assert!(frame_access_error(&Access { permissions: vec!["activeTab".into()], origins: vec![] }, ID, "https://x.test/", "").is_none());
    }

    #[test]
    fn results_use_chromes_shape() {
        let r = vec![
            FrameResult { frame_id: 0, document_id: "D".into(), result: Some(json!(3)), error: None },
            FrameResult { frame_id: 2, document_id: "E".into(), result: None, error: Some("boom".into()) },
        ];
        assert_eq!(results_json(&r), json!([{ "frameId": 0, "documentId": "D", "result": 3 }, { "frameId": 2, "documentId": "E", "error": { "message": "boom" } }]));
    }

    #[test]
    fn registration_roundtrip_and_errors() {
        let d = ext_dir();
        let data = tempfile::tempdir().unwrap();
        let mut s = Scripts::new(data.path().join("s.json"));
        s.register(ID, d.path(), &json!([{ "id": "one", "matches": ["https://a.test/*"], "js": ["a.js"] }, { "id": "two", "matches": ["<all_urls>"], "css": ["a.css"], "runAt": "document_start", "persistAcrossSessions": false, "world": "MAIN" }])).unwrap();
        assert!(s.register(ID, d.path(), &json!([{ "id": "one", "matches": ["<all_urls>"], "js": ["a.js"] }])).unwrap_err().0.contains("Duplicate script ID 'one'"));
        assert!(s.register(ID, d.path(), &json!([{ "id": "_x", "matches": ["<all_urls>"], "js": ["a.js"] }])).is_err());
        assert!(s.register(ID, d.path(), &json!([{ "id": "n", "matches": ["bad"], "js": ["a.js"] }])).is_err());
        assert!(s.register(ID, d.path(), &json!([{ "id": "n", "matches": ["<all_urls>"] }])).is_err());
        assert!(s.register(ID, d.path(), &json!([{ "id": "n", "matches": ["<all_urls>"], "js": ["gone.js"] }])).is_err());
        // atomic: a bad second entry registers nothing
        assert!(s.register(ID, d.path(), &json!([{ "id": "ok", "matches": ["<all_urls>"], "js": ["a.js"] }, { "id": "bad" }])).is_err());
        assert_eq!(s.content_of(ID).len(), 2);
        let all = s.list(ID, &json!({})).unwrap();
        assert_eq!(all[0]["runAt"], "document_idle");
        assert_eq!(all[0]["world"], "ISOLATED");
        assert_eq!(all[0]["persistAcrossSessions"], true);
        assert_eq!(all[1]["world"], "MAIN");
        assert_eq!(s.list(ID, &json!({ "ids": ["two"] })).unwrap().as_array().unwrap().len(), 1);
        s.update(ID, d.path(), &json!([{ "id": "one", "runAt": "document_end", "excludeMatches": ["https://a.test/no"] }])).unwrap();
        let one = &s.list(ID, &json!({ "ids": ["one"] })).unwrap()[0];
        assert_eq!((one["runAt"].clone(), one["js"][0].clone()), (json!("document_end"), json!("a.js")));
        assert!(s.update(ID, d.path(), &json!([{ "id": "zzz" }])).unwrap_err().0.contains("Nonexistent script ID 'zzz'"));
        assert!(s.unregister(ID, &json!({ "ids": ["zzz"] })).is_err());
        s.unregister(ID, &json!({ "ids": ["one"] })).unwrap();
        assert_eq!(s.content_of(ID).len(), 1);
        s.unregister(ID, &json!({})).unwrap();
        assert!(s.content_of(ID).is_empty());
    }

    #[test]
    fn only_persistent_scripts_survive_a_restart() {
        let d = ext_dir();
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("s.json");
        let mut s = Scripts::new(&path);
        s.register(ID, d.path(), &json!([{ "id": "keep", "matches": ["<all_urls>"], "js": ["a.js"] }, { "id": "drop", "matches": ["<all_urls>"], "js": ["a.js"], "persistAcrossSessions": false }])).unwrap();
        s.flush();
        let again = Scripts::new(&path);
        assert_eq!(again.content_of(ID).iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["keep"]);
        s.unload(ID);
        assert_eq!(s.content_of(ID).len(), 1);
    }

    #[test]
    fn dynamic_scripts_need_host_permission_and_a_matching_frame() {
        let sc = RegisteredScript::from_json(&json!({ "id": "a", "matches": ["https://a.test/*"], "js": ["a.js"], "allFrames": true }), None).unwrap();
        let cs = sc.as_content_script();
        let f = FrameContext { url: "https://a.test/x", is_main_frame: false, fallback_url: None };
        assert!(dynamic_applies(&cs, &f, ID, &access(&["https://a.test/*"])));
        assert!(!dynamic_applies(&cs, &f, ID, &access(&["https://b.test/*"])));
        let only_active = Access { permissions: vec!["activeTab".into()], origins: vec![] };
        assert!(!dynamic_applies(&cs, &f, ID, &only_active));
    }

    #[test]
    fn generated_javascript_is_free_of_long_dashes_and_names_the_channel() {
        let spec = ExecSpec { world: ExecWorld::Isolated, body: Body::Func { source: "()=>1".into(), args: vec![] }, immediate: false, documents: None };
        let js = build_js(&spec, ID, "tok");
        assert!(js.contains(RESULT_CHANNEL) && js.contains("\"tok\"") && js.contains("__signetContent"));
        assert!(!js.contains('\u{2014}') && !js.contains('\u{2013}'));
    }
}
