//! `chrome.history` and `chrome.topSites`: the rules over Signet's history, which keeps one record per URL (visit count and
//! last visit, no visit list). `getVisits` therefore reports the last visit only.
//!
//! The app hands the records in ([`HistoryRec`]) and applies the deletions this module plans.

use crate::common::{ApiError, ApiResult};
use crate::datacommon::{invocation_error, object_arg, opt_f64, opt_str, req_str, valid_url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const DEFAULT_MAX_RESULTS: usize = 100;
pub const DAY_MS: f64 = 86_400_000.0;
pub const TOP_SITES_MAX: usize = 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoryRec {
    pub url: String,
    pub title: String,
    pub visits: u32,
    pub typed: u32,
    /// Milliseconds since the epoch.
    pub last_visit: f64,
}

impl HistoryRec {
    /// `history.HistoryItem`.
    pub fn to_item(&self) -> Value {
        json!({ "id": item_id(&self.url), "url": self.url, "title": self.title, "lastVisitTime": self.last_visit, "visitCount": self.visits, "typedCount": self.typed })
    }
}

/// Stable id of a history item (Chrome uses a numeric string).
pub fn item_id(url: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in url.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    (h % 1_000_000_000).to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchQuery {
    pub text: String,
    pub start: f64,
    pub end: Option<f64>,
    pub max: usize,
}

/// `history.search(query)`; `startTime` defaults to 24 hours ago, `maxResults` to 100.
pub fn parse_search(args: &[Value], now_ms: f64) -> ApiResult<SearchQuery> {
    let m = "history.search";
    let sig = "object query, function callback";
    let o = object_arg(args, 0, m, sig, "query")?;
    let text = req_str(o, "text", m, sig, "query")?;
    let start = opt_f64(o, "startTime", m, sig, "query")?.unwrap_or(now_ms - DAY_MS);
    let end = opt_f64(o, "endTime", m, sig, "query")?;
    let max = match opt_f64(o, "maxResults", m, sig, "query")? {
        Some(n) if n < 0.0 => return Err(invocation_error(m, sig, "query", "Property 'maxResults': Value must be at least 0.")),
        Some(n) => n as usize,
        None => DEFAULT_MAX_RESULTS,
    };
    Ok(SearchQuery { text, start, end, max })
}

/// Records that match, newest first. Every whitespace separated word must appear in the title or the URL.
pub fn search(all: &[HistoryRec], q: &SearchQuery) -> Vec<Value> {
    let words: Vec<String> = q.text.split_whitespace().map(|w| w.to_lowercase()).collect();
    let mut hits: Vec<&HistoryRec> = all
        .iter()
        .filter(|r| r.last_visit >= q.start && q.end.is_none_or(|e| r.last_visit < e))
        .filter(|r| {
            let hay = format!("{} {}", r.title.to_lowercase(), r.url.to_lowercase());
            words.iter().all(|w| hay.contains(w))
        })
        .collect();
    hits.sort_by(|a, b| b.last_visit.partial_cmp(&a.last_visit).unwrap_or(std::cmp::Ordering::Equal));
    hits.into_iter().take(q.max).map(|r| r.to_item()).collect()
}

fn url_arg(method: &str, args: &[Value]) -> ApiResult<String> {
    let sig = "object details, function callback";
    let o = object_arg(args, 0, method, sig, "details")?;
    let url = req_str(o, "url", method, sig, "details")?;
    if !valid_url(&url) {
        return Err(ApiError::new("Url is invalid."));
    }
    Ok(url)
}

pub fn parse_url_details(method: &str, args: &[Value]) -> ApiResult<String> {
    url_arg(method, args)
}

/// `history.getVisits`: the last visit of the URL (Signet keeps no visit list).
pub fn visits(all: &[HistoryRec], url: &str) -> Vec<Value> {
    all.iter()
        .find(|r| r.url == url)
        .map(|r| vec![json!({ "id": item_id(&r.url), "visitId": item_id(&format!("{}#{}", r.url, r.last_visit)), "visitTime": r.last_visit, "referringVisitId": "0", "transition": "link", "isLocal": true })])
        .unwrap_or_default()
}

/// `{ startTime, endTime }` of `deleteRange`, both required.
pub fn parse_range(args: &[Value]) -> ApiResult<(f64, f64)> {
    let m = "history.deleteRange";
    let sig = "object range, function callback";
    let o = object_arg(args, 0, m, sig, "range")?;
    let start = opt_f64(o, "startTime", m, sig, "range")?.ok_or_else(|| invocation_error(m, sig, "range", "Missing required property 'startTime'."))?;
    let end = opt_f64(o, "endTime", m, sig, "range")?.ok_or_else(|| invocation_error(m, sig, "range", "Missing required property 'endTime'."))?;
    if !start.is_finite() || !end.is_finite() {
        return Err(ApiError::new("Invalid time range."));
    }
    Ok((start, end))
}

/// URLs whose last visit falls in `[start, end]`.
pub fn urls_in_range(all: &[HistoryRec], start: f64, end: f64) -> Vec<String> {
    all.iter().filter(|r| r.last_visit >= start && r.last_visit <= end).map(|r| r.url.clone()).collect()
}

/// `history.onVisitRemoved` payload.
pub fn removed_payload(all_history: bool, urls: &[String]) -> Value {
    json!({ "allHistory": all_history, "urls": if all_history { vec![] } else { urls.to_vec() } })
}

/// Frecency like Chrome's most visited list: visits weighted by recency, typed visits count more.
fn score(r: &HistoryRec, now_ms: f64) -> f64 {
    let age_days = ((now_ms - r.last_visit) / DAY_MS).max(0.0);
    let decay = 1.0 / (1.0 + age_days / 14.0);
    (r.visits as f64 + 2.0 * r.typed as f64) * decay
}

/// `topSites.get()`: the most visited pages, one per host, web pages only.
pub fn top_sites(all: &[HistoryRec], now_ms: f64) -> Vec<Value> {
    let mut ranked: Vec<&HistoryRec> = all.iter().filter(|r| r.url.starts_with("http://") || r.url.starts_with("https://")).collect();
    ranked.sort_by(|a, b| score(b, now_ms).partial_cmp(&score(a, now_ms)).unwrap_or(std::cmp::Ordering::Equal));
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for r in ranked {
        let host = crate::datacommon::host_of(&r.url).unwrap_or_default();
        if seen.insert(host) {
            out.push(json!({ "url": r.url, "title": r.title }));
            if out.len() == TOP_SITES_MAX {
                break;
            }
        }
    }
    out
}

/// Optional `title` helper for `addUrl`-like inputs (unused fields are ignored).
pub fn opt_title(args: &[Value]) -> Option<String> {
    args.first().and_then(|a| a.as_object()).and_then(|o| opt_str(o, "title", "", "", "").ok().flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(url: &str, title: &str, visits: u32, last: f64) -> HistoryRec {
        HistoryRec { url: url.into(), title: title.into(), visits, typed: 0, last_visit: last }
    }

    #[test]
    fn search_defaults_to_the_last_day_and_sorts_newest_first() {
        let now = 10.0 * DAY_MS;
        let all = [r("https://a.com/", "Alpha", 1, now - 1000.0), r("https://b.com/", "Beta", 1, now - 500.0), r("https://old.com/", "Old", 1, now - 3.0 * DAY_MS)];
        let q = parse_search(&[json!({ "text": "" })], now).unwrap();
        let urls: Vec<_> = search(&all, &q).iter().map(|v| v["url"].as_str().unwrap_or("").to_string()).collect();
        assert_eq!(urls, vec!["https://b.com/", "https://a.com/"]);
        let q = parse_search(&[json!({ "text": "old", "startTime": 0 })], now).unwrap();
        assert_eq!(search(&all, &q).len(), 1);
        let q = parse_search(&[json!({ "text": "", "startTime": 0, "maxResults": 1 })], now).unwrap();
        assert_eq!(search(&all, &q).len(), 1);
    }

    #[test]
    fn search_requires_text() {
        assert!(parse_search(&[json!({})], 0.0).unwrap_err().0.contains("Missing required property 'text'"));
    }

    #[test]
    fn item_shape() {
        let v = r("https://a.com/", "A", 3, 5.0).to_item();
        assert_eq!(v["visitCount"], json!(3));
        assert_eq!(v["lastVisitTime"], json!(5.0));
        assert!(v["id"].is_string());
    }

    #[test]
    fn url_must_be_valid() {
        assert_eq!(parse_url_details("history.addUrl", &[json!({ "url": "nope" })]).unwrap_err().0, "Url is invalid.");
        assert!(parse_url_details("history.addUrl", &[json!({ "url": "https://a.com" })]).is_ok());
    }

    #[test]
    fn range_and_payload() {
        assert_eq!(parse_range(&[json!({ "startTime": 1, "endTime": 5 })]).unwrap(), (1.0, 5.0));
        assert!(parse_range(&[json!({ "startTime": 1 })]).is_err());
        let all = [r("a", "", 1, 2.0), r("b", "", 1, 9.0)];
        assert_eq!(urls_in_range(&all, 1.0, 5.0), vec!["a"]);
        assert_eq!(removed_payload(true, &["x".into()]), json!({ "allHistory": true, "urls": [] }));
    }

    #[test]
    fn visits_report_the_last_one() {
        let all = [r("https://a.com/", "A", 4, 77.0)];
        let v = visits(&all, "https://a.com/");
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["visitTime"], json!(77.0));
        assert!(visits(&all, "https://zz.com/").is_empty());
    }

    #[test]
    fn top_sites_one_per_host_and_web_only() {
        let now = DAY_MS * 5.0;
        let all = [r("https://a.com/x", "A1", 10, now), r("https://a.com/y", "A2", 2, now), r("https://b.com/", "B", 5, now), r("about:blank", "", 99, now)];
        let t = top_sites(&all, now);
        assert_eq!(t, vec![json!({ "url": "https://a.com/x", "title": "A1" }), json!({ "url": "https://b.com/", "title": "B" })]);
    }
}
