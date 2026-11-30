//! Hooks that run on CEF helper threads: the scheme handler, the per-document program (page scripts, content scripts)
//! and the request filter. They only touch `Shared`; the host is locked for short moments.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use signet_extensions::context_kind::PageType;
use signet_extensions::crx::is_store_url;
use signet_extensions::dnr_engine::{RequestDetails, RequestOutcome};
use signet_extensions::host::Frame;
use signet_web::{FrameInfo, RequestDecision, RequestInfo};

use super::bridge::{extension_id_of, frame_number, injection_js, BG_MARKER, POPUP_SIZE_SCRIPT, STORE_CSS_SCRIPT};
use super::ctx::Kind;
use super::files;
use super::isolation::{self, is_page_url};
use super::shared::Shared;
use crate::phase3::hooks;

const HOST_WAIT: Duration = Duration::from_millis(400);

pub fn install(shared: &Arc<Shared>) {
    let s = shared.clone();
    signet_web::set_extension_handler(move |req| {
        let loaded = s.loaded.read().ok()?;
        files::serve(&loaded, req)
    });
    let s = shared.clone();
    hooks::add_bundle_part(200, move |f| bundle(&s, f));
    let s = shared.clone();
    hooks::add_request_hook(100, move |r| request(&s, r));
    super::webapis::install(shared);
}

/// The path of a `chrome-extension://<id>/<path>` URL, without the leading slash, the query and the fragment.
fn rel_path(url: &str) -> String {
    let rest = url.strip_prefix("chrome-extension://").unwrap_or("");
    let path = rest.split(['?', '#']).next().unwrap_or("");
    path.split_once('/').map(|(_, p)| p.to_string()).unwrap_or_default()
}

/// The JavaScript to run first in the page's own world of a frame, or `None`. Content scripts of the `ISOLATED` and
/// `USER_SCRIPT` worlds are not here: they run in their own worlds (`isolation`).
pub fn bundle(s: &Shared, f: &FrameInfo) -> Option<String> {
    if let Some(ext) = extension_id_of(&f.url) {
        let rel = rel_path(&f.url);
        let manifest = {
            let loaded = s.loaded.read().ok()?;
            let l = loaded.get(&ext)?;
            // A sandboxed page has an opaque origin and no extension APIs: it gets no page script, so it has no context
            // and nothing it posts is accepted.
            if signet_extensions::isolation::is_sandbox_page(&l.manifest, &rel) {
                return None;
            }
            l.manifest.clone()
        };
        let kind = if f.is_main_frame && f.url.ends_with(BG_MARKER) { Kind::Worker } else { Kind::Page };
        let ctx = s.ctxs().open(&ext, kind, f.view, &f.frame_id, &f.url);
        // The binder needs the page type (offscreen pages get `runtime` only, side panels are not tabs).
        let page_type = if kind == Kind::Worker {
            PageType::Background
        } else {
            let h = s.page_hints(f.view);
            signet_extensions::isolation::page_type(&manifest, &rel, h.is_popup, h.is_offscreen, h.is_side_panel)
        };
        let mut out = s.host_within(HOST_WAIT)?.page_script_typed(&ext, kind.name(), &ctx.id, None, frame_number(&f.frame_id, f.is_main_frame), Some(page_type))?;
        if f.is_main_frame && s.popup_view.load(Ordering::Relaxed) == f.view.0 {
            out.push_str("\n;\n");
            out.push_str(POPUP_SIZE_SCRIPT);
        }
        return Some(out);
    }
    if is_store_url(&f.url) && f.is_main_frame {
        return Some(format!("{}\n;\n{}", signet_extensions::assets::webstore_script(), STORE_CSS_SCRIPT));
    }
    if f.is_private || !is_page_url(&f.url) {
        return None;
    }
    content_scripts(s, f)
}

fn content_scripts(s: &Shared, f: &FrameInfo) -> Option<String> {
    let host = s.host_within(HOST_WAIT)?;
    let injections = host.injections(&Frame { url: &f.url, is_main_frame: f.is_main_frame, fallback_url: None }, None);
    // Only `world: "MAIN"` scripts: they share the page's globals and get no `chrome` and no bridge.
    let (main, _) = isolation::group(&injections);
    if main.is_empty() {
        return None;
    }
    let mut out = String::new();
    for inj in &main {
        out.push_str(&injection_js(inj));
        out.push('\n');
    }
    Some(out)
}

fn request(s: &Shared, r: &RequestInfo) -> Option<RequestDecision> {
    if !s.dnr_on.load(Ordering::Relaxed) || !["http://", "https://", "ws://", "wss://", "ftp://"].iter().any(|p| r.url.starts_with(p)) {
        return None;
    }
    let tab_id = s.view_tab.read().ok().and_then(|m| m.get(&r.view).copied());
    let details = RequestDetails {
        url: r.url.clone(),
        method: r.method.clone(),
        resource_type: Some(r.resource_type.dnr_name().to_string()),
        tab_id,
        frame_origin: Some(r.initiator.clone()).filter(|i| !i.is_empty()),
        ..Default::default()
    };
    let mut host = s.host_within(Duration::from_millis(20))?;
    match host.before_request(&details) {
        RequestOutcome::Pass => None,
        RequestOutcome::Cancel => Some(RequestDecision::Block),
        RequestOutcome::Redirect(url) => Some(RequestDecision::Redirect(url)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use signet_extensions::host::{Effect, ExtensionHost, HostConfig};
    use signet_web::{ProfileKind, ViewId};

    fn frame(url: &str, main: bool, private: bool) -> FrameInfo {
        FrameInfo { view: ViewId(5), profile: ProfileKind::persistent("default"), url: url.into(), is_main_frame: main, is_private: private, frame_id: "7".into() }
    }

    /// Checks the syntax with Node when it is installed.
    fn assert_parses(js: &str) {
        let Ok(dir) = tempfile::tempdir() else { return };
        let file = dir.path().join("bundle.js");
        std::fs::write(&file, js).unwrap();
        match std::process::Command::new("node").arg("--check").arg(&file).output() {
            Ok(o) => assert!(o.status.success(), "syntax error: {}", String::from_utf8_lossy(&o.stderr)),
            Err(_) => {}
        }
    }

    /// A shared state with one unpacked extension: a popup, a service worker and a content script for example.com.
    fn with_extension() -> (tempfile::TempDir, tempfile::TempDir, Shared, String) {
        let data = tempfile::tempdir().unwrap();
        let ext = tempfile::tempdir().unwrap();
        let manifest = serde_json::json!({
            "manifest_version": 3, "name": "Probe", "version": "1.0",
            "background": { "service_worker": "sw.js" },
            "action": { "default_popup": "popup.html" },
            "sandbox": { "pages": ["sandbox.html"] },
            "content_scripts": [
                { "matches": ["https://example.com/*"], "js": ["content.js"], "run_at": "document_end" },
                { "matches": ["https://example.com/*"], "js": ["main.js"], "run_at": "document_start", "world": "MAIN" }
            ]
        });
        std::fs::write(ext.path().join("manifest.json"), manifest.to_string()).unwrap();
        std::fs::write(ext.path().join("content.js"), "window.__ran = 42;").unwrap();
        std::fs::write(ext.path().join("main.js"), "window.__main = 1;").unwrap();
        let mut host = ExtensionHost::new(HostConfig::new(data.path()));
        let fx = host.add_unpacked(ext.path()).unwrap();
        let shared = Shared::new(host);
        let mut id = String::new();
        for e in fx {
            if let Effect::LoadExtension { id: i, dir, manifest, background } = e {
                id = i.clone();
                shared.loaded.write().unwrap().insert(i, files::Loaded { dir, manifest: signet_extensions::manifest::Manifest::from_value(manifest).unwrap(), background });
            }
        }
        assert!(!id.is_empty(), "the extension was not loaded");
        (data, ext, shared, id)
    }

    #[test]
    fn extension_frames_get_their_page_script_and_web_pages_only_main_world_scripts() {
        let (_d, _e, shared, id) = with_extension();
        let popup = bundle(&shared, &frame(&format!("chrome-extension://{id}/popup.html"), true, false)).unwrap();
        assert!(popup.contains("__signetExtensionConfig") && popup.contains("\"kind\":\"page\""));
        let worker = bundle(&shared, &frame(&format!("chrome-extension://{id}/_generated_background_page.html{BG_MARKER}"), true, false)).unwrap();
        assert!(worker.contains("\"kind\":\"worker\""));
        // The page's own world gets the MAIN script and nothing that could reach the extension: no bridge, no chrome.
        let page = bundle(&shared, &frame("https://example.com/a", true, false)).unwrap();
        assert!(page.contains("window.__main = 1;") && !page.contains("window.__ran") && !page.contains("__signetCrx") && !page.contains("__signetContent") && !page.contains("__signetExtensionConfig"));
        for js in [&popup, &worker, &page, &(page.clone() + super::POPUP_SIZE_SCRIPT), &STORE_CSS_SCRIPT.to_string()] {
            assert_parses(js);
        }
        assert!(bundle(&shared, &frame("https://other.org/", true, false)).is_none());
        assert!(bundle(&shared, &frame("https://example.com/a", true, true)).is_none());
        // Two contexts were registered: popup and worker. Content script contexts come with their world.
        assert_eq!(shared.ctxs().take_opened().len(), 2);
    }

    #[test]
    fn sandboxed_extension_pages_get_no_page_script() {
        let (_d, _e, shared, id) = with_extension();
        assert!(bundle(&shared, &frame(&format!("chrome-extension://{id}/sandbox.html"), true, false)).is_none());
        assert!(bundle(&shared, &frame(&format!("chrome-extension://{id}/sandbox.html?x=1#y"), false, false)).is_none());
        assert!(bundle(&shared, &frame(&format!("chrome-extension://{id}/popup.html"), true, false)).is_some());
    }

    #[test]
    fn content_scripts_run_in_a_world_of_their_own_with_the_bridge_only_there() {
        let (_d, _e, shared, id) = with_extension();
        let f = signet_web::IsolatedFrame { view: ViewId(5), frame_id: "F1".into(), parent_frame_id: None, url: "https://example.com/a".into(), is_main_frame: true };
        let worlds = isolation::plan(&shared, &f);
        assert_eq!(worlds.len(), 1);
        let w = &worlds[0];
        assert_eq!(w.name, format!("signet:cs:{id}"));
        assert!(w.source.contains("globalThis.__signetIso") && w.source.contains("__signetContent") && w.source.contains("window.__ran = 42;") && w.source.contains("DOMContentLoaded"));
        assert!(!w.source.contains("window.__main"), "MAIN scripts stay in the page's world");
        assert_parses(&w.source);
        // The context of that frame was registered for the world, as a content script.
        assert!(shared.ctxs().content_of(ViewId(5), "F1", &id).is_some());
        // Nothing for pages the extension does not match, or for pages of extensions.
        let mut other = f.clone();
        other.url = "https://other.org/".into();
        assert!(isolation::plan(&shared, &other).is_empty());
        other.url = format!("chrome-extension://{id}/popup.html");
        assert!(isolation::plan(&shared, &other).is_empty());
    }

    #[test]
    fn unknown_extensions_get_nothing() {
        let (_d, _e, shared, _id) = with_extension();
        assert!(bundle(&shared, &frame("chrome-extension://zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz/x.html", true, false)).is_none());
    }

    #[test]
    fn store_pages_get_the_store_bridge_in_the_main_frame_only() {
        let (_d, _e, shared, _id) = with_extension();
        let url = "https://chromewebstore.google.com/detail/x/abc";
        assert!(bundle(&shared, &frame(url, true, false)).unwrap().contains("webstorePrivate"));
        assert!(bundle(&shared, &frame(url, false, false)).is_none());
    }

    #[test]
    fn only_web_documents_get_content_scripts() {
        assert!(is_page_url("https://example.com/") && is_page_url("file:///tmp/a.html"));
        assert!(!is_page_url("signet://app/x") && !is_page_url("chrome-extension://abc/x") && !is_page_url("about:blank"));
    }
}
