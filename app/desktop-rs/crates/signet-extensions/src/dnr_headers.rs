//! `responseHeaders` and `excludedResponseHeaders` conditions of `declarativeNetRequest` rules.
//!
//! A rule with one of them cannot be judged when the request starts: it is evaluated once the response headers are known
//! (`DnrEngine::headers_received`), and never before. Header names are compared case-insensitively. Values support `*`
//! (any run of characters) and `?` (zero or one character), both escapable with a backslash, case-insensitively.

use regex::{Regex, RegexBuilder};
use serde_json::Value;

/// One `HeaderInfo`.
#[derive(Debug, Clone)]
pub struct HeaderCond {
    name: String,
    values: Vec<Regex>,
    excluded: Vec<Regex>,
}

/// The two lists of a condition.
#[derive(Debug, Clone, Default)]
pub struct ResponseCond {
    include: Vec<HeaderCond>,
    exclude: Vec<HeaderCond>,
}

/// A value pattern as a regex (`*` and `?` wildcards, backslash escapes).
fn value_regex(pattern: &str) -> Option<Regex> {
    let mut re = String::from("^");
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push_str(".?"),
            '\\' => match chars.next() {
                Some(n) => re.push_str(&regex::escape(&n.to_string())),
                None => re.push_str("\\\\"),
            },
            other => re.push_str(&regex::escape(&other.to_string())),
        }
    }
    re.push('$');
    RegexBuilder::new(&re).case_insensitive(true).dot_matches_new_line(true).build().ok()
}

fn parse_list(v: Option<&Value>) -> Vec<HeaderCond> {
    let patterns = |h: &Value, key: &str| -> Vec<Regex> { h.get(key).and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|s| s.as_str()).filter_map(value_regex).collect()).unwrap_or_default() };
    v.and_then(|l| l.as_array())
        .map(|l| {
            l.iter()
                .filter_map(|h| Some(HeaderCond { name: h.get("header")?.as_str()?.to_lowercase(), values: patterns(h, "values"), excluded: patterns(h, "excludedValues") }))
                .collect()
        })
        .unwrap_or_default()
}

impl ResponseCond {
    /// The conditions of a rule's `condition` object, or None when it has none.
    pub fn parse(condition: &serde_json::Map<String, Value>) -> Option<ResponseCond> {
        let c = ResponseCond { include: parse_list(condition.get("responseHeaders")), exclude: parse_list(condition.get("excludedResponseHeaders")) };
        (!c.include.is_empty() || !c.exclude.is_empty()).then_some(c)
    }

    /// Does the response match? At least one `responseHeaders` entry must match and no `excludedResponseHeaders` one.
    pub fn matches(&self, headers: &[(String, Vec<String>)]) -> bool {
        let hit = |c: &HeaderCond| {
            headers.iter().filter(|(k, _)| k.to_lowercase() == c.name).any(|(_, vals)| {
                let ok = c.values.is_empty() || vals.iter().any(|v| c.values.iter().any(|re| re.is_match(v)));
                let banned = vals.iter().any(|v| c.excluded.iter().any(|re| re.is_match(v)));
                ok && !banned
            })
        };
        (self.include.is_empty() || self.include.iter().any(hit)) && !self.exclude.iter().any(hit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cond(v: Value) -> ResponseCond {
        ResponseCond::parse(v.as_object().unwrap()).unwrap()
    }
    fn headers(list: &[(&str, &str)]) -> Vec<(String, Vec<String>)> {
        list.iter().map(|(k, v)| (k.to_string(), vec![v.to_string()])).collect()
    }

    #[test]
    fn no_condition_is_none() {
        assert!(ResponseCond::parse(json!({ "urlFilter": "a" }).as_object().unwrap()).is_none());
    }

    #[test]
    fn a_header_must_be_present_and_its_value_match() {
        let c = cond(json!({ "responseHeaders": [{ "header": "content-type", "values": ["text/*", "application/json"] }] }));
        assert!(c.matches(&headers(&[("Content-Type", "text/html; charset=utf-8")])));
        assert!(c.matches(&headers(&[("content-type", "APPLICATION/JSON")])));
        assert!(!c.matches(&headers(&[("content-type", "image/png")])));
        assert!(!c.matches(&headers(&[("x-other", "text/html")])));
        // Without values the presence is enough.
        assert!(cond(json!({ "responseHeaders": [{ "header": "x-a" }] })).matches(&headers(&[("X-A", "")])));
    }

    #[test]
    fn excluded_values_and_excluded_headers() {
        let c = cond(json!({ "responseHeaders": [{ "header": "x-a", "excludedValues": ["bad*"] }] }));
        assert!(c.matches(&headers(&[("x-a", "fine")])));
        assert!(!c.matches(&headers(&[("x-a", "bad one")])));
        let ex = cond(json!({ "excludedResponseHeaders": [{ "header": "x-block", "values": ["1"] }] }));
        assert!(ex.matches(&headers(&[("x-block", "2")])));
        assert!(ex.matches(&headers(&[])));
        assert!(!ex.matches(&headers(&[("x-block", "1")])));
    }

    #[test]
    fn wildcards_and_escapes() {
        let c = cond(json!({ "responseHeaders": [{ "header": "x", "values": ["a?c", "q\\*"] }] }));
        assert!(c.matches(&headers(&[("x", "abc")])) && c.matches(&headers(&[("x", "ac")])));
        assert!(!c.matches(&headers(&[("x", "abbc")])));
        assert!(c.matches(&headers(&[("x", "q*")])) && !c.matches(&headers(&[("x", "qq")])));
    }
}
