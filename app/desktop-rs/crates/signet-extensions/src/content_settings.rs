//! `chrome.contentSettings`: rules per content type with Chrome's value sets, pattern validation, precedence (the most
//! specific pattern wins, then the latest rule) and the `incognito_session_only` scope (kept in memory only).
//!
//! The rules are stored in `extension-content-settings.json`. [`ContentSettings::effective`] gives the value that rules
//! impose for a page: the browser layer can consult it where it decides (permission requests, popups, cookies, scripts).
//! Nothing here changes CEF by itself.

use crate::common::{ApiError, ApiResult, JsonStore};
use crate::datacommon::{invocation_error, object_arg, opt_bool, opt_str};
use crate::urlmatch::{is_valid_pattern, url_matches};
use serde_json::{json, Value};
use std::path::PathBuf;

/// Content types with their allowed values and Chrome's default.
pub const TYPES: [(&str, &[&str], &str); 15] = [
    ("automaticDownloads", &["allow", "block", "ask"], "ask"),
    ("autoVerify", &["allow", "block"], "allow"),
    ("camera", &["allow", "block", "ask"], "ask"),
    ("clipboard", &["allow", "block", "ask"], "ask"),
    ("cookies", &["allow", "block", "session_only"], "allow"),
    ("fullscreen", &["allow"], "allow"),
    ("images", &["allow", "block"], "allow"),
    ("javascript", &["allow", "block"], "allow"),
    ("location", &["allow", "block", "ask"], "ask"),
    ("microphone", &["allow", "block", "ask"], "ask"),
    ("mouselock", &["allow"], "allow"),
    ("notifications", &["allow", "block", "ask"], "ask"),
    ("plugins", &["allow", "block", "detect_important_content"], "detect_important_content"),
    ("popups", &["allow", "block"], "block"),
    ("unsandboxedPlugins", &["allow", "block", "ask"], "ask"),
];

pub fn spec(content_type: &str) -> Option<(&'static [&'static str], &'static str)> {
    TYPES.iter().find(|(n, _, _)| *n == content_type).map(|(_, v, d)| (*v, *d))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub extension: String,
    pub content_type: String,
    pub primary: String,
    pub secondary: String,
    pub resource: String,
    pub setting: String,
    pub incognito_only: bool,
    pub seq: u64,
}

pub struct ContentSettings {
    rules: Vec<Rule>,
    seq: u64,
    store: JsonStore,
}

/// How narrow a pattern is (bigger = more specific).
fn specificity(p: &str) -> u32 {
    if p == "<all_urls>" || p == "*://*/*" {
        return 0;
    }
    let Some((scheme, rest)) = p.split_once("://") else { return 1 };
    let host = rest.split('/').next().unwrap_or("");
    let mut s = if scheme == "*" { 1 } else { 10 };
    s += if host == "*" {
        0
    } else if host.starts_with("*.") {
        20 + host.matches('.').count() as u32
    } else {
        100
    };
    if rest.split_once('/').is_some_and(|(_, path)| !path.is_empty() && path != "*") {
        s += 5;
    }
    s
}

fn any_pattern(p: &str) -> bool {
    p.is_empty() || p == "*" || is_valid_pattern(p)
}

fn pattern_hits(pattern: &str, url: &str) -> bool {
    match pattern {
        "" | "*" | "<all_urls>" => true,
        p => url_matches(p, url),
    }
}

impl ContentSettings {
    pub fn load(path: PathBuf) -> Self {
        let store = JsonStore::new(path);
        let mut rules = Vec::new();
        let mut seq = 0;
        if let Some(list) = store.read().and_then(|v| v.as_array().cloned()) {
            for r in list {
                let s = |k: &str| r.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
                let Some((values, _)) = spec(&s("type")) else { continue };
                if !values.contains(&s("setting").as_str()) {
                    continue;
                }
                seq += 1;
                rules.push(Rule { extension: s("extension"), content_type: s("type"), primary: s("primary"), secondary: s("secondary"), resource: s("resource"), setting: s("setting"), incognito_only: false, seq });
            }
        }
        ContentSettings { rules, seq, store }
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn flush(&mut self) {
        let v = Value::Array(
            self.rules
                .iter()
                .filter(|r| !r.incognito_only)
                .map(|r| json!({ "extension": r.extension, "type": r.content_type, "primary": r.primary, "secondary": r.secondary, "resource": r.resource, "setting": r.setting }))
                .collect(),
        );
        self.store.flush(&v);
    }

    /// Forgets the rules of an extension (uninstalled).
    pub fn remove_extension(&mut self, id: &str) {
        self.rules.retain(|r| r.extension != id);
        self.store.request();
    }

    /// The setting rules impose for the page, None when no rule applies (the browser's own default holds).
    /// `active` says which extensions count (enabled ones).
    pub fn effective(&self, content_type: &str, primary_url: &str, secondary_url: &str, incognito: bool, resource: &str, active: &dyn Fn(&str) -> bool) -> Option<String> {
        self.rules
            .iter()
            .filter(|r| r.content_type == content_type && active(&r.extension) && (!r.incognito_only || incognito) && r.resource == resource)
            .filter(|r| pattern_hits(&r.primary, primary_url) && pattern_hits(&r.secondary, if secondary_url.is_empty() { primary_url } else { secondary_url }))
            .max_by_key(|r| (r.incognito_only, specificity(&r.primary), specificity(&r.secondary), r.seq))
            .map(|r| r.setting.clone())
    }

    pub fn call(&mut self, ext: &str, method: &str, args: &[Value], active: &dyn Fn(&str) -> bool) -> ApiResult<Value> {
        let rest = method.strip_prefix("contentSettings.").unwrap_or(method);
        let (ctype, op) = rest.split_once('.').ok_or_else(|| ApiError::new(format!("Unknown Extension API - {method}")))?;
        let (values, default) = spec(ctype).ok_or_else(|| ApiError::new(format!("Unknown Extension API - {method}")))?;
        match op {
            "get" => {
                let sig = "object details, function callback";
                let o = object_arg(args, 0, method, sig, "details")?;
                let primary = opt_str(o, "primaryUrl", method, sig, "details")?.ok_or_else(|| invocation_error(method, sig, "details", "Missing required property 'primaryUrl'."))?;
                let secondary = opt_str(o, "secondaryUrl", method, sig, "details")?.unwrap_or_default();
                let incognito = opt_bool(o, "incognito", method, sig, "details")?.unwrap_or(false);
                let resource = opt_str(o, "resourceIdentifier", method, sig, "details")?.unwrap_or_default();
                if url::Url::parse(&primary).is_err() {
                    return Err(ApiError::new(format!("{primary} is not a valid URL.")));
                }
                let setting = self.effective(ctype, &primary, &secondary, incognito, &resource, active).unwrap_or_else(|| default.to_string());
                Ok(json!({ "setting": setting }))
            }
            "set" => {
                let sig = "object details, function callback";
                let o = object_arg(args, 0, method, sig, "details")?;
                let primary = opt_str(o, "primaryPattern", method, sig, "details")?.ok_or_else(|| invocation_error(method, sig, "details", "Missing required property 'primaryPattern'."))?;
                let secondary = opt_str(o, "secondaryPattern", method, sig, "details")?.unwrap_or_default();
                let setting = opt_str(o, "setting", method, sig, "details")?.ok_or_else(|| invocation_error(method, sig, "details", "Missing required property 'setting'."))?;
                let scope = opt_str(o, "scope", method, sig, "details")?.unwrap_or_else(|| "regular".into());
                let resource = opt_str(o, "resourceIdentifier", method, sig, "details")?.unwrap_or_default();
                if !["regular", "incognito_session_only"].contains(&scope.as_str()) {
                    return Err(invocation_error(method, sig, "details", "Property 'scope': Value must be one of regular, incognito_session_only."));
                }
                if !values.contains(&setting.as_str()) {
                    return Err(ApiError::new(format!("The setting \"{setting}\" is not allowed for {ctype}.")));
                }
                for p in [&primary, &secondary] {
                    if !any_pattern(p) {
                        return Err(ApiError::new(format!("The pattern \"{p}\" is invalid.")));
                    }
                }
                let incognito_only = scope == "incognito_session_only";
                self.rules.retain(|r| !(r.extension == ext && r.content_type == ctype && r.primary == primary && r.secondary == secondary && r.resource == resource && r.incognito_only == incognito_only));
                self.seq += 1;
                self.rules.push(Rule { extension: ext.into(), content_type: ctype.into(), primary, secondary, resource, setting, incognito_only, seq: self.seq });
                self.store.request();
                Ok(Value::Null)
            }
            "clear" => {
                let sig = "object details, function callback";
                let scope = match args.first() {
                    Some(Value::Object(o)) => opt_str(o, "scope", method, sig, "details")?.unwrap_or_else(|| "regular".into()),
                    _ => "regular".into(),
                };
                let incognito_only = scope == "incognito_session_only";
                self.rules.retain(|r| !(r.extension == ext && r.content_type == ctype && r.incognito_only == incognito_only));
                self.store.request();
                Ok(Value::Null)
            }
            "getResourceIdentifiers" => Ok(Value::Null),
            _ => Err(ApiError::new(format!("Unknown Extension API - {method}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn cs() -> (ContentSettings, tempfile::TempDir) {
        let d = tempfile::tempdir().expect("tempdir");
        (ContentSettings::load(d.path().join("cs.json")), d)
    }

    fn all(_: &str) -> bool {
        true
    }

    fn run(c: &mut ContentSettings, ext: &str, m: &str, a: Value) -> ApiResult<Value> {
        c.call(ext, m, a.as_array().map(|v| v.as_slice()).unwrap_or(&[]), &all)
    }

    #[test]
    fn defaults_follow_chrome() {
        let (mut c, _d) = cs();
        let g = |c: &mut ContentSettings, t: &str| run(c, A, &format!("contentSettings.{t}.get"), json!([{ "primaryUrl": "https://example.com/" }])).unwrap()["setting"].clone();
        assert_eq!(g(&mut c, "javascript"), json!("allow"));
        assert_eq!(g(&mut c, "popups"), json!("block"));
        assert_eq!(g(&mut c, "notifications"), json!("ask"));
        assert_eq!(g(&mut c, "plugins"), json!("detect_important_content"));
    }

    #[test]
    fn most_specific_pattern_wins() {
        let (mut c, _d) = cs();
        run(&mut c, A, "contentSettings.javascript.set", json!([{ "primaryPattern": "<all_urls>", "setting": "block" }])).unwrap();
        run(&mut c, A, "contentSettings.javascript.set", json!([{ "primaryPattern": "https://*.example.com/*", "setting": "allow" }])).unwrap();
        let g = |c: &mut ContentSettings, u: &str| run(c, A, "contentSettings.javascript.get", json!([{ "primaryUrl": u }])).unwrap()["setting"].clone();
        assert_eq!(g(&mut c, "https://a.example.com/x"), json!("allow"));
        assert_eq!(g(&mut c, "https://other.org/"), json!("block"));
    }

    #[test]
    fn invalid_values_and_patterns_are_rejected() {
        let (mut c, _d) = cs();
        assert_eq!(run(&mut c, A, "contentSettings.images.set", json!([{ "primaryPattern": "<all_urls>", "setting": "ask" }])).unwrap_err().0, "The setting \"ask\" is not allowed for images.");
        assert_eq!(run(&mut c, A, "contentSettings.images.set", json!([{ "primaryPattern": "bad pattern", "setting": "block" }])).unwrap_err().0, "The pattern \"bad pattern\" is invalid.");
        assert!(run(&mut c, A, "contentSettings.images.get", json!([{ "primaryUrl": "nope" }])).is_err());
    }

    #[test]
    fn clear_scope_and_incognito() {
        let (mut c, _d) = cs();
        run(&mut c, A, "contentSettings.cookies.set", json!([{ "primaryPattern": "<all_urls>", "setting": "block" }])).unwrap();
        run(&mut c, A, "contentSettings.cookies.set", json!([{ "primaryPattern": "<all_urls>", "setting": "session_only", "scope": "incognito_session_only" }])).unwrap();
        let g = |c: &mut ContentSettings, inc: bool| run(c, A, "contentSettings.cookies.get", json!([{ "primaryUrl": "https://a.com/", "incognito": inc }])).unwrap()["setting"].clone();
        assert_eq!(g(&mut c, false), json!("block"));
        assert_eq!(g(&mut c, true), json!("session_only"));
        run(&mut c, A, "contentSettings.cookies.clear", json!([{}])).unwrap();
        assert_eq!(g(&mut c, false), json!("allow"));
        assert_eq!(g(&mut c, true), json!("session_only"));
    }

    #[test]
    fn disabled_extensions_do_not_count_and_rules_persist() {
        let (mut c, d) = cs();
        run(&mut c, A, "contentSettings.images.set", json!([{ "primaryPattern": "<all_urls>", "setting": "block" }])).unwrap();
        run(&mut c, B, "contentSettings.popups.set", json!([{ "primaryPattern": "<all_urls>", "setting": "allow", "scope": "incognito_session_only" }])).unwrap();
        assert_eq!(c.effective("images", "https://a.com/", "", false, "", &|id| id != A), None);
        c.flush();
        let again = ContentSettings::load(d.path().join("cs.json"));
        assert_eq!(again.rules().len(), 1);
        assert_eq!(again.effective("images", "https://a.com/", "", false, "", &|_| true), Some("block".into()));
    }

    #[test]
    fn resource_identifiers_are_undefined() {
        let (mut c, _d) = cs();
        assert_eq!(run(&mut c, A, "contentSettings.plugins.getResourceIdentifiers", json!([])).unwrap(), Value::Null);
    }
}
