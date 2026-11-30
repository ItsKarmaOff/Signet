//! `chrome.readingList`. Signet has no reading list of its own: the entries live in `extension-reading-list.json` and are
//! shared by every extension that holds the permission, like Chrome's single list.

use crate::common::{ApiError, ApiResult, JsonStore};
use crate::datacommon::{invocation_error, object_arg, opt_bool, opt_str, req_str, valid_url};
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub url: String,
    pub title: String,
    pub has_been_read: bool,
    pub creation_time: f64,
    pub last_update_time: f64,
}

impl Entry {
    pub fn to_chrome(&self) -> Value {
        json!({ "url": self.url, "title": self.title, "hasBeenRead": self.has_been_read, "creationTime": self.creation_time, "lastUpdateTime": self.last_update_time })
    }
}

/// Answer and events of a call.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Reply {
    pub result: Value,
    pub events: Vec<(String, Vec<Value>)>,
}

pub struct ReadingList {
    entries: Vec<Entry>,
    store: JsonStore,
}

impl ReadingList {
    pub fn load(path: PathBuf) -> Self {
        let store = JsonStore::new(path);
        let entries = store
            .read()
            .and_then(|v| v.as_array().cloned())
            .map(|a| {
                a.iter()
                    .filter_map(|e| {
                        Some(Entry {
                            url: e.get("url")?.as_str()?.to_string(),
                            title: e.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string(),
                            has_been_read: e.get("hasBeenRead").and_then(|t| t.as_bool()).unwrap_or(false),
                            creation_time: e.get("creationTime").and_then(|t| t.as_f64()).unwrap_or(0.0),
                            last_update_time: e.get("lastUpdateTime").and_then(|t| t.as_f64()).unwrap_or(0.0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        ReadingList { entries, store }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn flush(&mut self) {
        let v = Value::Array(self.entries.iter().map(|e| e.to_chrome()).collect());
        self.store.flush(&v);
    }

    pub fn call(&mut self, method: &str, args: &[Value], now_ms: f64) -> ApiResult<Reply> {
        let name = method.strip_prefix("readingList.").unwrap_or(method);
        match name {
            "addEntry" => {
                let sig = "object entry, function callback";
                let o = object_arg(args, 0, method, sig, "entry")?;
                let url = req_str(o, "url", method, sig, "entry")?;
                let title = req_str(o, "title", method, sig, "entry")?;
                let read = opt_bool(o, "hasBeenRead", method, sig, "entry")?.ok_or_else(|| invocation_error(method, sig, "entry", "Missing required property 'hasBeenRead'."))?;
                if !valid_url(&url) || !url.starts_with("http") {
                    return Err(ApiError::new("Invalid URL."));
                }
                if self.entries.iter().any(|e| e.url == url) {
                    return Err(ApiError::new("Duplicate URL."));
                }
                let e = Entry { url, title, has_been_read: read, creation_time: now_ms, last_update_time: now_ms };
                let v = e.to_chrome();
                self.entries.push(e);
                self.store.request();
                Ok(Reply { result: Value::Null, events: vec![("readingList.onEntryAdded".into(), vec![v])] })
            }
            "query" => {
                let sig = "object info, function callback";
                let o = object_arg(args, 0, method, sig, "info")?;
                let url = opt_str(o, "url", method, sig, "info")?;
                let title = opt_str(o, "title", method, sig, "info")?;
                let read = opt_bool(o, "hasBeenRead", method, sig, "info")?;
                let hits = self.entries.iter().filter(|e| url.as_ref().is_none_or(|u| *u == e.url) && title.as_ref().is_none_or(|t| *t == e.title) && read.is_none_or(|r| r == e.has_been_read));
                Ok(Reply { result: Value::Array(hits.map(|e| e.to_chrome()).collect()), events: vec![] })
            }
            "removeEntry" => {
                let sig = "object info, function callback";
                let o = object_arg(args, 0, method, sig, "info")?;
                let url = req_str(o, "url", method, sig, "info")?;
                let i = self.entries.iter().position(|e| e.url == url).ok_or_else(|| ApiError::new("Entry not found."))?;
                let e = self.entries.remove(i);
                self.store.request();
                Ok(Reply { result: Value::Null, events: vec![("readingList.onEntryRemoved".into(), vec![e.to_chrome()])] })
            }
            "updateEntry" => {
                let sig = "object info, function callback";
                let o = object_arg(args, 0, method, sig, "info")?;
                let url = req_str(o, "url", method, sig, "info")?;
                let title = opt_str(o, "title", method, sig, "info")?;
                let read = opt_bool(o, "hasBeenRead", method, sig, "info")?;
                let e = self.entries.iter_mut().find(|e| e.url == url).ok_or_else(|| ApiError::new("Entry not found."))?;
                if let Some(t) = title {
                    e.title = t;
                }
                if let Some(r) = read {
                    e.has_been_read = r;
                }
                e.last_update_time = now_ms;
                let v = e.to_chrome();
                self.store.request();
                Ok(Reply { result: Value::Null, events: vec![("readingList.onEntryUpdated".into(), vec![v])] })
            }
            _ => Err(ApiError::new(format!("Unknown Extension API - {method}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> (ReadingList, tempfile::TempDir) {
        let d = tempfile::tempdir().expect("tempdir");
        (ReadingList::load(d.path().join("rl.json")), d)
    }

    fn run(l: &mut ReadingList, m: &str, a: Value) -> ApiResult<Reply> {
        l.call(m, a.as_array().map(|v| v.as_slice()).unwrap_or(&[]), 1000.0)
    }

    #[test]
    fn add_query_update_remove() {
        let (mut l, _d) = list();
        let r = run(&mut l, "readingList.addEntry", json!([{ "url": "https://a.com/", "title": "A", "hasBeenRead": false }])).unwrap();
        assert_eq!(r.events[0].0, "readingList.onEntryAdded");
        assert_eq!(run(&mut l, "readingList.addEntry", json!([{ "url": "https://a.com/", "title": "A", "hasBeenRead": false }])).unwrap_err().0, "Duplicate URL.");
        assert_eq!(run(&mut l, "readingList.query", json!([{ "hasBeenRead": false }])).unwrap().result.as_array().map(|a| a.len()), Some(1));
        assert_eq!(run(&mut l, "readingList.query", json!([{ "hasBeenRead": true }])).unwrap().result, json!([]));
        let r = run(&mut l, "readingList.updateEntry", json!([{ "url": "https://a.com/", "hasBeenRead": true }])).unwrap();
        assert_eq!(r.events[0].1[0]["hasBeenRead"], json!(true));
        assert!(run(&mut l, "readingList.removeEntry", json!([{ "url": "https://zz.com/" }])).is_err());
        let r = run(&mut l, "readingList.removeEntry", json!([{ "url": "https://a.com/" }])).unwrap();
        assert_eq!(r.events[0].0, "readingList.onEntryRemoved");
        assert!(l.is_empty());
    }

    #[test]
    fn add_validates_and_persists() {
        let (mut l, d) = list();
        assert!(run(&mut l, "readingList.addEntry", json!([{ "url": "nope", "title": "A", "hasBeenRead": false }])).is_err());
        assert!(run(&mut l, "readingList.addEntry", json!([{ "url": "https://a.com/", "title": "A" }])).is_err());
        run(&mut l, "readingList.addEntry", json!([{ "url": "https://a.com/", "title": "A", "hasBeenRead": true }])).unwrap();
        l.flush();
        let again = ReadingList::load(d.path().join("rl.json"));
        assert_eq!(again.len(), 1);
    }
}
