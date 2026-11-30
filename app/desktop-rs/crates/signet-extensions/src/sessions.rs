//! `chrome.sessions` and `chrome.search`.
//!
//! Sessions: Signet keeps a stack of closed tabs (newest first, in memory, no close time, no closed windows, no synced
//! devices). `getRecentlyClosed` lists them as `Session` objects with a tab, `restore` reopens the newest one, `getDevices`
//! is always empty. Session ids are `closed-<position>` (0 = newest).
//!
//! Search: `search.query` validation; the app builds the URL from the default search engine and opens it.

use crate::common::{ApiError, ApiResult};
use crate::datacommon::{invocation_error, object_arg, opt_f64, opt_str};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MAX_SESSION_RESULTS: usize = 25;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ClosedRec {
    pub url: String,
    pub title: String,
    pub favicon: Option<String>,
    pub pinned: bool,
}

pub fn session_id(position: usize) -> String {
    format!("closed-{position}")
}

fn position_of(id: &str) -> Option<usize> {
    id.strip_prefix("closed-")?.parse().ok()
}

/// `sessions.Session` for the closed tab at `position`.
pub fn to_session(r: &ClosedRec, position: usize, now_secs: i64) -> Value {
    let mut tab = json!({
        "id": -1, "index": 0, "windowId": -1, "groupId": -1, "highlighted": false, "active": false, "pinned": r.pinned,
        "incognito": false, "selected": false, "discarded": false, "autoDiscardable": true, "audible": false,
        "mutedInfo": { "muted": false }, "url": r.url, "title": r.title, "sessionId": session_id(position), "status": "complete",
        "width": 0, "height": 0,
    });
    if let Some(f) = &r.favicon {
        tab["favIconUrl"] = json!(f);
    }
    tab.as_object_mut().map(|m| m.remove("id"));
    json!({ "lastModified": now_secs, "tab": tab })
}

/// `getRecentlyClosed([filter])`: the number of results wanted.
pub fn parse_recent(args: &[Value]) -> ApiResult<usize> {
    let m = "sessions.getRecentlyClosed";
    let sig = "optional object filter, function callback";
    match args.first() {
        None | Some(Value::Null) => Ok(MAX_SESSION_RESULTS),
        _ => {
            let o = object_arg(args, 0, m, sig, "filter")?;
            match opt_f64(o, "maxResults", m, sig, "filter")? {
                None => Ok(MAX_SESSION_RESULTS),
                Some(n) if n < 0.0 => Err(invocation_error(m, sig, "filter", "Property 'maxResults': Value must be at least 0.")),
                Some(n) if n as usize > MAX_SESSION_RESULTS => Err(ApiError::new(format!("The maxResults parameter must be at most {MAX_SESSION_RESULTS}."))),
                Some(n) => Ok(n as usize),
            }
        }
    }
}

pub fn recent(list: &[ClosedRec], max: usize, now_secs: i64) -> Value {
    Value::Array(list.iter().take(max).enumerate().map(|(i, r)| to_session(r, i, now_secs)).collect())
}

/// `restore([sessionId])`: the position to reopen (the newest when no id is given).
pub fn parse_restore(args: &[Value], available: usize) -> ApiResult<usize> {
    let id = match args.first() {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    if available == 0 {
        return Err(ApiError::new(match id {
            Some(i) => format!("Invalid session id: \"{i}\"."),
            None => "There are no recently closed sessions.".into(),
        }));
    }
    match id {
        None => Ok(0),
        Some(i) => match position_of(&i) {
            Some(p) if p < available => Ok(p),
            _ => Err(ApiError::new(format!("Invalid session id: \"{i}\"."))),
        },
    }
}

/// What `search.query` asks for.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchPlan {
    pub text: String,
    /// `CURRENT_TAB`, `NEW_TAB` or `NEW_WINDOW`.
    pub disposition: String,
    pub tab_id: Option<i64>,
}

pub fn parse_query(args: &[Value]) -> ApiResult<SearchPlan> {
    let m = "search.query";
    let sig = "object queryInfo, function callback";
    let o = object_arg(args, 0, m, sig, "queryInfo")?;
    let text = opt_str(o, "text", m, sig, "queryInfo")?.ok_or_else(|| invocation_error(m, sig, "queryInfo", "Missing required property 'text'."))?;
    let disposition = opt_str(o, "disposition", m, sig, "queryInfo")?;
    if let Some(d) = &disposition {
        if !["CURRENT_TAB", "NEW_TAB", "NEW_WINDOW"].contains(&d.as_str()) {
            return Err(invocation_error(m, sig, "queryInfo", "Property 'disposition': Value must be one of CURRENT_TAB, NEW_TAB, NEW_WINDOW."));
        }
    }
    let tab_id = opt_f64(o, "tabId", m, sig, "queryInfo")?.map(|n| n as i64);
    if disposition.is_some() && tab_id.is_some() {
        return Err(ApiError::new("Cannot set both |disposition| and |tabId|."));
    }
    if text.trim().is_empty() {
        return Err(ApiError::new("Empty text parameter."));
    }
    Ok(SearchPlan { text, disposition: disposition.unwrap_or_else(|| "CURRENT_TAB".into()), tab_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(url: &str) -> ClosedRec {
        ClosedRec { url: url.into(), title: "T".into(), ..Default::default() }
    }

    #[test]
    fn recent_lists_sessions_with_ids() {
        let list = [rec("https://a.com/"), rec("https://b.com/")];
        let v = recent(&list, 1, 100);
        assert_eq!(v.as_array().map(|a| a.len()), Some(1));
        assert_eq!(v[0]["lastModified"], json!(100));
        assert_eq!(v[0]["tab"]["sessionId"], json!("closed-0"));
        assert_eq!(v[0]["tab"]["url"], json!("https://a.com/"));
    }

    #[test]
    fn max_results_is_limited() {
        assert_eq!(parse_recent(&[]).unwrap(), 25);
        assert_eq!(parse_recent(&[json!({ "maxResults": 3 })]).unwrap(), 3);
        assert!(parse_recent(&[json!({ "maxResults": 26 })]).is_err());
    }

    #[test]
    fn restore_ids() {
        assert_eq!(parse_restore(&[], 2).unwrap(), 0);
        assert_eq!(parse_restore(&[json!("closed-1")], 2).unwrap(), 1);
        assert_eq!(parse_restore(&[json!("closed-5")], 2).unwrap_err().0, "Invalid session id: \"closed-5\".");
        assert_eq!(parse_restore(&[], 0).unwrap_err().0, "There are no recently closed sessions.");
    }

    #[test]
    fn search_query_rules() {
        let p = parse_query(&[json!({ "text": "rust" })]).unwrap();
        assert_eq!((p.disposition.as_str(), p.tab_id), ("CURRENT_TAB", None));
        assert_eq!(parse_query(&[json!({ "text": "x", "disposition": "NEW_TAB", "tabId": 3 })]).unwrap_err().0, "Cannot set both |disposition| and |tabId|.");
        assert_eq!(parse_query(&[json!({ "text": " " })]).unwrap_err().0, "Empty text parameter.");
        assert!(parse_query(&[json!({ "text": "x", "disposition": "SIDE" })]).is_err());
        assert_eq!(parse_query(&[json!({ "text": "x", "tabId": 4 })]).unwrap().tab_id, Some(4));
    }
}
