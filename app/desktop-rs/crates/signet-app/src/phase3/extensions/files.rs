//! Files of the `chrome-extension://` scheme: served from the extension folders, with path checks, the real initiator of
//! each request, `web_accessible_resources`, the page CSP and CORS answers that name only who was allowed. Runs on a CEF IO
//! thread.

use std::collections::HashMap;
use std::path::PathBuf;

use signet_extensions::isolation::{self as iso, Initiator};
use signet_extensions::manifest::{BackgroundEntry, Manifest};
use signet_extensions::urlmatch::extension_file_path;
use signet_web::{ExtensionRequest, ExtensionResponse};

use super::bridge::{background_page, extension_id_of, mime_of, BG_PAGE, POLYFILL_PAGE, WORKER_POLYFILL};

/// When true, a resource declared with `use_dynamic_url` is refused under the extension's real id to pages. Off until
/// `runtime.getURL` of the host hands out the dynamic URLs (otherwise those extensions could not load their own files in
/// a page): the residual risk is that such resources can be probed by id, which is what the option is meant to stop.
const STRICT_DYNAMIC_URL: bool = false;

/// An extension the engine serves.
#[derive(Clone)]
pub struct Loaded {
    pub dir: PathBuf,
    pub manifest: Manifest,
    pub background: BackgroundEntry,
}

fn response(mime: &str, body: Vec<u8>, status: u16, headers: Vec<(String, String)>) -> ExtensionResponse {
    ExtensionResponse { mime: mime.into(), body, status, headers }
}

fn denied() -> ExtensionResponse {
    response("text/plain", b"Denied".to_vec(), 403, vec![])
}

/// `%xx` escapes of a URL path (invalid UTF-8 is refused).
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn initiator_of(req: &ExtensionRequest) -> Initiator {
    match &req.initiator {
        signet_web::Initiator::Browser => Initiator::Browser,
        signet_web::Initiator::Frame(u) => Initiator::Frame(u.clone()),
        signet_web::Initiator::Unknown => Initiator::Unknown,
    }
}

/// The extension a host of a `chrome-extension://` URL names: its real id, or the session id of `use_dynamic_url`.
fn resolve<'a>(loaded: &'a HashMap<String, Loaded>, host: &str) -> Option<(&'a str, &'a Loaded, bool)> {
    if let Some((id, l)) = loaded.get_key_value(host) {
        return Some((id.as_str(), l, false));
    }
    loaded.iter().find(|(id, l)| l.manifest.manifest_version >= 3 && iso::dynamic_id(id) == host).map(|(id, l)| (id.as_str(), l, true))
}

pub fn serve(loaded: &HashMap<String, Loaded>, req: &ExtensionRequest) -> Option<ExtensionResponse> {
    let host = extension_id_of(&req.url)?;
    let (id, ext, dynamic) = resolve(loaded, &host)?;
    let url = url::Url::parse(&req.url).ok()?;
    let path = percent_decode(url.path())?;
    let rel = path.trim_start_matches('/');
    let initiator = initiator_of(req);
    // Who may read it is decided from the real initiator. The referrer says nothing: a page can send none.
    let own = match &initiator {
        Initiator::Browser => true,
        Initiator::Frame(_) => iso::initiator_extension(&initiator).as_deref() == Some(id),
        Initiator::Unknown => false,
    };
    if rel.is_empty() {
        return None;
    }
    if dynamic && (own || !iso::uses_dynamic_url(&ext.manifest, rel)) {
        return None;
    }
    if !own {
        if !iso::web_accessible(&ext.manifest, rel, &initiator) || (STRICT_DYNAMIC_URL && !dynamic && iso::uses_dynamic_url(&ext.manifest, rel)) {
            return Some(denied());
        }
    }
    // Extension pages run under the alias scheme, so even their own fetches are cross origin: answer with the exact
    // origin that asked (it was allowed above), never `*`.
    let mut headers = iso::cors_headers(&req.origin);
    headers.push(("X-Content-Type-Options".into(), "nosniff".into()));
    if rel == POLYFILL_PAGE {
        return matches!(ext.background, BackgroundEntry::ServiceWorker { .. }).then(|| response("text/javascript; charset=utf-8", WORKER_POLYFILL.as_bytes().to_vec(), 200, headers));
    }
    if rel == BG_PAGE {
        let html = background_page(&ext.background)?;
        // A service worker page may evaluate the files its `importScripts` loads; pages of a real background page may not.
        let csp = if matches!(ext.background, BackgroundEntry::ServiceWorker { .. }) { iso::background_page_csp(&ext.manifest) } else { iso::page_csp(&ext.manifest, rel) };
        headers.push(("Content-Security-Policy".into(), csp));
        return Some(response("text/html; charset=utf-8", html.into_bytes(), 200, headers));
    }
    let file = extension_file_path(&ext.dir, id, &path)?;
    // `canonicalize` also refuses links that point outside the extension folder.
    let real = std::fs::canonicalize(&file).ok()?;
    let root = std::fs::canonicalize(&ext.dir).ok()?;
    if !real.starts_with(&root) || !real.is_file() {
        return None;
    }
    let body = std::fs::read(&real).ok()?;
    let mime = mime_of(rel);
    if mime.starts_with("text/html") {
        headers.extend(iso::page_headers(&ext.manifest, rel));
    }
    Some(response(mime, body, 200, headers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "abcdefghijklmnopabcdefghijklmnop";
    const OTHER: &str = "ponmlkjihgfedcbaponmlkjihgfedcba";

    fn setup(manifest: serde_json::Value) -> (tempfile::TempDir, HashMap<String, Loaded>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("popup.html"), "<p>hi</p>").unwrap();
        std::fs::write(dir.path().join("sandbox.html"), "<p>sb</p>").unwrap();
        std::fs::write(dir.path().join("secret.js"), "var key = 1;").unwrap();
        std::fs::create_dir_all(dir.path().join("img")).unwrap();
        std::fs::write(dir.path().join("img/a.png"), [1, 2, 3]).unwrap();
        let m = Manifest::from_value(manifest).unwrap();
        let background = m.background_entry();
        let mut map = HashMap::new();
        map.insert(ID.to_string(), Loaded { dir: dir.path().to_path_buf(), manifest: m, background });
        (dir, map)
    }

    fn req_from(url: &str, initiator: signet_web::Initiator, origin: &str) -> ExtensionRequest {
        ExtensionRequest { url: url.into(), referrer: String::new(), method: "GET".into(), initiator, origin: origin.into() }
    }

    fn page(url: &str) -> signet_web::Initiator {
        signet_web::Initiator::Frame(url.to_string())
    }

    fn file(path: &str) -> String {
        format!("chrome-extension://{ID}/{path}")
    }

    fn mv3() -> serde_json::Value {
        json!({ "manifest_version": 3, "name": "T", "version": "1.0", "background": { "service_worker": "sw.js" },
                "sandbox": { "pages": ["sandbox.html"] },
                "web_accessible_resources": [{ "resources": ["img/*"], "matches": ["https://example.com/*"] }] })
    }

    fn header<'a>(r: &'a ExtensionResponse, name: &str) -> Option<&'a str> {
        r.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    #[test]
    fn the_browser_and_own_pages_read_any_file_of_the_folder() {
        let (_d, map) = setup(mv3());
        let r = serve(&map, &req_from(&file("popup.html"), signet_web::Initiator::Browser, "")).unwrap();
        assert_eq!((r.status, r.body.as_slice(), r.mime.as_str()), (200, b"<p>hi</p>".as_slice(), "text/html; charset=utf-8"));
        let own = serve(&map, &req_from(&file("secret.js"), page(&file("popup.html")), &format!("signet-extension://{ID}"))).unwrap();
        assert_eq!(own.status, 200);
        assert_eq!(header(&own, "Access-Control-Allow-Origin"), Some(format!("signet-extension://{ID}").as_str()));
        assert!(serve(&map, &req_from(&file("missing.js"), page(&file("popup.html")), "")).is_none());
    }

    #[test]
    fn a_page_cannot_read_the_extension_by_hiding_its_referrer() {
        let (_d, map) = setup(mv3());
        // The old rule: an empty referrer meant "the extension itself". The initiator is what counts now.
        for secret in ["secret.js", "popup.html", "manifest.json"] {
            let r = serve(&map, &req_from(&file(secret), page("https://example.com/page"), "https://example.com")).unwrap();
            assert_eq!(r.status, 403, "{secret}");
            assert!(header(&r, "Access-Control-Allow-Origin").is_none());
        }
        // No frame, no origin: nothing is known, nothing is served.
        assert_eq!(serve(&map, &req_from(&file("secret.js"), signet_web::Initiator::Unknown, "")).unwrap().status, 403);
    }

    #[test]
    fn traversal_and_other_extensions_are_refused() {
        let (_d, map) = setup(mv3());
        let b = || signet_web::Initiator::Browser;
        assert!(serve(&map, &req_from(&file("../../etc/passwd"), b(), "")).is_none());
        assert!(serve(&map, &req_from(&file("%2e%2e/%2e%2e/etc/passwd"), b(), "")).is_none());
        assert!(serve(&map, &req_from("chrome-extension://zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz/popup.html", b(), "")).is_none());
    }

    #[test]
    fn web_pages_only_reach_web_accessible_resources_and_get_an_exact_cors_origin() {
        let (_d, map) = setup(mv3());
        let from_site = || page("https://example.com/page");
        let ok = serve(&map, &req_from(&file("img/a.png"), from_site(), "https://example.com")).unwrap();
        assert_eq!((ok.status, ok.mime.as_str()), (200, "image/png"));
        assert_eq!(header(&ok, "Access-Control-Allow-Origin"), Some("https://example.com"));
        assert!(ok.headers.iter().all(|(_, v)| v != "*"));
        // Without an Origin header (no CORS request) there is no CORS answer at all.
        assert!(header(&serve(&map, &req_from(&file("img/a.png"), from_site(), "")).unwrap(), "Access-Control-Allow-Origin").is_none());
        assert_eq!(serve(&map, &req_from(&file("popup.html"), from_site(), "")).unwrap().status, 403);
        // The match list limits the sites too.
        assert_eq!(serve(&map, &req_from(&file("img/a.png"), page("https://other.org/"), "")).unwrap().status, 403);
    }

    #[test]
    fn other_extensions_need_to_be_named_in_extension_ids() {
        let mut m = mv3();
        m["web_accessible_resources"] = json!([{ "resources": ["img/*"], "extension_ids": [OTHER] }]);
        let (_d, map) = setup(m);
        let from_other = page(&format!("chrome-extension://{OTHER}/x.html"));
        assert_eq!(serve(&map, &req_from(&file("img/a.png"), from_other, "")).unwrap().status, 200);
        assert_eq!(serve(&map, &req_from(&file("img/a.png"), page("chrome-extension://zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz/x.html"), "")).unwrap().status, 403);
        assert_eq!(serve(&map, &req_from(&file("img/a.png"), page("https://example.com/"), "")).unwrap().status, 403);
    }

    #[test]
    fn extension_pages_carry_the_csp_and_sandbox_pages_the_sandbox_csp() {
        let mut m = mv3();
        m["cross_origin_embedder_policy"] = json!({ "value": "require-corp" });
        let (_d, map) = setup(m);
        let b = || signet_web::Initiator::Browser;
        let p = serve(&map, &req_from(&file("popup.html"), b(), "")).unwrap();
        assert!(header(&p, "Content-Security-Policy").is_some_and(|c| c.starts_with("script-src 'self'") && !c.contains("unsafe")));
        assert_eq!(header(&p, "Cross-Origin-Embedder-Policy"), Some("require-corp"));
        assert_eq!(header(&p, "X-Content-Type-Options"), Some("nosniff"));
        let s = serve(&map, &req_from(&file("sandbox.html"), b(), "")).unwrap();
        assert!(header(&s, "Content-Security-Policy").is_some_and(|c| c.starts_with("sandbox allow-scripts")));
        assert!(header(&s, "Cross-Origin-Embedder-Policy").is_none());
        // Scripts and images are not documents: no CSP on them.
        assert!(header(&serve(&map, &req_from(&file("secret.js"), b(), "")).unwrap(), "Content-Security-Policy").is_none());
    }

    #[test]
    fn the_generated_background_page_and_its_polyfill_are_served() {
        let (_d, map) = setup(mv3());
        let r = serve(&map, &req_from(&file(BG_PAGE), signet_web::Initiator::Browser, "")).unwrap();
        let csp = header(&r, "Content-Security-Policy").unwrap().to_string();
        assert!(String::from_utf8(r.body).unwrap().contains("src=\"/sw.js\"") && csp.contains("'unsafe-eval'"));
        let js = serve(&map, &req_from(&file(POLYFILL_PAGE), page(&file(BG_PAGE)), "")).unwrap();
        assert!(String::from_utf8(js.body).unwrap().contains("importScripts"));
        // A page cannot load them.
        assert_eq!(serve(&map, &req_from(&file(BG_PAGE), page("https://example.com/"), "")).unwrap().status, 403);
    }

    #[test]
    fn dynamic_urls_are_a_second_name_for_the_resources_that_ask_for_it() {
        let mut m = mv3();
        m["web_accessible_resources"] = json!([{ "resources": ["img/*"], "matches": ["https://example.com/*"], "use_dynamic_url": true }, { "resources": ["secret.js"], "matches": ["https://example.com/*"] }]);
        let (_d, map) = setup(m);
        let dynamic = iso::dynamic_id(ID);
        let url = |p: &str| format!("chrome-extension://{dynamic}/{p}");
        let site = || page("https://example.com/");
        assert_eq!(serve(&map, &req_from(&url("img/a.png"), site(), "")).unwrap().status, 200);
        // Only resources that asked for it, and never to the extension's own pages (they use the real id).
        assert!(serve(&map, &req_from(&url("secret.js"), site(), "")).is_none());
        assert!(serve(&map, &req_from(&url("img/a.png"), page(&file("popup.html")), "")).is_none());
        assert_eq!(serve(&map, &req_from(&url("img/a.png"), page("https://evil.test/"), "")).unwrap().status, 403);
    }

    #[cfg(unix)]
    #[test]
    fn links_leaving_the_folder_are_refused() {
        let (d, map) = setup(mv3());
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), d.path().join("link.txt")).unwrap();
        assert!(serve(&map, &req_from(&file("link.txt"), signet_web::Initiator::Browser, "")).is_none());
    }
}
