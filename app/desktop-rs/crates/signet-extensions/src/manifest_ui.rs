//! Manifest keys that decide how an extension shows up in the browser UI: `omnibox`, `side_panel`, `chrome_url_overrides`,
//! `chrome_settings_overrides`, `homepage_url`, `protocol_handlers`, and which kind of toolbar button the extension has.
//! Read from the raw manifest, so the parsing is independent of `manifest.rs`.

use serde_json::Value;

/// Which toolbar button an extension declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    /// `action` (MV3) or `browser_action` (MV2): always on the toolbar.
    Browser,
    /// `page_action` (MV2): on the toolbar only for tabs where the extension called `pageAction.show`.
    Page,
}

/// A search engine an extension offers (`chrome_settings_overrides.search_provider`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SearchProvider {
    pub name: String,
    pub keyword: String,
    /// URL with `{searchTerms}`.
    pub search_url: String,
    pub suggest_url: Option<String>,
    pub favicon_url: Option<String>,
    pub encoding: String,
    /// The extension asks to be the default engine (Signet asks the user, see the Settings page).
    pub is_default: bool,
}

/// A `protocol_handlers` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct ProtocolHandler {
    pub protocol: String,
    pub name: String,
    /// URL with `%s`, which receives the escaped URL being handled.
    pub uri_template: String,
}

/// Pages an extension replaces (`chrome_url_overrides`), as paths relative to the extension root.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UrlOverrides {
    pub newtab: Option<String>,
    pub history: Option<String>,
    pub bookmarks: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UiManifest {
    pub omnibox_keyword: Option<String>,
    pub side_panel_default_path: Option<String>,
    pub overrides: UrlOverrides,
    pub homepage: Option<String>,
    pub search_provider: Option<SearchProvider>,
    pub startup_pages: Vec<String>,
    pub homepage_url: Option<String>,
    pub protocol_handlers: Vec<ProtocolHandler>,
}

/// Schemes a manifest may register without the `web+` prefix (Chrome's `registerProtocolHandler` safelist).
const SAFE_PROTOCOLS: &[&str] = &[
    "bitcoin", "cabal", "dat", "did", "doi", "dweb", "ethereum", "geo", "hyper", "im", "ipfs", "ipns", "irc", "ircs", "magnet", "mailto", "matrix", "mms", "news", "nntp", "openpgp4fpr",
    "sftp", "sip", "sms", "smsto", "ssb", "ssh", "tel", "urn", "webcal", "wtai", "xmpp",
];

/// May an extension handle `protocol`? Safelisted schemes, or `web+` followed by lowercase letters.
pub fn protocol_allowed(protocol: &str) -> bool {
    if SAFE_PROTOCOLS.contains(&protocol) {
        return true;
    }
    protocol.strip_prefix("web+").is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_lowercase()))
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|s| s.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

/// A path inside the extension: no scheme, no `..`. Returns it without the leading slash.
pub fn rel_path(s: &str) -> Option<String> {
    let p = s.trim().trim_start_matches('/');
    if p.is_empty() || p.contains("://") || p.split(['/', '\\']).any(|seg| seg == "..") {
        return None;
    }
    Some(p.to_string())
}

/// Does `url` have a scheme Signet will open from an extension setting?
fn web_url(s: &str) -> Option<String> {
    let u = url::Url::parse(s.trim()).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.to_string())
}

impl UiManifest {
    pub fn parse(raw: &Value) -> UiManifest {
        let mut out = UiManifest {
            omnibox_keyword: raw.get("omnibox").and_then(|o| text(o, "keyword")).filter(|k| !k.contains(char::is_whitespace)),
            side_panel_default_path: raw.get("side_panel").and_then(|s| text(s, "default_path")).and_then(|p| rel_path(&p)),
            homepage_url: text(raw, "homepage_url").and_then(|u| web_url(&u)),
            ..Default::default()
        };
        if let Some(o) = raw.get("chrome_url_overrides").filter(|o| o.is_object()) {
            // Chrome honors one override per extension; a page that is not in the extension is ignored.
            let pick = |k: &str| text(o, k).and_then(|p| rel_path(&p));
            out.overrides = UrlOverrides { newtab: pick("newtab"), history: pick("history"), bookmarks: pick("bookmarks") };
            let n = [&out.overrides.newtab, &out.overrides.history, &out.overrides.bookmarks].iter().filter(|p| p.is_some()).count();
            if n > 1 {
                // Keep the first in Chrome's documented order of precedence.
                if out.overrides.newtab.is_some() {
                    out.overrides.history = None;
                    out.overrides.bookmarks = None;
                } else {
                    out.overrides.bookmarks = None;
                }
            }
        }
        if let Some(s) = raw.get("chrome_settings_overrides").filter(|s| s.is_object()) {
            out.homepage = text(s, "homepage").and_then(|u| web_url(&u));
            out.startup_pages = s.get("startup_pages").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|u| u.as_str().and_then(web_url)).collect()).unwrap_or_default();
            out.search_provider = s.get("search_provider").and_then(parse_search_provider);
        }
        if let Some(list) = raw.get("protocol_handlers").and_then(|p| p.as_array()) {
            for h in list {
                let (Some(protocol), Some(name), Some(tpl)) = (text(h, "protocol"), text(h, "name"), text(h, "uriTemplate")) else { continue };
                if protocol_allowed(&protocol) && tpl.matches("%s").count() == 1 && (tpl.starts_with("http://") || tpl.starts_with("https://")) {
                    out.protocol_handlers.push(ProtocolHandler { protocol, name, uri_template: tpl });
                }
            }
        }
        out
    }
}

fn parse_search_provider(p: &Value) -> Option<SearchProvider> {
    let search_url = text(p, "search_url").filter(|u| u.contains("{searchTerms}") && (u.starts_with("http://") || u.starts_with("https://")))?;
    Some(SearchProvider {
        name: text(p, "name")?,
        keyword: text(p, "keyword")?,
        search_url,
        suggest_url: text(p, "suggest_url").filter(|u| u.starts_with("http://") || u.starts_with("https://")),
        favicon_url: text(p, "favicon_url"),
        encoding: text(p, "encoding").unwrap_or_else(|| "UTF-8".into()),
        is_default: p.get("is_default").and_then(|d| d.as_bool()).unwrap_or(false),
    })
}

/// Which toolbar button the manifest declares, if any.
pub fn button_kind(raw: &Value) -> Option<ButtonKind> {
    let mv = raw.get("manifest_version").and_then(|v| v.as_u64()).unwrap_or(2);
    let has = |k: &str| raw.get(k).is_some_and(|a| a.is_object());
    if mv >= 3 {
        has("action").then_some(ButtonKind::Browser)
    } else if has("browser_action") {
        Some(ButtonKind::Browser)
    } else {
        has("page_action").then_some(ButtonKind::Page)
    }
}

/// Search URL of a provider for `query`, or None when it has no `{searchTerms}`.
pub fn search_url_for(provider: &SearchProvider, query: &str) -> String {
    let enc: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    provider.search_url.replace("{searchTerms}", &enc)
}

/// URL a protocol handler opens for `target` (the URL being handled).
pub fn handler_url(h: &ProtocolHandler, target: &str) -> String {
    let enc: String = url::form_urlencoded::byte_serialize(target.as_bytes()).collect::<String>().replace('+', "%20");
    h.uri_template.replacen("%s", &enc, 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn omnibox_side_panel_and_homepage_are_read() {
        let m = UiManifest::parse(&json!({
            "omnibox": { "keyword": "gh" }, "side_panel": { "default_path": "/panel/p.html" }, "homepage_url": "https://example.com/x"
        }));
        assert_eq!(m.omnibox_keyword.as_deref(), Some("gh"));
        assert_eq!(m.side_panel_default_path.as_deref(), Some("panel/p.html"));
        assert_eq!(m.homepage_url.as_deref(), Some("https://example.com/x"));
        assert!(UiManifest::parse(&json!({ "omnibox": { "keyword": "a b" }, "homepage_url": "javascript:1", "side_panel": { "default_path": "../x" } })).omnibox_keyword.is_none());
        let bad = UiManifest::parse(&json!({ "homepage_url": "javascript:alert(1)", "side_panel": { "default_path": "../x" } }));
        assert!(bad.homepage_url.is_none() && bad.side_panel_default_path.is_none());
    }

    #[test]
    fn only_one_url_override_survives_and_it_must_be_inside_the_extension() {
        let m = UiManifest::parse(&json!({ "chrome_url_overrides": { "newtab": "nt.html", "history": "h.html" } }));
        assert_eq!(m.overrides, UrlOverrides { newtab: Some("nt.html".into()), history: None, bookmarks: None });
        let m = UiManifest::parse(&json!({ "chrome_url_overrides": { "history": "h.html", "bookmarks": "b.html" } }));
        assert_eq!(m.overrides.history.as_deref(), Some("h.html"));
        assert!(m.overrides.bookmarks.is_none());
        assert_eq!(UiManifest::parse(&json!({ "chrome_url_overrides": { "newtab": "https://evil.example/" } })).overrides, UrlOverrides::default());
    }

    #[test]
    fn settings_overrides_keep_valid_web_urls_and_search_providers() {
        let m = UiManifest::parse(&json!({ "chrome_settings_overrides": {
            "homepage": "https://home.example/", "startup_pages": ["https://a.example/", "file:///etc/passwd"],
            "search_provider": { "name": "Ex", "keyword": "ex", "search_url": "https://ex.example/?q={searchTerms}", "is_default": true }
        } }));
        assert_eq!(m.homepage.as_deref(), Some("https://home.example/"));
        assert_eq!(m.startup_pages, ["https://a.example/"]);
        let p = m.search_provider.expect("provider");
        assert!(p.is_default && p.encoding == "UTF-8");
        assert_eq!(search_url_for(&p, "a b&c"), "https://ex.example/?q=a+b%26c");
        // No placeholder: not a usable engine.
        assert!(UiManifest::parse(&json!({ "chrome_settings_overrides": { "search_provider": { "name": "x", "keyword": "x", "search_url": "https://x.example/" } } })).search_provider.is_none());
    }

    #[test]
    fn protocol_handlers_follow_the_safelist_and_template_rules() {
        let m = UiManifest::parse(&json!({ "protocol_handlers": [
            { "protocol": "mailto", "name": "Mail", "uriTemplate": "https://mail.example/?to=%s" },
            { "protocol": "web+coffee", "name": "Coffee", "uriTemplate": "https://c.example/%s" },
            { "protocol": "http", "name": "No", "uriTemplate": "https://c.example/%s" },
            { "protocol": "tel", "name": "No2", "uriTemplate": "https://c.example/" },
            { "protocol": "web+Bad", "name": "No3", "uriTemplate": "https://c.example/%s" }
        ] }));
        assert_eq!(m.protocol_handlers.iter().map(|h| h.protocol.as_str()).collect::<Vec<_>>(), ["mailto", "web+coffee"]);
        assert_eq!(handler_url(&m.protocol_handlers[0], "mailto:a@b.c"), "https://mail.example/?to=mailto%3Aa%40b.c");
    }

    #[test]
    fn button_kind_follows_the_manifest_version() {
        assert_eq!(button_kind(&json!({ "manifest_version": 3, "action": {} })), Some(ButtonKind::Browser));
        assert_eq!(button_kind(&json!({ "manifest_version": 2, "browser_action": {} })), Some(ButtonKind::Browser));
        assert_eq!(button_kind(&json!({ "manifest_version": 2, "page_action": {} })), Some(ButtonKind::Page));
        assert_eq!(button_kind(&json!({ "manifest_version": 3, "page_action": {} })), None);
        assert_eq!(button_kind(&json!({ "manifest_version": 3 })), None);
    }
}
