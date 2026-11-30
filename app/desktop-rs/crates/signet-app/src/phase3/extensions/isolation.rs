//! App side of the isolated worlds: which scripts run in which world, how a call from a world reaches the host, and who
//! the host is told the caller is. The engine side is `signet_web::isolated`; the rules are `signet_extensions::isolation`
//! (see the README section "Isolation").
//!
//! - `ISOLATED` content scripts run in a world per extension (`signet:cs:<id>`), `USER_SCRIPT` scripts in a world per
//!   extension and `worldId`, both created by the engine after each commit of a document. `MAIN` scripts stay in the
//!   bundle (`wire.rs`) and get no `chrome`.
//! - A call from a world arrives as a `PageMessage` whose payload is an envelope with a secret key (`message`): a page
//!   that posts on the same channel from its own world does not know the key and is refused by `bridge::unwrap_content`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use signet_extensions::context_kind::{ContextKind, PageType};
use signet_extensions::host::{Frame, Injection};
use signet_extensions::isolation::{self as iso, WorldKind, WorldTag};
use signet_extensions::manifest::World;
use signet_web::{IsolatedFrame, IsolatedMessage, IsolatedWorld, ViewId};

use super::bridge::{content_world_setup, extension_id_of, frame_number, injection_js, parse_message, unwrap_content_ex, world_prelude, Msg, BG_MARKER};
use super::ctx::Kind;
use super::shared::Shared;

const HOST_WAIT: Duration = Duration::from_millis(400);
const FILE_ACCESS: &str = "extension-file-access.json";
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Documents that content scripts may enter.
pub fn is_page_url(url: &str) -> bool {
    ["http://", "https://", "file://", "ftp://"].iter().any(|p| url.starts_with(p))
}

/// Hooks the engine's worlds to the extension host. Main thread, once.
pub(super) fn install(shared: &Arc<Shared>, data_dir: &Path) {
    load_file_access(data_dir);
    let (a, b, c) = (shared.clone(), shared.clone(), shared.clone());
    signet_web::set_isolated_hooks(move |f| plan(&a, f), move |f, w| base(&b, f, w), move |m| message(&c, m));
}

/// Turns the worlds on when an extension needs them (the DevTools agent is attached to every tab then, so not before).
/// Called on every tick, main thread.
pub(super) fn tick(shared: &Shared) {
    if ENABLED.load(Ordering::Relaxed) || !needs_worlds(shared) {
        return;
    }
    ENABLED.store(true, Ordering::Relaxed);
    signet_web::set_isolated_enabled(true);
}

fn needs_worlds(shared: &Shared) -> bool {
    shared.loaded.read().is_ok_and(|m| {
        m.values().any(|l| {
            l.manifest.content_scripts.iter().any(|c| c.world == World::Isolated)
                || l.manifest.permissions.iter().chain(l.manifest.optional_permissions.iter()).any(|p| p == "scripting" || p == "userScripts" || p == "declarativeContent")
        })
    })
}

// ---------------------------------------------------------------------------------------------------------------------
// Which scripts in which world

/// Splits the injections of a frame: the ones for the page's own world, and per extension and world the programs.
pub(super) fn group(injections: &[Injection]) -> (Vec<Injection>, Vec<(String, WorldKind, Vec<String>)>) {
    let mut main = Vec::new();
    let mut worlds: Vec<(String, WorldKind, Vec<String>)> = Vec::new();
    for inj in injections {
        let (tag, body) = iso::split_tag(&inj.js);
        let kind = match tag {
            WorldTag::Main => {
                main.push(inj.clone());
                continue;
            }
            WorldTag::Isolated => WorldKind::ContentScript,
            WorldTag::User(id) => WorldKind::UserScript(id),
        };
        let program = injection_js(&Injection { js: body.to_string(), ..inj.clone() });
        match worlds.iter_mut().find(|w| w.0 == inj.extension_id && w.1 == kind) {
            Some(w) => w.2.push(program),
            None => worlds.push((inj.extension_id.clone(), kind, vec![program])),
        }
    }
    (main, worlds)
}

fn tab_of(s: &Shared, view: ViewId) -> Option<i64> {
    s.view_tab.read().ok().and_then(|m| m.get(&view).copied())
}

/// The context of the content script of an extension in a frame: the one that exists, or a new one.
fn content_ctx(s: &Shared, ext: &str, view: ViewId, frame: &str, url: &str) -> String {
    let mut ctxs = s.ctxs();
    match ctxs.content_of(view, frame, ext) {
        Some(c) => c.id,
        None => ctxs.open(ext, Kind::Content, view, frame, url).id,
    }
}

/// What a new document gets: for every extension and world with scripts for the frame, the setup of the world followed by
/// the scripts (each started according to its `run_at`).
pub(super) fn plan(s: &Shared, f: &IsolatedFrame) -> Vec<IsolatedWorld> {
    if !is_page_url(&f.url) || signet_extensions::crx::is_store_url(&f.url) {
        return vec![];
    }
    let Some(host) = s.host_within(HOST_WAIT) else { return vec![] };
    let injections = host.injections(&Frame { url: &f.url, is_main_frame: f.is_main_frame, fallback_url: None }, None);
    let (_, worlds) = group(&injections);
    let mut out = Vec::new();
    for (ext, kind, programs) in worlds {
        let name = iso::world_name(&ext, &kind);
        let setup = match &kind {
            WorldKind::ContentScript => {
                let ctx = s.ctxs().open(&ext, Kind::Content, f.view, &f.frame_id, &f.url);
                let Some(script) = host.page_script(&ext, "content", &ctx.id, tab_of(s, f.view), frame_number(&f.frame_id, f.is_main_frame)) else { continue };
                content_world_setup(&name, &ext, &script)
            }
            WorldKind::UserScript(_) => world_prelude(&name),
        };
        out.push(IsolatedWorld { name, source: format!("{setup}\n{}", programs.join("\n")) });
    }
    out
}

/// The setup of a world that a program is sent to before it exists (`scripting.executeScript`).
fn base(s: &Shared, f: &IsolatedFrame, world: &str) -> Option<String> {
    let (ext, kind) = iso::parse_world(world)?;
    // Same rules as for content scripts: never into pages of extensions, `file:` only when the user allowed it.
    if !iso::frame_injectable(&ext, &f.url, true) {
        return None;
    }
    match kind {
        WorldKind::ContentScript => {
            let host = s.host_within(HOST_WAIT)?;
            let ctx = content_ctx(s, &ext, f.view, &f.frame_id, &f.url);
            let script = host.page_script(&ext, "content", &ctx, tab_of(s, f.view), frame_number(&f.frame_id, f.is_main_frame))?;
            Some(content_world_setup(world, &ext, &script))
        }
        WorldKind::UserScript(_) => s.loaded.read().ok()?.contains_key(&ext).then(|| world_prelude(world)),
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// From a world to the host

/// What a call from a world becomes: a `signet-crx` message with an envelope that carries the extension, the context, the
/// world kind and the secret key. The frame and the view come from the engine, never from the payload.
fn message(s: &Shared, m: &IsolatedMessage) -> Option<(String, String)> {
    let (ext, world) = iso::parse_world(&m.world)?;
    let kind = iso::context_kind_of(&world);
    // The extension must exist and the world must be one the app created for this frame.
    if !s.loaded.read().ok()?.contains_key(&ext) {
        return None;
    }
    match m.channel.as_str() {
        "signet-crx" => {
            let msg = parse_message(&m.payload)?;
            let ctx_id = match kind {
                ContextKind::ContentScript => s.ctxs().content_of(m.view, &m.frame_id, &ext)?.id,
                _ => format!("{ext}:user-{}", m.frame_id),
            };
            Some(("signet-crx".into(), iso::envelope(&msg.id, &ext, &ctx_id, &msg.method, &msg.args, kind).to_string()))
        }
        // Results of `scripting.executeScript` and `userScripts.execute`.
        c if c == signet_extensions::scripting::RESULT_CHANNEL => Some((c.to_string(), m.payload.clone())),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// API for the event loop: who is calling

/// Where an extension page is shown, which the frame alone does not say.
#[derive(Clone, Copy, Debug, Default)]
#[allow(dead_code)]
pub struct PageHints {
    pub is_popup: bool,
    pub is_offscreen: bool,
    pub is_side_panel: bool,
}

/// The true sender of a bridge message.
#[derive(Debug)]
#[allow(dead_code)]
pub struct Resolved {
    pub extension_id: String,
    pub context_id: String,
    pub kind: ContextKind,
    /// For extension pages and the background.
    pub page_type: Option<PageType>,
    /// The call, unwrapped from its envelope when it came from an isolated world.
    pub msg: Msg,
}

/// Works out who sent `msg` from what the engine saw (the frame, never the payload):
/// - a frame of an extension: the registered context of that frame, as `Worker` or `ExtensionPage` with its page type; a
///   sandboxed page is refused (it has no extension APIs);
/// - a call from an isolated world: the envelope must carry the app's key and the method must be one that world may call;
///   the answer says `ContentScript` or `UserScript`;
/// - anything else (a web page's own world, a forged envelope): `None`.
#[allow(dead_code)]
pub fn resolve_sender(shared: &Shared, view: ViewId, frame_url: &str, frame_id: &str, msg: &Msg, hints: PageHints) -> Option<Resolved> {
    if let Some(ext) = extension_id_of(frame_url) {
        let (kind, ctx_id, rel) = {
            let ctxs = shared.ctxs();
            let c = ctxs.page_of(view, frame_id).filter(|c| c.ext == ext)?;
            (if c.kind == Kind::Worker { ContextKind::Worker } else { ContextKind::ExtensionPage }, c.id.clone(), frame_url.strip_prefix("chrome-extension://")?.split(['?', '#']).next()?.splitn(2, '/').nth(1).unwrap_or("").to_string())
        };
        let manifest = shared.loaded.read().ok()?.get(&ext)?.manifest.clone();
        let page_type = if kind == ContextKind::Worker || frame_url.contains(BG_MARKER) { PageType::Background } else { iso::page_type(&manifest, &rel, hints.is_popup, hints.is_offscreen, hints.is_side_panel) };
        if page_type == PageType::Sandbox {
            return None;
        }
        return Some(Resolved { extension_id: ext, context_id: ctx_id, kind, page_type: Some(page_type), msg: msg.clone() });
    }
    let e = unwrap_content_ex(msg)?;
    // The context must be the one registered for this very frame; user script worlds have no registered context yet.
    if e.kind == ContextKind::ContentScript {
        let ctxs = shared.ctxs();
        ctxs.get(&e.ctx_id).filter(|c| c.kind == Kind::Content && c.ext == e.ext && c.view == view && c.frame == frame_id)?;
    } else if !e.ctx_id.starts_with(&format!("{}:user-", e.ext)) {
        return None;
    }
    Some(Resolved { extension_id: e.ext, context_id: e.ctx_id, kind: e.kind, page_type: None, msg: e.msg })
}

// ---------------------------------------------------------------------------------------------------------------------
// "Allow access to file URLs"

/// Loads the extensions the user allowed to run on `file:` pages.
pub fn load_file_access(data_dir: &Path) {
    let ids: Vec<String> = std::fs::read_to_string(data_dir.join(FILE_ACCESS)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    iso::load_file_scheme_allowed(ids);
}

/// The user's toggle for one extension; it is kept in the data folder.
#[allow(dead_code)]
pub fn set_file_access(data_dir: &Path, ext: &str, allowed: bool) -> std::io::Result<()> {
    iso::set_file_scheme_allowed(ext, allowed);
    let list: Value = serde_json::json!(iso::file_scheme_allowed_list());
    std::fs::write(data_dir.join(FILE_ACCESS), list.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use signet_extensions::manifest::RunAt;

    const ID: &str = "abcdefghijklmnopabcdefghijklmnop";

    fn inj(js: &str) -> Injection {
        Injection { extension_id: ID.into(), run_at: RunAt::DocumentIdle, css: String::new(), js: js.into() }
    }

    #[test]
    fn injections_are_split_by_world() {
        let list = [
            inj(&iso::tag_js(&WorldTag::Main, "main();")),
            inj(&iso::tag_js(&WorldTag::Isolated, "iso1();")),
            inj(&iso::tag_js(&WorldTag::Isolated, "iso2();")),
            inj(&iso::tag_js(&WorldTag::User(Some("w".into())), "user();")),
            inj(""),
        ];
        let (main, worlds) = group(&list);
        assert_eq!(main.len(), 1);
        assert_eq!(worlds.len(), 2);
        assert_eq!(worlds[0].1, WorldKind::ContentScript);
        // Two scripts and the css-only group (no tag) share the content script world.
        assert_eq!(worlds[0].2.len(), 3);
        assert!(worlds[0].2[0].contains("iso1();") && !worlds[0].2[0].contains("signet-world"));
        assert_eq!(worlds[1].1, WorldKind::UserScript(Some("w".into())));
    }

    #[test]
    fn only_web_documents_are_page_urls() {
        assert!(is_page_url("https://a.test/") && is_page_url("file:///tmp/a.html"));
        assert!(!is_page_url("chrome-extension://abc/x") && !is_page_url("about:blank") && !is_page_url("signet://x"));
    }

    #[test]
    fn the_file_toggle_is_kept_between_runs() {
        let d = tempfile::tempdir().unwrap();
        let ext = "dddddddddddddddddddddddddddddddd";
        set_file_access(d.path(), ext, true).unwrap();
        iso::set_file_scheme_allowed(ext, false);
        load_file_access(d.path());
        assert!(iso::file_scheme_allowed(ext));
        set_file_access(d.path(), ext, false).unwrap();
        load_file_access(d.path());
        assert!(!iso::file_scheme_allowed(ext));
    }
}
