//! `chrome.cookies`: argument parsing, host permission checks, matching and the Chrome `Cookie` shape.
//!
//! The cookie jar belongs to CEF (one cookie manager per profile). The app reads and writes it, this module decides what a
//! call means: which cookies match, what `set` must write, what the result looks like. Cookie records cross the boundary
//! as [`CookieRec`] (serde), expiration in seconds like `Cookie.expirationDate`.
//!
//! Limits: CEF's cookie struct has no partition key, so partitioned cookies cannot be read or written (a `partitionKey`
//! makes reads return nothing and writes fail with an explicit error). `onChanged` cannot be observed from CEF: the app
//! diffs the jar ([`diff`]) and the changes made through this API are reported by the app after they succeed.

use crate::common::{ApiError, ApiResult};
use crate::datacommon::{invocation_error, object_arg, opt_bool, opt_f64, opt_str, req_str};
use crate::urlmatch::{can_access_url, Access};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

pub const SAME_SITES: [&str; 4] = ["unspecified", "no_restriction", "lax", "strict"];

/// `onChanged` causes.
pub const CAUSES: [&str; 5] = ["evicted", "expired", "explicit", "expired_overwrite", "overwrite"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct CookieRec {
    pub name: String,
    pub value: String,
    /// With a leading dot for domain cookies, bare host for host-only ones.
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: String,
    /// Seconds since the epoch; None = session cookie.
    pub expiration_date: Option<f64>,
    /// Seconds since the epoch (ordering only, not exposed).
    pub creation: f64,
    pub store_id: String,
}

impl CookieRec {
    pub fn host_only(&self) -> bool {
        !self.domain.starts_with('.')
    }

    pub fn session(&self) -> bool {
        self.expiration_date.is_none()
    }

    /// `cookies.Cookie`.
    pub fn to_chrome(&self) -> Value {
        let mut v = json!({
            "name": self.name, "value": self.value, "domain": self.domain, "hostOnly": self.host_only(),
            "path": self.path, "secure": self.secure, "httpOnly": self.http_only,
            "sameSite": if SAME_SITES.contains(&self.same_site.as_str()) { self.same_site.as_str() } else { "unspecified" },
            "session": self.session(), "storeId": self.store_id,
        });
        if let Some(e) = self.expiration_date {
            v["expirationDate"] = json!(e);
        }
        v
    }

    /// URL that identifies the cookie for permission checks and `onChanged`.
    pub fn url(&self) -> String {
        format!("{}://{}{}", if self.secure { "https" } else { "http" }, self.domain.trim_start_matches('.'), if self.path.is_empty() { "/" } else { &self.path })
    }

    fn key(&self) -> (String, String, String, String) {
        (self.name.clone(), self.domain.clone(), self.path.clone(), self.store_id.clone())
    }
}

/// Domain matching of RFC 6265: host-only cookies need the same host, domain cookies match the domain and its subdomains.
pub fn domain_matches(cookie_domain: &str, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    match cookie_domain.strip_prefix('.') {
        Some(d) => host == d.to_ascii_lowercase() || host.ends_with(&format!(".{}", d.to_ascii_lowercase())),
        None => host == cookie_domain.to_ascii_lowercase(),
    }
}

/// Path matching of RFC 6265.
pub fn path_matches(cookie_path: &str, request_path: &str) -> bool {
    let cp = if cookie_path.is_empty() { "/" } else { cookie_path };
    if request_path == cp {
        return true;
    }
    request_path.starts_with(cp) && (cp.ends_with('/') || request_path[cp.len()..].starts_with('/'))
}

/// Would the browser send this cookie to `url`?
pub fn matches_url(c: &CookieRec, url: &Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    let secure_ok = !c.secure || matches!(url.scheme(), "https" | "wss") || host == "localhost";
    domain_matches(&c.domain, host) && path_matches(&c.path, url.path()) && secure_ok
}

fn parse_url(raw: &str) -> ApiResult<Url> {
    match Url::parse(raw) {
        Ok(u) if u.host_str().is_some() => Ok(u),
        _ => Err(ApiError::new(format!("Invalid url: \"{raw}\"."))),
    }
}

fn check_host(access: &Access, ext: &str, url: &str) -> ApiResult<()> {
    if can_access_url(access, ext, url) {
        Ok(())
    } else {
        Err(ApiError::new(format!("No host permissions for cookies at url: \"{url}\".")))
    }
}

fn partition_present(o: &serde_json::Map<String, Value>) -> bool {
    matches!(o.get("partitionKey"), Some(Value::Object(_)))
}

/// Details of `get` and `remove`: url, name, store.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyDetails {
    pub url: String,
    pub name: String,
    pub store_id: Option<String>,
    pub partitioned: bool,
}

pub fn parse_key_details(method: &str, args: &[Value], access: &Access, ext: &str) -> ApiResult<KeyDetails> {
    let sig = "object details, function callback";
    let o = object_arg(args, 0, method, sig, "details")?;
    let url = req_str(o, "url", method, sig, "details")?;
    let name = req_str(o, "name", method, sig, "details")?;
    let store_id = opt_str(o, "storeId", method, sig, "details")?;
    parse_url(&url)?;
    check_host(access, ext, &url)?;
    Ok(KeyDetails { url, name, store_id, partitioned: partition_present(o) })
}

/// `cookies.get`: the best match (longest path, then oldest) among the cookies of the store.
pub fn pick(cookies: &[CookieRec], d: &KeyDetails) -> Option<CookieRec> {
    if d.partitioned {
        return None;
    }
    let url = Url::parse(&d.url).ok()?;
    let mut hits: Vec<&CookieRec> = cookies.iter().filter(|c| c.name == d.name && matches_url(c, &url)).collect();
    hits.sort_by(|a, b| b.path.len().cmp(&a.path.len()).then(a.creation.partial_cmp(&b.creation).unwrap_or(std::cmp::Ordering::Equal)));
    hits.first().map(|c| (*c).clone())
}

/// Filter of `getAll`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Filter {
    pub url: Option<String>,
    pub name: Option<String>,
    pub domain: Option<String>,
    pub path: Option<String>,
    pub secure: Option<bool>,
    pub session: Option<bool>,
    pub store_id: Option<String>,
    pub partitioned: bool,
}

pub fn parse_filter(args: &[Value], access: &Access, ext: &str) -> ApiResult<Filter> {
    let m = "cookies.getAll";
    let sig = "object details, function callback";
    let o = object_arg(args, 0, m, sig, "details")?;
    let f = Filter {
        url: opt_str(o, "url", m, sig, "details")?,
        name: opt_str(o, "name", m, sig, "details")?,
        domain: opt_str(o, "domain", m, sig, "details")?,
        path: opt_str(o, "path", m, sig, "details")?,
        secure: opt_bool(o, "secure", m, sig, "details")?,
        session: opt_bool(o, "session", m, sig, "details")?,
        store_id: opt_str(o, "storeId", m, sig, "details")?,
        partitioned: partition_present(o),
    };
    if let Some(u) = &f.url {
        parse_url(u)?;
        check_host(access, ext, u)?;
    }
    Ok(f)
}

/// `cookies.getAll`: cookies that match the filter and whose domain the extension may access.
pub fn select(cookies: &[CookieRec], f: &Filter, access: &Access, ext: &str) -> Vec<CookieRec> {
    if f.partitioned {
        return vec![];
    }
    let url = f.url.as_deref().and_then(|u| Url::parse(u).ok());
    cookies
        .iter()
        .filter(|c| f.name.as_ref().is_none_or(|n| *n == c.name))
        .filter(|c| url.as_ref().is_none_or(|u| matches_url(c, u)))
        .filter(|c| f.domain.as_ref().is_none_or(|d| domain_matches(&format!(".{}", d.trim_start_matches('.')), c.domain.trim_start_matches('.'))))
        .filter(|c| f.path.as_ref().is_none_or(|p| *p == c.path))
        .filter(|c| f.secure.is_none_or(|s| s == c.secure))
        .filter(|c| f.session.is_none_or(|s| s == c.session()))
        .filter(|c| can_access_url(access, ext, &c.url()))
        .cloned()
        .collect()
}

/// What `set` writes, plus the key to read it back.
#[derive(Debug, Clone, PartialEq)]
pub struct SetPlan {
    pub url: String,
    pub cookie: CookieRec,
    /// The expiration is already in the past: the cookie is deleted instead of written.
    pub expired: bool,
    pub store_id: Option<String>,
}

fn bad_text(s: &str) -> bool {
    s.chars().any(|c| c.is_control() || c == ';')
}

pub fn parse_set(args: &[Value], access: &Access, ext: &str, now_secs: f64) -> ApiResult<SetPlan> {
    let m = "cookies.set";
    let sig = "object details, function callback";
    let o = object_arg(args, 0, m, sig, "details")?;
    let url = req_str(o, "url", m, sig, "details")?;
    let name = opt_str(o, "name", m, sig, "details")?.unwrap_or_default();
    let value = opt_str(o, "value", m, sig, "details")?.unwrap_or_default();
    let domain = opt_str(o, "domain", m, sig, "details")?;
    let path = opt_str(o, "path", m, sig, "details")?;
    let secure = opt_bool(o, "secure", m, sig, "details")?.unwrap_or(false);
    let http_only = opt_bool(o, "httpOnly", m, sig, "details")?.unwrap_or(false);
    let same_site = opt_str(o, "sameSite", m, sig, "details")?.unwrap_or_else(|| "unspecified".into());
    let expiration = opt_f64(o, "expirationDate", m, sig, "details")?;
    let store_id = opt_str(o, "storeId", m, sig, "details")?;
    if !SAME_SITES.contains(&same_site.as_str()) {
        return Err(invocation_error(m, sig, "details", &format!("Property 'sameSite': Value must be one of {}.", SAME_SITES.join(", "))));
    }
    let parsed = parse_url(&url)?;
    check_host(access, ext, &url)?;
    let fail = || ApiError::new(format!("Failed to parse or set cookie named \"{name}\"."));
    if partition_present(o) {
        return Err(ApiError::new("Partitioned cookies are not supported in Signet."));
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    // A domain must cover the URL's host (a leading dot is optional).
    let cookie_domain = match domain.as_deref().filter(|d| !d.is_empty()) {
        Some(d) => {
            let bare = d.trim_start_matches('.').to_ascii_lowercase();
            if !domain_matches(&format!(".{bare}"), &host) {
                return Err(fail());
            }
            format!(".{bare}")
        }
        None => host.clone(),
    };
    // Default path: the directory of the URL's path.
    let cookie_path = match path.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => p.to_string(),
        None => {
            let p = parsed.path();
            match p.rfind('/') {
                Some(0) | None => "/".to_string(),
                Some(i) => p[..i].to_string(),
            }
        }
    };
    if bad_text(&name) || bad_text(&value) || !cookie_path.starts_with('/') {
        return Err(fail());
    }
    if same_site == "no_restriction" && !secure {
        return Err(fail());
    }
    if (name.starts_with("__Secure-") || name.starts_with("__Host-")) && !secure {
        return Err(fail());
    }
    if name.starts_with("__Host-") && (cookie_path != "/" || cookie_domain.starts_with('.')) {
        return Err(fail());
    }
    if secure && parsed.scheme() != "https" && host != "localhost" {
        return Err(fail());
    }
    let expired = expiration.is_some_and(|e| e <= now_secs);
    Ok(SetPlan {
        url,
        cookie: CookieRec { name, value, domain: cookie_domain, path: cookie_path, secure, http_only, same_site, expiration_date: expiration, creation: now_secs, store_id: store_id.clone().unwrap_or_default() },
        expired,
        store_id,
    })
}

/// Result of `remove`: `{ url, name, storeId }`.
pub fn removed_details(d: &KeyDetails, store_id: &str) -> Value {
    json!({ "url": d.url, "name": d.name, "storeId": d.store_id.clone().unwrap_or_else(|| store_id.to_string()) })
}

/// One change of the jar.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub removed: bool,
    pub cookie: CookieRec,
    pub cause: &'static str,
}

impl Change {
    /// `cookies.OnChangedCauseType` payload (`changeInfo`).
    pub fn to_chrome(&self) -> Value {
        json!({ "removed": self.removed, "cookie": self.cookie.to_chrome(), "cause": self.cause })
    }
}

/// Differences between two snapshots of the same store. A cookie whose value or flags changed is `overwrite` (the old one
/// removed, the new one added); one that is gone is `expired` when its expiration passed, `explicit` otherwise.
pub fn diff(old: &[CookieRec], new: &[CookieRec], now_secs: f64) -> Vec<Change> {
    let mut out = Vec::new();
    for o in old {
        match new.iter().find(|n| n.key() == o.key()) {
            None => {
                let expired = o.expiration_date.is_some_and(|e| e <= now_secs);
                out.push(Change { removed: true, cookie: o.clone(), cause: if expired { "expired" } else { "explicit" } });
            }
            Some(n) if n.value != o.value || n.secure != o.secure || n.http_only != o.http_only || n.same_site != o.same_site || n.expiration_date != o.expiration_date => {
                out.push(Change { removed: true, cookie: o.clone(), cause: "overwrite" });
                out.push(Change { removed: false, cookie: n.clone(), cause: "explicit" });
            }
            Some(_) => {}
        }
    }
    for n in new {
        if !old.iter().any(|o| o.key() == n.key()) {
            out.push(Change { removed: false, cookie: n.clone(), cause: "explicit" });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn acc(o: &[&str]) -> Access {
        Access { permissions: vec!["cookies".into()], origins: o.iter().map(|s| s.to_string()).collect() }
    }

    fn c(name: &str, domain: &str, path: &str) -> CookieRec {
        CookieRec { name: name.into(), value: "v".into(), domain: domain.into(), path: path.into(), same_site: "lax".into(), store_id: "0".into(), ..Default::default() }
    }

    #[test]
    fn domain_and_path_rules() {
        assert!(domain_matches(".example.com", "a.example.com"));
        assert!(domain_matches(".example.com", "example.com"));
        assert!(!domain_matches("example.com", "a.example.com"));
        assert!(!domain_matches(".example.com", "badexample.com"));
        assert!(path_matches("/a", "/a/b"));
        assert!(!path_matches("/a", "/ab"));
        assert!(path_matches("/", "/anything"));
    }

    #[test]
    fn chrome_shape() {
        let mut k = c("n", ".example.com", "/");
        k.expiration_date = Some(10.5);
        k.same_site = "no_restriction".into();
        let v = k.to_chrome();
        assert_eq!(v["hostOnly"], json!(false));
        assert_eq!(v["session"], json!(false));
        assert_eq!(v["expirationDate"], json!(10.5));
        assert_eq!(v["sameSite"], json!("no_restriction"));
        assert!(c("n", "example.com", "/").to_chrome().get("expirationDate").is_none());
    }

    #[test]
    fn get_needs_host_permission_and_picks_longest_path() {
        let args = [json!({ "url": "https://example.com/a/b", "name": "n" })];
        let e = parse_key_details("cookies.get", &args, &acc(&[]), EXT).unwrap_err();
        assert_eq!(e.0, "No host permissions for cookies at url: \"https://example.com/a/b\".");
        let d = parse_key_details("cookies.get", &args, &acc(&["https://example.com/*"]), EXT).unwrap();
        let jar = [c("n", "example.com", "/"), c("n", "example.com", "/a")];
        assert_eq!(pick(&jar, &d).map(|k| k.path), Some("/a".to_string()));
    }

    #[test]
    fn invalid_url_error() {
        let args = [json!({ "url": "nope", "name": "n" })];
        assert_eq!(parse_key_details("cookies.get", &args, &acc(&["<all_urls>"]), EXT).unwrap_err().0, "Invalid url: \"nope\".");
    }

    #[test]
    fn get_all_filters_and_hides_inaccessible_domains() {
        let jar = [c("a", ".example.com", "/"), c("b", "other.org", "/"), { let mut s = c("s", "example.com", "/"); s.secure = true; s }];
        let f = parse_filter(&[json!({})], &acc(&["https://*.example.com/*", "http://*.example.com/*"]), EXT).unwrap();
        let names: Vec<_> = select(&jar, &f, &acc(&["https://*.example.com/*", "http://*.example.com/*"]), EXT).into_iter().map(|k| k.name).collect();
        assert_eq!(names, vec!["a", "s"]);
        let f = parse_filter(&[json!({ "domain": "example.com", "secure": true })], &acc(&["<all_urls>"]), EXT).unwrap();
        let names: Vec<_> = select(&jar, &f, &acc(&["<all_urls>"]), EXT).into_iter().map(|k| k.name).collect();
        assert_eq!(names, vec!["s"]);
    }

    #[test]
    fn set_defaults_and_failures() {
        let a = acc(&["<all_urls>"]);
        let p = parse_set(&[json!({ "url": "https://example.com/dir/page", "name": "x", "value": "1" })], &a, EXT, 100.0).unwrap();
        assert_eq!((p.cookie.domain.as_str(), p.cookie.path.as_str()), ("example.com", "/dir"));
        assert!(!p.expired);
        let p = parse_set(&[json!({ "url": "https://www.example.com/", "name": "x", "domain": "example.com", "expirationDate": 50 })], &a, EXT, 100.0).unwrap();
        assert_eq!(p.cookie.domain, ".example.com");
        assert!(p.expired);
        let e = parse_set(&[json!({ "url": "https://example.com/", "name": "x", "domain": "other.com" })], &a, EXT, 1.0).unwrap_err();
        assert_eq!(e.0, "Failed to parse or set cookie named \"x\".");
        assert!(parse_set(&[json!({ "url": "https://example.com/", "name": "x", "sameSite": "no_restriction" })], &a, EXT, 1.0).is_err());
        assert!(parse_set(&[json!({ "url": "https://example.com/", "name": "__Host-x", "secure": true, "domain": "example.com" })], &a, EXT, 1.0).is_err());
        assert!(parse_set(&[json!({ "url": "https://example.com/", "name": "x", "partitionKey": {} })], &a, EXT, 1.0).is_err());
    }

    #[test]
    fn diff_reports_causes() {
        let mut a = c("a", "example.com", "/");
        a.expiration_date = Some(5.0);
        let b = c("b", "example.com", "/");
        let mut b2 = b.clone();
        b2.value = "w".into();
        let fresh = c("n", "example.com", "/");
        let ch = diff(&[a, b], &[b2, fresh], 10.0);
        let causes: Vec<_> = ch.iter().map(|c| (c.cookie.name.as_str(), c.removed, c.cause)).collect();
        assert_eq!(causes, vec![("a", true, "expired"), ("b", true, "overwrite"), ("b", false, "explicit"), ("n", false, "explicit")]);
    }
}
