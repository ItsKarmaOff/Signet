//! The `favicon` permission endpoint: `chrome-extension://<id>/_favicon/?pageUrl=<url>&size=<n>`. This file only parses
//! and validates the request and derives the icon address; the app answers it from Signet's favicon cache.

use url::Url;

/// Largest size a page may ask for, in pixels.
pub const MAX_SIZE: u32 = 256;
/// Size used when the request has none.
pub const DEFAULT_SIZE: u32 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaviconRequest {
    pub page_url: String,
    pub size: u32,
}

/// Is `path` (of a `chrome-extension://` URL) the favicon endpoint?
pub fn is_endpoint(path: &str) -> bool {
    path.trim_matches('/') == "_favicon"
}

/// Parses the request. `pageUrl` must be an http(s) URL, `size` a whole number from 1 to [`MAX_SIZE`] (absent: 16).
/// Returns `None` for anything else, which the app answers with a 400.
pub fn parse_request(url: &str) -> Option<FaviconRequest> {
    let u = Url::parse(url).ok()?;
    if !is_endpoint(u.path()) {
        return None;
    }
    let mut page = None;
    let mut size = DEFAULT_SIZE;
    for (k, v) in u.query_pairs() {
        match k.as_ref() {
            "pageUrl" => page = Some(v.into_owned()),
            "size" => size = v.parse::<u32>().ok().filter(|s| (1..=MAX_SIZE).contains(s))?,
            _ => {}
        }
    }
    let page = page.filter(|p| matches!(Url::parse(p).map(|u| u.scheme().to_string()).as_deref(), Ok("http") | Ok("https")))?;
    Some(FaviconRequest { page_url: page, size })
}

/// Does the extension hold the `favicon` permission?
pub fn permitted(permissions: &[String]) -> bool {
    permissions.iter().any(|p| p == "favicon")
}

/// The conventional icon address of a page's site, used when the cache has nothing for the page.
pub fn fallback_icon_url(page_url: &str) -> Option<String> {
    let u = Url::parse(page_url).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| format!("{}://{}/favicon.ico", u.scheme(), u.host_str().map(|h| u.port().map(|p| format!("{h}:{p}")).unwrap_or_else(|| h.to_string())).unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_endpoint_is_the_underscore_favicon_folder() {
        assert!(is_endpoint("/_favicon/") && is_endpoint("/_favicon") && !is_endpoint("/_favicon/x") && !is_endpoint("/"));
    }

    #[test]
    fn requests_need_an_http_page_and_a_sane_size() {
        let r = parse_request("chrome-extension://abc/_favicon/?pageUrl=https%3A%2F%2Fa.example%2Fx&size=32").expect("request");
        assert_eq!((r.page_url.as_str(), r.size), ("https://a.example/x", 32));
        assert_eq!(parse_request("chrome-extension://abc/_favicon/?pageUrl=http://a.example/").map(|r| r.size), Some(16));
        assert!(parse_request("chrome-extension://abc/_favicon/").is_none());
        assert!(parse_request("chrome-extension://abc/_favicon/?pageUrl=file:///etc/passwd").is_none());
        assert!(parse_request("chrome-extension://abc/_favicon/?pageUrl=https://a.example/&size=0").is_none());
        assert!(parse_request("chrome-extension://abc/_favicon/?pageUrl=https://a.example/&size=9999").is_none());
        assert!(parse_request("chrome-extension://abc/_favicon/?pageUrl=https://a.example/&size=x").is_none());
        assert!(parse_request("chrome-extension://abc/other?pageUrl=https://a.example/").is_none());
    }

    #[test]
    fn the_permission_and_the_fallback_address() {
        assert!(permitted(&["tabs".into(), "favicon".into()]) && !permitted(&["tabs".into()]));
        assert_eq!(fallback_icon_url("https://a.example/deep/page?q=1").as_deref(), Some("https://a.example/favicon.ico"));
        assert_eq!(fallback_icon_url("http://a.example:8080/x").as_deref(), Some("http://a.example:8080/favicon.ico"));
        assert!(fallback_icon_url("chrome://settings").is_none());
    }
}
