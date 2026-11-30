//! Security rules of the extension runtime, as pure functions (no CEF): the isolated worlds model, who may call what,
//! `web_accessible_resources` and the page CSP, navigation limits. The app glue (`signet-app` `phase3/extensions`) and the
//! web layer call these; see the README section "Isolation".

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::context_kind::{ContextKind, PageType};
use crate::contentscripts::glob_matches;
use crate::manifest::Manifest;
use crate::urlmatch::{pattern_covers, url_as_pattern};

// ---------------------------------------------------------------------------------------------------------------------
// Worlds

/// Which isolated world a script runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorldTag {
    /// The page's own world (`world: "MAIN"`): no `chrome`, no bridge.
    Main,
    /// The extension's content script world (`ISOLATED`).
    Isolated,
    /// A user script world (`USER_SCRIPT`) with its optional `worldId`.
    User(Option<String>),
}

const TAG_OPEN: &str = "/*@signet-world:";

/// Marks the program of an injection with its world (the host's `Injection` has no field for it).
pub fn tag_js(world: &WorldTag, js: &str) -> String {
    let t = match world {
        WorldTag::Main => "main".to_string(),
        WorldTag::Isolated => "isolated".to_string(),
        WorldTag::User(id) => format!("user:{}", hex(id.as_deref().unwrap_or("").as_bytes())),
    };
    format!("{TAG_OPEN}{t}*/{js}")
}

/// Reads the mark back: the world and the program without it. Untagged programs are `Isolated` (the safe default).
pub fn split_tag(js: &str) -> (WorldTag, &str) {
    let Some(rest) = js.strip_prefix(TAG_OPEN) else { return (WorldTag::Isolated, js) };
    let Some((t, body)) = rest.split_once("*/") else { return (WorldTag::Isolated, js) };
    let world = match t {
        "main" => WorldTag::Main,
        "isolated" => WorldTag::Isolated,
        u => match u.strip_prefix("user:") {
            Some(h) => WorldTag::User(Some(unhex(h)).filter(|s| !s.is_empty())),
            None => WorldTag::Isolated,
        },
    };
    (world, body)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> String {
    let bytes: Vec<u8> = (0..s.len() / 2).filter_map(|i| u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()).collect();
    String::from_utf8(bytes).unwrap_or_default()
}

/// Kind of an isolated world as the web layer names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorldKind {
    ContentScript,
    UserScript(Option<String>),
}

/// `signet:cs:<ext>` or `signet:us:<ext>:<hex world id>`: the name of the CDP world of an extension.
pub fn world_name(ext: &str, kind: &WorldKind) -> String {
    match kind {
        WorldKind::ContentScript => format!("signet:cs:{ext}"),
        WorldKind::UserScript(id) => format!("signet:us:{ext}:{}", hex(id.as_deref().unwrap_or("").as_bytes())),
    }
}

/// Inverse of [`world_name`]. `None` for anything that is not one of ours.
pub fn parse_world(name: &str) -> Option<(String, WorldKind)> {
    let rest = name.strip_prefix("signet:")?;
    let (kind, rest) = rest.split_once(':')?;
    match kind {
        "cs" if crate::id::is_valid_id(rest) => Some((rest.to_string(), WorldKind::ContentScript)),
        "us" => {
            let (ext, id) = rest.split_once(':')?;
            crate::id::is_valid_id(ext).then(|| (ext.to_string(), WorldKind::UserScript(Some(unhex(id)).filter(|s| !s.is_empty()))))
        }
        _ => None,
    }
}

/// The world a bridge message came from, as a context kind.
pub fn context_kind_of(kind: &WorldKind) -> ContextKind {
    match kind {
        WorldKind::ContentScript => ContextKind::ContentScript,
        WorldKind::UserScript(_) => ContextKind::UserScript,
    }
}

/// `/*@world:NAME*/` in front of a program makes the web layer run it in that isolated world instead of the main world.
pub fn route(world: &str, js: &str) -> String {
    format!("/*@world:{world}*/{js}")
}

/// Which bridge methods a context may call. Chrome gives content scripts only `runtime`, `storage`, `i18n`, `extension`
/// and `dom`; a user script gets nothing but its own messaging; a web page gets its externally_connectable messaging only.
/// Internal methods start with `__` or `runtime.__`.
pub fn method_allowed(kind: ContextKind, method: &str) -> bool {
    match kind {
        ContextKind::Worker | ContextKind::ExtensionPage => true,
        ContextKind::ContentScript => {
            if method == "__installed" || method == "__listen" || method == "__unlisten" || method == "declarativeContent.__css" {
                return true;
            }
            let top = method.split('.').next().unwrap_or("");
            matches!(top, "runtime" | "storage" | "i18n" | "extension" | "dom") && method.contains('.')
        }
        ContextKind::UserScript => matches!(method, "runtime.sendMessage" | "runtime.connect" | "runtime.__reply" | "runtime.__portPost" | "runtime.__portClose" | "runtime.__accept" | "runtime.__decline"),
        // A web page: only externally_connectable messaging (the manifest decides which pages in the dispatcher).
        ContextKind::WebPage => matches!(method, "runtime.sendMessage" | "runtime.connect" | "runtime.__reply" | "runtime.__portPost" | "runtime.__portClose" | "runtime.__accept" | "runtime.__decline"),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Envelope of isolated messages

/// Method name of the envelope the app wraps around a call from an isolated world.
pub const ENVELOPE_METHOD: &str = "__ext";

/// A secret of this process. Messages that come from an isolated world carry it; the main world of a page never knows it,
/// so a page cannot forge an envelope even if it can post on the same channel.
pub fn key() -> &'static str {
    static KEY: OnceLock<String> = OnceLock::new();
    KEY.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        let mut out = String::new();
        for i in 0..4u32 {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
            h.write_u32(std::process::id() ^ i);
            out.push_str(&format!("{:016x}", h.finish()));
        }
        out
    })
}

/// `[extension id, context id, method, args, key, world kind]` wrapped in a `__ext` call.
pub fn envelope(id: &str, ext: &str, ctx_id: &str, method: &str, args: &Value, kind: ContextKind) -> Value {
    json!({ "id": id, "method": ENVELOPE_METHOD, "args": [ext, ctx_id, method, args, key(), kind_str(kind)] })
}

fn kind_str(k: ContextKind) -> &'static str {
    match k {
        ContextKind::UserScript => "user_script",
        _ => "content_script",
    }
}

/// What a valid envelope says.
#[derive(Debug, Clone, PartialEq)]
pub struct Opened {
    pub ext: String,
    pub ctx_id: String,
    pub method: String,
    pub args: Value,
    pub kind: ContextKind,
}

/// Reads an envelope. `None` when it is not one, when the key is wrong (a page forged it) or when the context kind may not
/// call that method.
pub fn open_envelope(method: &str, args: &Value) -> Option<Opened> {
    if method != ENVELOPE_METHOD {
        return None;
    }
    let a = args.as_array()?;
    if a.get(4)?.as_str()? != key() {
        return None;
    }
    let kind = if a.get(5)?.as_str()? == "user_script" { ContextKind::UserScript } else { ContextKind::ContentScript };
    let inner = a.get(2)?.as_str()?.to_string();
    if !method_allowed(kind, &inner) {
        return None;
    }
    Some(Opened { ext: a.first()?.as_str()?.to_string(), ctx_id: a.get(1)?.as_str()?.to_string(), method: inner, args: a.get(3).cloned().unwrap_or_else(|| json!([])), kind })
}

// ---------------------------------------------------------------------------------------------------------------------
// Frames an extension may script

/// Is this URL one of an extension page (`chrome-extension://` or the `signet-extension://` alias)?
pub fn is_extension_url(url: &str) -> bool {
    let l = url.get(..19).unwrap_or("").to_ascii_lowercase();
    l == "chrome-extension://" || l == "signet-extension://"
}

/// File URLs are scripted only when the user allowed the extension ("Allow access to file URLs").
fn file_access() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(Default::default)
}

/// `chrome.extension.isAllowedFileSchemeAccess` and the gate of `file://` injection.
pub fn file_scheme_allowed(ext: &str) -> bool {
    file_access().lock().map(|s| s.contains(ext)).unwrap_or(false)
}

pub fn set_file_scheme_allowed(ext: &str, allowed: bool) {
    if let Ok(mut s) = file_access().lock() {
        if allowed {
            s.insert(ext.to_string());
        } else {
            s.remove(ext);
        }
    }
}

/// Replaces the whole set (loaded from the user's settings at startup).
pub fn load_file_scheme_allowed(ids: impl IntoIterator<Item = String>) {
    if let Ok(mut s) = file_access().lock() {
        *s = ids.into_iter().collect();
    }
}

pub fn file_scheme_allowed_list() -> Vec<String> {
    let mut v: Vec<String> = file_access().lock().map(|s| s.iter().cloned().collect()).unwrap_or_default();
    v.sort();
    v
}

/// May extension `ext` inject scripts in a frame at `url`? Pages of extensions are never injectable by content scripts
/// (`own` is only for `scripting.executeScript` on the extension's own pages); `file:` needs the user's toggle.
pub fn frame_injectable(ext: &str, url: &str, own_pages: bool) -> bool {
    if is_extension_url(url) {
        return own_pages && url.get(19..).is_some_and(|r| r.starts_with(ext));
    }
    if url.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) {
        return file_scheme_allowed(ext);
    }
    true
}

/// Chrome's message for `javascript:` URLs given to `tabs.update`, `tabs.create` and `windows.create`.
pub const JAVASCRIPT_URL_ERROR: &str = "I'm sorry. I'm afraid I can't do that.";

/// Checks a URL an extension asks the browser to open or navigate to.
pub fn check_extension_navigation(url: &str) -> Result<(), String> {
    let t = url.trim_start_matches(|c: char| c.is_ascii_control() || c.is_whitespace());
    // Browsers drop tabs and newlines inside the scheme: "java\nscript:" is still a javascript URL.
    let squashed: String = t.chars().filter(|c| !c.is_ascii_control()).take(11).collect::<String>().to_ascii_lowercase();
    if squashed.starts_with("javascript:") {
        return Err(JAVASCRIPT_URL_ERROR.to_string());
    }
    Ok(())
}

/// Pairs each frame of the isolated worlds (DevTools ids) with the frame of the engine (CEF ids) it most likely is, to
/// give `scripting` results the frame numbers the extension knows from `webNavigation`. Both lists are `(url, is main)` in
/// document order; the main frame matches the main frame, the others match by URL, in order among equal URLs.
pub fn match_frames(cef: &[(String, bool)], isolated: &[(String, bool)]) -> Vec<Option<usize>> {
    isolated
        .iter()
        .enumerate()
        .map(|(i, (url, is_main))| {
            if *is_main {
                return cef.iter().position(|c| c.1);
            }
            let nth = isolated[..i].iter().filter(|p| !p.1 && p.0 == *url).count();
            cef.iter().enumerate().filter(|(_, c)| !c.1 && c.0 == *url).nth(nth).map(|(j, _)| j)
        })
        .collect()
}

/// The URLs an extension call asks the browser to open or navigate to (`tabs.create`, `tabs.update`, `windows.create`),
/// wherever the call puts them: a property object first or second, a string or a list.
pub fn navigation_urls(method: &str, args: &Value) -> Vec<String> {
    if !matches!(method, "tabs.create" | "tabs.update" | "windows.create") {
        return vec![];
    }
    let mut out = Vec::new();
    for a in args.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        match a.get("url") {
            Some(Value::String(u)) => out.push(u.clone()),
            Some(Value::Array(l)) => out.extend(l.iter().filter_map(|u| u.as_str().map(String::from))),
            _ => {}
        }
    }
    out
}

/// Refuses a call that would navigate a tab to a `javascript:` URL (it would run code in the page with the extension's
/// say-so). `Err` holds Chrome's message.
pub fn screen_call(method: &str, args: &Value) -> Result<(), String> {
    navigation_urls(method, args).iter().try_for_each(|u| check_extension_navigation(u))
}

// ---------------------------------------------------------------------------------------------------------------------
// Pages of extensions: web accessible resources, CSP

/// Who asked for an extension file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Initiator {
    /// The app itself (address bar, a view it opened).
    Browser,
    /// A document at this URL (a sub resource, a frame, a link, a fetch).
    Frame(String),
    /// Nothing is known: never trusted.
    Unknown,
}

/// The origin of a page URL as a match pattern target (`https://host:port/`).
fn origin_target(url: &str) -> Option<String> {
    let p = url_as_pattern(url)?;
    let (scheme, rest) = p.split_once("://")?;
    let host = rest.split('/').next()?;
    Some(format!("{scheme}://{host}/"))
}

/// The extension id of an initiator that is an extension page.
pub fn initiator_extension(initiator: &Initiator) -> Option<String> {
    let Initiator::Frame(u) = initiator else { return None };
    if !is_extension_url(u) {
        return None;
    }
    let rest = u.get(19..)?;
    let id = rest.split(['/', '?', '#']).next()?;
    crate::id::is_valid_id(id).then(|| id.to_string())
}

/// Is `rel` (no leading slash) reachable by `initiator` through `web_accessible_resources`? Browser and own pages are
/// decided before, by the caller.
pub fn web_accessible(manifest: &Manifest, rel: &str, initiator: &Initiator) -> bool {
    let Initiator::Frame(url) = initiator else { return false };
    let other_ext = initiator_extension(initiator);
    let list = manifest.raw.get("web_accessible_resources").and_then(|w| w.as_array()).cloned().unwrap_or_default();
    let strs = |v: Option<&Value>| -> Vec<String> { v.and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default() };
    for entry in &list {
        if manifest.manifest_version == 2 {
            // MV2: a list of paths open to every page.
            if entry.as_str().is_some_and(|g| glob_matches(g.trim_start_matches('/'), rel)) {
                return true;
            }
            continue;
        }
        if !strs(entry.get("resources")).iter().any(|g| glob_matches(g.trim_start_matches('/'), rel)) {
            continue;
        }
        if let Some(other) = &other_ext {
            if strs(entry.get("extension_ids")).iter().any(|e| e == "*" || e == other) {
                return true;
            }
        } else if let Some(target) = origin_target(url) {
            if strs(entry.get("matches")).iter().any(|m| pattern_covers(m, &target)) {
                return true;
            }
        }
    }
    false
}

/// Do any `web_accessible_resources` groups that cover `rel` ask for a dynamic URL?
pub fn uses_dynamic_url(manifest: &Manifest, rel: &str) -> bool {
    manifest.raw.get("web_accessible_resources").and_then(|w| w.as_array()).is_some_and(|list| {
        list.iter().any(|e| {
            e.get("use_dynamic_url").and_then(|v| v.as_bool()) == Some(true)
                && e.get("resources").and_then(|r| r.as_array()).is_some_and(|r| r.iter().filter_map(|g| g.as_str()).any(|g| glob_matches(g.trim_start_matches('/'), rel)))
        })
    })
}

/// The session id of an extension for `use_dynamic_url` resources: 32 characters `a` to `p`, different every run.
pub fn dynamic_id(ext: &str) -> String {
    let mut h = Sha256::new();
    h.update(key().as_bytes());
    h.update(ext.as_bytes());
    h.finalize().iter().take(16).flat_map(|b| [(b'a' + (b >> 4)) as char, (b'a' + (b & 15)) as char]).collect()
}

/// Is `rel` a sandboxed page (`sandbox.pages`)?
pub fn is_sandbox_page(manifest: &Manifest, rel: &str) -> bool {
    manifest.raw.get("sandbox").and_then(|s| s.get("pages")).and_then(|p| p.as_array()).is_some_and(|p| p.iter().filter_map(|g| g.as_str()).any(|g| glob_matches(g.trim_start_matches('/'), rel)))
}

const MV3_PAGES: &str = "script-src 'self' 'wasm-unsafe-eval' 'inline-speculation-rules'; object-src 'self';";
const MV2_PAGES: &str = "script-src 'self' blob: filesystem:; object-src 'self' blob: filesystem:;";
const SANDBOX_PREFIX: &str = "sandbox allow-scripts allow-forms allow-popups allow-modals;";
const SANDBOX_DEFAULT: &str = "sandbox allow-scripts allow-forms allow-popups allow-modals; script-src 'self' 'unsafe-inline' 'unsafe-eval'; child-src 'self';";

/// MV3 refuses a CSP whose `script-src` allows more than the extension's own files (no remote code, no `eval`).
fn mv3_policy_ok(csp: &str) -> bool {
    csp.split(';').map(str::trim).filter(|d| d.starts_with("script-src") || d.starts_with("default-src") || d.starts_with("worker-src")).all(|d| {
        d.split_whitespace().skip(1).all(|t| matches!(t, "'self'" | "'none'" | "'wasm-unsafe-eval'" | "'inline-speculation-rules'") || t.starts_with("http://localhost") || t.starts_with("http://127.0.0.1"))
    })
}

/// The `Content-Security-Policy` an extension page is served with.
pub fn page_csp(manifest: &Manifest, rel: &str) -> String {
    let raw = manifest.raw.get("content_security_policy");
    let mv3 = manifest.manifest_version >= 3;
    if is_sandbox_page(manifest, rel) {
        let custom = if mv3 { raw.and_then(|c| c.get("sandbox")).and_then(|s| s.as_str()) } else { manifest.raw.get("sandbox").and_then(|s| s.get("content_security_policy")).and_then(|s| s.as_str()) };
        return match custom {
            Some(c) if c.trim_start().starts_with("sandbox") => c.to_string(),
            Some(c) => format!("{SANDBOX_PREFIX} {c}"),
            None => SANDBOX_DEFAULT.to_string(),
        };
    }
    let custom = if mv3 { raw.and_then(|c| c.get("extension_pages")).and_then(|s| s.as_str()) } else { raw.and_then(|c| c.as_str()) };
    match custom {
        Some(c) if !mv3 || mv3_policy_ok(c) => c.to_string(),
        _ if mv3 => MV3_PAGES.to_string(),
        _ => MV2_PAGES.to_string(),
    }
}

/// The CSP of the generated background page that stands in for a service worker: the page CSP plus `'unsafe-eval'` in
/// `script-src`, because the `importScripts` emulation evaluates the files it loads. Residual risk: code of the
/// extension itself may use `eval` there, which a real service worker forbids.
pub fn background_page_csp(manifest: &Manifest) -> String {
    page_csp(manifest, "_generated_background_page.html")
        .split(';')
        .map(|d| if d.trim_start().starts_with("script-src") && !d.contains("'unsafe-eval'") { format!("{} 'unsafe-eval'", d.trim_end()) } else { d.to_string() })
        .collect::<Vec<_>>()
        .join(";")
}

fn policy_value(manifest: &Manifest, key: &str, allowed: &[&str]) -> Option<String> {
    let v = manifest.raw.get(key)?.get("value")?.as_str()?;
    allowed.contains(&v).then(|| v.to_string())
}

/// Headers of an extension HTML page: CSP, and COEP and COOP when the manifest declares them. Sandboxed pages get the
/// sandbox CSP only.
pub fn page_headers(manifest: &Manifest, rel: &str) -> Vec<(String, String)> {
    let mut h = vec![("Content-Security-Policy".to_string(), page_csp(manifest, rel))];
    if !is_sandbox_page(manifest, rel) {
        if let Some(v) = policy_value(manifest, "cross_origin_embedder_policy", &["require-corp", "credentialless", "unsafe-none"]) {
            h.push(("Cross-Origin-Embedder-Policy".into(), v));
        }
        if let Some(v) = policy_value(manifest, "cross_origin_opener_policy", &["same-origin", "same-origin-allow-popups", "unsafe-none"]) {
            h.push(("Cross-Origin-Opener-Policy".into(), v));
        }
    }
    h
}

/// `Access-Control-Allow-Origin` for a request that was already allowed: the exact origin of the requester, never `*`.
pub fn cors_headers(request_origin: &str) -> Vec<(String, String)> {
    if request_origin.is_empty() {
        return vec![];
    }
    vec![("Access-Control-Allow-Origin".into(), request_origin.to_string()), ("Vary".into(), "Origin".into())]
}

// ---------------------------------------------------------------------------------------------------------------------
// Page types

/// What an extension page is, from where it is shown.
pub fn page_type(manifest: &Manifest, rel: &str, is_popup: bool, is_offscreen: bool, is_side_panel: bool) -> PageType {
    if is_sandbox_page(manifest, rel) {
        PageType::Sandbox
    } else if is_popup {
        PageType::Popup
    } else if is_offscreen {
        PageType::Offscreen
    } else if is_side_panel {
        PageType::SidePanel
    } else if manifest.options_page.as_deref().is_some_and(|o| o.trim_start_matches('/') == rel) {
        PageType::Options
    } else {
        PageType::Tab
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "abcdefghijklmnopabcdefghijklmnop";
    const OTHER: &str = "ponmlkjihgfedcbaponmlkjihgfedcba";

    fn mv3(extra: Value) -> Manifest {
        let mut v = json!({ "manifest_version": 3, "name": "T", "version": "1" });
        for (k, val) in extra.as_object().cloned().unwrap_or_default() {
            v[k] = val;
        }
        Manifest::from_value(v).unwrap()
    }

    fn web(u: &str) -> Initiator {
        Initiator::Frame(u.to_string())
    }

    #[test]
    fn world_tags_round_trip() {
        for w in [WorldTag::Main, WorldTag::Isolated, WorldTag::User(None), WorldTag::User(Some("my world".into()))] {
            let tagged = tag_js(&w, "go();");
            assert_eq!(split_tag(&tagged), (w, "go();"));
        }
        assert_eq!(split_tag("go();"), (WorldTag::Isolated, "go();"));
        assert_eq!(split_tag("/*@signet-world:what*/x").0, WorldTag::Isolated);
    }

    #[test]
    fn world_names_round_trip_and_reject_foreign_names() {
        let n = world_name(ID, &WorldKind::ContentScript);
        assert_eq!(parse_world(&n), Some((ID.to_string(), WorldKind::ContentScript)));
        let u = world_name(ID, &WorldKind::UserScript(Some("a*/b".into())));
        assert!(!u.contains("*/"));
        assert_eq!(parse_world(&u), Some((ID.to_string(), WorldKind::UserScript(Some("a*/b".into())))));
        assert_eq!(parse_world(&world_name(ID, &WorldKind::UserScript(None))), Some((ID.to_string(), WorldKind::UserScript(None))));
        assert!(parse_world("signet:cs:short").is_none() && parse_world("other").is_none() && parse_world("signet:x:abc").is_none());
        assert_eq!(context_kind_of(&WorldKind::ContentScript), ContextKind::ContentScript);
        assert_eq!(route("w", "x();"), "/*@world:w*/x();");
    }

    #[test]
    fn content_scripts_only_reach_their_namespaces() {
        let ok = |m: &str| method_allowed(ContextKind::ContentScript, m);
        assert!(ok("runtime.sendMessage") && ok("runtime.__portPost") && ok("storage.local.get") && ok("i18n.getMessage") && ok("dom.openOrClosedShadowRoot") && ok("__listen"));
        for bad in ["tabs.query", "cookies.getAll", "history.search", "scripting.executeScript", "notifications.create", "permissions.request", "tabs", "runtime", "windows.create", "__ext"] {
            assert!(!ok(bad), "{bad}");
        }
        assert!(method_allowed(ContextKind::Worker, "tabs.query") && method_allowed(ContextKind::ExtensionPage, "cookies.getAll"));
        assert!(method_allowed(ContextKind::WebPage, "runtime.sendMessage") && !method_allowed(ContextKind::WebPage, "storage.local.get") && !method_allowed(ContextKind::WebPage, "__listen"));
        assert!(method_allowed(ContextKind::UserScript, "runtime.sendMessage") && !method_allowed(ContextKind::UserScript, "storage.local.get"));
    }

    #[test]
    fn envelopes_need_the_secret_key_and_an_allowed_method() {
        let e = envelope("c1", ID, "ctx", "runtime.sendMessage", &json!(["hi"]), ContextKind::ContentScript);
        let args = &e["args"];
        let o = open_envelope(e["method"].as_str().unwrap(), args).unwrap();
        assert_eq!((o.ext.as_str(), o.ctx_id.as_str(), o.method.as_str(), o.kind), (ID, "ctx", "runtime.sendMessage", ContextKind::ContentScript));
        // A page that knows the shape but not the key.
        let forged = json!([ID, "ctx", "runtime.sendMessage", [], "guess", "content_script"]);
        assert!(open_envelope("__ext", &forged).is_none());
        // The right key does not widen what a content script may call.
        let wide = envelope("c2", ID, "ctx", "tabs.query", &json!([{}]), ContextKind::ContentScript);
        assert!(open_envelope("__ext", &wide["args"]).is_none());
        assert!(open_envelope("tabs.query", &json!([])).is_none());
        assert_eq!(key(), key());
        assert!(key().len() >= 64);
    }

    #[test]
    fn extension_pages_and_files_are_not_injectable() {
        assert!(frame_injectable(ID, "https://x.test/", false));
        assert!(!frame_injectable(ID, &format!("chrome-extension://{OTHER}/a.html"), false));
        assert!(!frame_injectable(ID, &format!("chrome-extension://{OTHER}/a.html"), true));
        assert!(!frame_injectable(ID, &format!("chrome-extension://{ID}/a.html"), false));
        assert!(frame_injectable(ID, &format!("chrome-extension://{ID}/a.html"), true));
        assert!(!frame_injectable(ID, &format!("signet-extension://{OTHER}/a.html"), true));
        let ext = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz";
        assert!(!frame_injectable(ext, "file:///tmp/a.html", false));
        set_file_scheme_allowed(ext, true);
        assert!(file_scheme_allowed(ext) && frame_injectable(ext, "FILE:///tmp/a.html", false));
        assert_eq!(file_scheme_allowed_list(), vec![ext.to_string()]);
        set_file_scheme_allowed(ext, false);
        assert!(!file_scheme_allowed(ext));
    }

    #[test]
    fn isolated_frames_are_paired_with_engine_frames_by_url_and_order() {
        let f = |u: &str, m: bool| (u.to_string(), m);
        let cef = [f("https://a.test/", true), f("https://x.test/", false), f("https://x.test/", false), f("https://y.test/", false)];
        let iso_frames = [f("https://a.test/", true), f("https://y.test/", false), f("https://x.test/", false), f("https://x.test/", false), f("https://gone.test/", false)];
        assert_eq!(match_frames(&cef, &iso_frames), vec![Some(0), Some(3), Some(1), Some(2), None]);
        assert_eq!(match_frames(&[], &iso_frames), vec![None; 5]);
    }

    #[test]
    fn javascript_urls_are_refused_even_when_disguised() {
        for bad in ["javascript:alert(1)", "JavaScript:alert(1)", "  javascript:x", "java\nscript:x", "\tjavascript:x", "java\tscr\nipt:x"] {
            assert_eq!(check_extension_navigation(bad), Err(JAVASCRIPT_URL_ERROR.to_string()), "{bad:?}");
        }
        for ok in ["https://x.test/", "about:blank", "chrome-extension://a/b.html", "data:text/html,hi", "page.html", "https://x.test/?u=javascript:1"] {
            assert!(check_extension_navigation(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn calls_that_navigate_to_javascript_urls_are_screened() {
        let bad = [
            ("tabs.update", json!([{ "url": "javascript:alert(1)" }])),
            ("tabs.update", json!([5, { "url": "JavaScript:alert(1)" }])),
            ("tabs.create", json!([{ "url": "java\nscript:1" }])),
            ("windows.create", json!([{ "url": ["https://ok.test/", "javascript:1"] }])),
        ];
        for (m, a) in bad {
            assert_eq!(screen_call(m, &a), Err(JAVASCRIPT_URL_ERROR.to_string()), "{m} {a}");
        }
        for (m, a) in [("tabs.update", json!([{ "url": "https://x.test/" }])), ("tabs.update", json!([{ "muted": true }])), ("tabs.query", json!([{ "url": "javascript:1" }])), ("tabs.create", json!([]))] {
            assert!(screen_call(m, &a).is_ok(), "{m} {a}");
        }
    }

    #[test]
    fn web_accessible_resources_follow_the_initiator() {
        let m = mv3(json!({ "web_accessible_resources": [
            { "resources": ["img/*"], "matches": ["https://example.com/*"] },
            { "resources": ["shared.js"], "extension_ids": [OTHER] },
            { "resources": ["any.js"], "extension_ids": ["*"] },
            { "resources": ["nothing.js"] }
        ] }));
        assert!(web_accessible(&m, "img/a.png", &web("https://example.com/page?q=1")));
        assert!(!web_accessible(&m, "img/a.png", &web("https://evil.test/")));
        assert!(!web_accessible(&m, "img/a.png", &web("https://example.com.evil.test/")));
        assert!(!web_accessible(&m, "popup.html", &web("https://example.com/")));
        // Without an initiator nothing is accessible (the old rule treated an empty referrer as "own").
        assert!(!web_accessible(&m, "img/a.png", &Initiator::Unknown) && !web_accessible(&m, "img/a.png", &Initiator::Browser));
        assert!(web_accessible(&m, "shared.js", &web(&format!("chrome-extension://{OTHER}/x.html"))));
        assert!(!web_accessible(&m, "shared.js", &web("https://example.com/")));
        assert!(web_accessible(&m, "any.js", &web(&format!("signet-extension://{OTHER}/x.html"))));
        assert!(!web_accessible(&m, "nothing.js", &web("https://example.com/")));
        assert!(!web_accessible(&m, "img/a.png", &web(&format!("chrome-extension://{OTHER}/x.html"))));
    }

    #[test]
    fn mv2_resources_are_open_to_every_page() {
        let m = Manifest::from_value(json!({ "manifest_version": 2, "name": "T", "version": "1", "web_accessible_resources": ["img/*"] })).unwrap();
        assert!(web_accessible(&m, "img/a.png", &web("https://anything.test/")));
        assert!(!web_accessible(&m, "secret.js", &web("https://anything.test/")));
        assert!(!web_accessible(&m, "img/a.png", &Initiator::Unknown));
    }

    #[test]
    fn dynamic_urls_are_flagged_and_ids_look_like_extension_ids() {
        let m = mv3(json!({ "web_accessible_resources": [{ "resources": ["a/*"], "matches": ["<all_urls>"], "use_dynamic_url": true }, { "resources": ["b.png"], "matches": ["<all_urls>"] }] }));
        assert!(uses_dynamic_url(&m, "a/x.png") && !uses_dynamic_url(&m, "b.png"));
        let d = dynamic_id(ID);
        assert!(crate::id::is_valid_id(&d));
        assert_eq!(d, dynamic_id(ID));
        assert_ne!(d, dynamic_id(OTHER));
        assert_ne!(d, ID);
    }

    #[test]
    fn csp_defaults_and_manifest_values() {
        let m = mv3(json!({}));
        assert!(page_csp(&m, "popup.html").starts_with("script-src 'self' 'wasm-unsafe-eval'"));
        let m = mv3(json!({ "content_security_policy": { "extension_pages": "script-src 'self'; object-src 'self'", "sandbox": "script-src 'self' 'unsafe-eval'" }, "sandbox": { "pages": ["sb/*.html"] } }));
        assert_eq!(page_csp(&m, "popup.html"), "script-src 'self'; object-src 'self'");
        assert_eq!(page_csp(&m, "sb/a.html"), "sandbox allow-scripts allow-forms allow-popups allow-modals; script-src 'self' 'unsafe-eval'");
        // MV3 refuses remote code and eval in extension pages: back to the default.
        let bad = mv3(json!({ "content_security_policy": { "extension_pages": "script-src 'self' https://cdn.test 'unsafe-eval'" } }));
        assert_eq!(page_csp(&bad, "popup.html"), MV3_PAGES);
        let v2 = Manifest::from_value(json!({ "manifest_version": 2, "name": "T", "version": "1", "content_security_policy": "script-src 'self' 'unsafe-eval'; object-src 'self'", "sandbox": { "pages": ["s.html"], "content_security_policy": "sandbox allow-scripts; script-src 'self'" } })).unwrap();
        assert!(page_csp(&v2, "p.html").contains("unsafe-eval"));
        assert_eq!(page_csp(&v2, "s.html"), "sandbox allow-scripts; script-src 'self'");
        let v2d = Manifest::from_value(json!({ "manifest_version": 2, "name": "T", "version": "1" })).unwrap();
        assert_eq!(page_csp(&v2d, "p.html"), MV2_PAGES);
        let sb = Manifest::from_value(json!({ "manifest_version": 3, "name": "T", "version": "1", "sandbox": { "pages": ["s.html"] } })).unwrap();
        assert!(page_csp(&sb, "s.html").starts_with("sandbox "));
    }

    #[test]
    fn the_generated_background_page_may_evaluate_the_files_it_imports() {
        let csp = background_page_csp(&mv3(json!({})));
        assert!(csp.contains("script-src 'self' 'wasm-unsafe-eval' 'inline-speculation-rules' 'unsafe-eval'") && csp.contains("object-src 'self'"));
        assert!(!page_csp(&mv3(json!({})), "popup.html").contains("'unsafe-eval'"));
    }

    #[test]
    fn coep_and_coop_are_served_only_when_declared_and_valid() {
        let m = mv3(json!({ "cross_origin_embedder_policy": { "value": "require-corp" }, "cross_origin_opener_policy": { "value": "same-origin" } }));
        let h = page_headers(&m, "p.html");
        assert!(h.contains(&("Cross-Origin-Embedder-Policy".into(), "require-corp".into())) && h.contains(&("Cross-Origin-Opener-Policy".into(), "same-origin".into())));
        let bad = mv3(json!({ "cross_origin_embedder_policy": { "value": "evil" } }));
        assert_eq!(page_headers(&bad, "p.html").len(), 1);
        assert_eq!(page_headers(&mv3(json!({})), "p.html").len(), 1);
        let sb = mv3(json!({ "sandbox": { "pages": ["s.html"] }, "cross_origin_embedder_policy": { "value": "require-corp" } }));
        assert_eq!(page_headers(&sb, "s.html").len(), 1);
    }

    #[test]
    fn cors_echoes_the_exact_origin_and_never_a_wildcard() {
        assert!(cors_headers("").is_empty());
        let h = cors_headers("https://example.com");
        assert_eq!(h[0], ("Access-Control-Allow-Origin".to_string(), "https://example.com".to_string()));
        assert!(h.iter().all(|(_, v)| v != "*"));
        assert_eq!(cors_headers("null")[0].1, "null");
    }

    #[test]
    fn page_types_come_from_where_the_page_is_shown() {
        let m = mv3(json!({ "options_ui": { "page": "options.html" }, "sandbox": { "pages": ["s.html"] } }));
        assert_eq!(page_type(&m, "s.html", true, false, false), PageType::Sandbox);
        assert_eq!(page_type(&m, "popup.html", true, false, false), PageType::Popup);
        assert_eq!(page_type(&m, "o.html", false, true, false), PageType::Offscreen);
        assert_eq!(page_type(&m, "options.html", false, false, false), PageType::Options);
        assert_eq!(page_type(&m, "tab.html", false, false, false), PageType::Tab);
        assert_eq!(page_type(&m, "panel.html", false, false, true), PageType::SidePanel);
    }

    #[test]
    fn extension_initiators_are_recognised() {
        assert_eq!(initiator_extension(&web(&format!("chrome-extension://{ID}/a.html?x"))).as_deref(), Some(ID));
        assert_eq!(initiator_extension(&web(&format!("signet-extension://{ID}/a.html"))).as_deref(), Some(ID));
        assert!(initiator_extension(&web("https://x.test/")).is_none() && initiator_extension(&Initiator::Browser).is_none());
    }

    #[test]
    fn module_has_no_long_dashes() {
        for s in [MV3_PAGES, MV2_PAGES, SANDBOX_DEFAULT, JAVASCRIPT_URL_ERROR] {
            assert!(!s.contains('\u{2014}') && !s.contains('\u{2013}'));
        }
    }
}

// The web layer world state machine has no CEF types; it is compiled here too so its tests run with this crate.
#[cfg(test)]
#[path = "../../signet-web/src/isolated_core.rs"]
mod web_isolated_core;

#[cfg(test)]
mod web_contract {
    use super::*;

    #[test]
    fn routes_and_world_names_agree_with_the_web_layer() {
        let name = world_name("abcdefghijklmnopabcdefghijklmnop", &WorldKind::UserScript(Some("w".into())));
        let js = route(&name, "go();");
        assert_eq!(super::web_isolated_core::split_route(&js), Some((name.as_str(), "go();")));
    }
}

#[cfg(test)]
#[path = "../../signet-web/src/initiator.rs"]
mod web_initiator;
