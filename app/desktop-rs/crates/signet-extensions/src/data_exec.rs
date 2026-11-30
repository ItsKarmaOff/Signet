//! Runs the data calls that need the browser's own data: history, top sites, bookmarks, sessions and search.
//!
//! The host turns such a call into `Effect::TabAction`; the app answers it with [`exec`], giving access to its data through
//! [`AppData`] (a thin adapter over its history, bookmark lists, closed tab stack and tab opening). All the Chrome rules
//! live here, so they are tested against a memory implementation. Cookies and browsing data are asynchronous in CEF and
//! are driven by the app with the helpers of `cookies` and `browsing_data`.

use crate::bookmarks::Tree;
use crate::history::{self, HistoryRec};
use crate::sessions::{self, ClosedRec, SearchPlan};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};

/// Events to raise after a call: `(name, args)`.
pub type Events = Vec<(String, Vec<Value>)>;

/// The browser's data, as the extension APIs need it. Called on the app's main thread.
pub trait AppData {
    fn history(&mut self) -> Vec<HistoryRec>;
    /// Records a visit now (`history.addUrl`).
    fn history_add(&mut self, url: &str, title: &str);
    fn history_remove(&mut self, urls: &[String]);
    fn history_clear(&mut self);
    /// Bookmarks of the active space in Signet's JSON shape.
    fn bookmarks(&mut self) -> Value;
    fn set_bookmarks(&mut self, list: Value);
    /// Closed tabs, newest first.
    fn closed_tabs(&mut self) -> Vec<ClosedRec>;
    /// Reopens the closed tab at `position` (0 = newest).
    fn restore_closed(&mut self, position: usize) -> Result<(), String>;
    /// Searches with the default engine as the plan says.
    fn search(&mut self, plan: &SearchPlan) -> Result<(), String>;
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn new_bookmark_id(now_ms: f64) -> String {
    format!("ext-{:x}-{:x}", now_ms as u64, NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

/// Namespaces [`exec`] serves.
pub fn is_app_data_method(method: &str) -> bool {
    let ns = method.split('.').next().unwrap_or("");
    matches!(ns, "history" | "bookmarks" | "topSites" | "search") || (ns == "sessions" && method != "sessions.getDevices")
}

pub fn exec(method: &str, args: &[Value], app: &mut dyn AppData, now_ms: f64) -> Result<(Value, Events), String> {
    let ns = method.split('.').next().unwrap_or("");
    match ns {
        "history" => exec_history(method, args, app, now_ms),
        "topSites" => Ok((Value::Array(history::top_sites(&app.history(), now_ms)), vec![])),
        "bookmarks" => {
            let mut tree = Tree::from_signet(&app.bookmarks());
            let out = tree.call(method, args, &mut || new_bookmark_id(now_ms)).map_err(|e| e.0)?;
            if out.changed {
                app.set_bookmarks(tree.to_signet());
            }
            Ok((out.result, out.events))
        }
        "sessions" => exec_sessions(method, args, app, now_ms),
        "search" => {
            let plan = sessions::parse_query(args).map_err(|e| e.0)?;
            app.search(&plan)?;
            Ok((Value::Null, vec![]))
        }
        _ => Err(format!("Unknown Extension API - {method}")),
    }
}

fn exec_history(method: &str, args: &[Value], app: &mut dyn AppData, now_ms: f64) -> Result<(Value, Events), String> {
    let all = app.history();
    match method {
        "history.search" => {
            let q = history::parse_search(args, now_ms).map_err(|e| e.0)?;
            Ok((Value::Array(history::search(&all, &q)), vec![]))
        }
        "history.getVisits" => {
            let url = history::parse_url_details(method, args).map_err(|e| e.0)?;
            Ok((Value::Array(history::visits(&all, &url)), vec![]))
        }
        "history.addUrl" => {
            let url = history::parse_url_details(method, args).map_err(|e| e.0)?;
            let title = history::opt_title(args).unwrap_or_default();
            app.history_add(&url, &title);
            let item = app.history().into_iter().find(|r| r.url == url).map(|r| r.to_item());
            Ok((Value::Null, item.map(|i| vec![("history.onVisited".to_string(), vec![i])]).unwrap_or_default()))
        }
        "history.deleteUrl" => {
            let url = history::parse_url_details(method, args).map_err(|e| e.0)?;
            let existed = all.iter().any(|r| r.url == url);
            app.history_remove(std::slice::from_ref(&url));
            let ev = if existed { vec![("history.onVisitRemoved".to_string(), vec![history::removed_payload(false, &[url])])] } else { vec![] };
            Ok((Value::Null, ev))
        }
        "history.deleteRange" => {
            let (start, end) = history::parse_range(args).map_err(|e| e.0)?;
            let urls = history::urls_in_range(&all, start, end);
            app.history_remove(&urls);
            let ev = if urls.is_empty() { vec![] } else { vec![("history.onVisitRemoved".to_string(), vec![history::removed_payload(false, &urls)])] };
            Ok((Value::Null, ev))
        }
        "history.deleteAll" => {
            app.history_clear();
            Ok((Value::Null, vec![("history.onVisitRemoved".to_string(), vec![history::removed_payload(true, &[])])]))
        }
        _ => Err(format!("Unknown Extension API - {method}")),
    }
}

fn exec_sessions(method: &str, args: &[Value], app: &mut dyn AppData, now_ms: f64) -> Result<(Value, Events), String> {
    let now = (now_ms / 1000.0) as i64;
    let closed = app.closed_tabs();
    match method {
        "sessions.getRecentlyClosed" => {
            let max = sessions::parse_recent(args).map_err(|e| e.0)?;
            Ok((sessions::recent(&closed, max, now), vec![]))
        }
        "sessions.restore" => {
            let pos = sessions::parse_restore(args, closed.len()).map_err(|e| e.0)?;
            if pos != 0 {
                return Err("Signet can only restore the most recently closed tab.".into());
            }
            let session = sessions::to_session(&closed[pos], pos, now);
            app.restore_closed(pos)?;
            Ok((session, vec![("sessions.onChanged".to_string(), vec![])]))
        }
        _ => Err(format!("Unknown Extension API - {method}")),
    }
}

/// Events for the changes between two states of the history (visits made while browsing): `onVisited` for a new or
/// revisited page, `onVisitRemoved` for pages gone (all of them when the list was emptied).
pub fn diff_history(old: &[HistoryRec], new: &[HistoryRec]) -> Events {
    let mut ev = Events::new();
    for n in new {
        if !old.iter().any(|o| o.url == n.url && o.last_visit == n.last_visit && o.visits == n.visits) {
            ev.push(("history.onVisited".to_string(), vec![n.to_item()]));
        }
    }
    let gone: Vec<String> = old.iter().filter(|o| !new.iter().any(|n| n.url == o.url)).map(|o| o.url.clone()).collect();
    if !gone.is_empty() {
        let all = new.is_empty();
        ev.push(("history.onVisitRemoved".to_string(), vec![history::removed_payload(all, &gone)]));
    }
    ev
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct Mem {
        hist: Vec<HistoryRec>,
        bm: Value,
        closed: Vec<ClosedRec>,
        restored: Vec<usize>,
        searched: Vec<SearchPlan>,
    }

    impl AppData for Mem {
        fn history(&mut self) -> Vec<HistoryRec> {
            self.hist.clone()
        }
        fn history_add(&mut self, url: &str, title: &str) {
            self.hist.retain(|r| r.url != url);
            self.hist.push(HistoryRec { url: url.into(), title: title.into(), visits: 1, typed: 0, last_visit: 5000.0 });
        }
        fn history_remove(&mut self, urls: &[String]) {
            self.hist.retain(|r| !urls.contains(&r.url));
        }
        fn history_clear(&mut self) {
            self.hist.clear();
        }
        fn bookmarks(&mut self) -> Value {
            if self.bm.is_null() { json!([]) } else { self.bm.clone() }
        }
        fn set_bookmarks(&mut self, list: Value) {
            self.bm = list;
        }
        fn closed_tabs(&mut self) -> Vec<ClosedRec> {
            self.closed.clone()
        }
        fn restore_closed(&mut self, position: usize) -> Result<(), String> {
            self.restored.push(position);
            Ok(())
        }
        fn search(&mut self, plan: &SearchPlan) -> Result<(), String> {
            self.searched.push(plan.clone());
            Ok(())
        }
    }

    #[test]
    fn history_add_delete_and_events() {
        let mut m = Mem::default();
        let (_, ev) = exec("history.addUrl", &[json!({ "url": "https://a.com/" })], &mut m, 9000.0).unwrap();
        assert_eq!(ev[0].0, "history.onVisited");
        assert_eq!(ev[0].1[0]["url"], json!("https://a.com/"));
        let (r, _) = exec("history.search", &[json!({ "text": "a.com", "startTime": 0 })], &mut m, 9000.0).unwrap();
        assert_eq!(r.as_array().map(|a| a.len()), Some(1));
        let (_, ev) = exec("history.deleteUrl", &[json!({ "url": "https://a.com/" })], &mut m, 0.0).unwrap();
        assert_eq!(ev[0].1[0], json!({ "allHistory": false, "urls": ["https://a.com/"] }));
        assert!(m.hist.is_empty());
        let (_, ev) = exec("history.deleteUrl", &[json!({ "url": "https://a.com/" })], &mut m, 0.0).unwrap();
        assert!(ev.is_empty());
        let (_, ev) = exec("history.deleteAll", &[], &mut m, 0.0).unwrap();
        assert_eq!(ev[0].1[0]["allHistory"], json!(true));
    }

    #[test]
    fn history_delete_range() {
        let mut m = Mem::default();
        m.hist = vec![HistoryRec { url: "a".into(), last_visit: 10.0, ..Default::default() }, HistoryRec { url: "b".into(), last_visit: 99.0, ..Default::default() }];
        let (_, ev) = exec("history.deleteRange", &[json!({ "startTime": 0, "endTime": 50 })], &mut m, 0.0).unwrap();
        assert_eq!(ev[0].1[0]["urls"], json!(["a"]));
        assert_eq!(m.hist.len(), 1);
    }

    #[test]
    fn bookmarks_persist_through_the_adapter() {
        let mut m = Mem::default();
        let (node, ev) = exec("bookmarks.create", &[json!({ "title": "T", "url": "https://t.com" })], &mut m, 1.0).unwrap();
        assert_eq!(ev[0].0, "bookmarks.onCreated");
        assert_eq!(m.bm[0]["url"], json!("https://t.com/"));
        let id = node["id"].as_str().unwrap_or("").to_string();
        exec("bookmarks.update", &[json!(id), json!({ "title": "Renamed" })], &mut m, 1.0).unwrap();
        assert_eq!(m.bm[0]["title"], json!("Renamed"));
        let (_, _) = exec("bookmarks.getTree", &[], &mut m, 1.0).unwrap();
        assert_eq!(exec("bookmarks.get", &[json!("nope")], &mut m, 1.0).unwrap_err(), "Can't find bookmark for id.");
    }

    #[test]
    fn sessions_restore_the_newest_only() {
        let mut m = Mem::default();
        m.closed = vec![ClosedRec { url: "https://a.com/".into(), ..Default::default() }, ClosedRec { url: "https://b.com/".into(), ..Default::default() }];
        let (r, ev) = exec("sessions.restore", &[], &mut m, 7000.0).unwrap();
        assert_eq!(r["tab"]["url"], json!("https://a.com/"));
        assert_eq!(r["lastModified"], json!(7));
        assert_eq!(ev[0].0, "sessions.onChanged");
        assert_eq!(m.restored, vec![0]);
        assert!(exec("sessions.restore", &[json!("closed-1")], &mut m, 0.0).is_err());
        let (r, _) = exec("sessions.getRecentlyClosed", &[json!({ "maxResults": 1 })], &mut m, 0.0).unwrap();
        assert_eq!(r.as_array().map(|a| a.len()), Some(1));
    }

    #[test]
    fn history_diff() {
        let rec = |u: &str, v: u32, t: f64| HistoryRec { url: u.into(), visits: v, last_visit: t, ..Default::default() };
        let ev = diff_history(&[rec("a", 1, 1.0), rec("b", 1, 1.0)], &[rec("a", 2, 5.0), rec("c", 1, 6.0)]);
        assert_eq!(ev[0].0, "history.onVisited");
        assert_eq!(ev[1].0, "history.onVisited");
        assert_eq!(ev[2].0, "history.onVisitRemoved");
        assert_eq!(ev[2].1[0]["urls"], json!(["b"]));
        assert!(diff_history(&[rec("a", 1, 1.0)], &[rec("a", 1, 1.0)]).is_empty());
        assert_eq!(diff_history(&[rec("a", 1, 1.0)], &[])[0].1[0]["allHistory"], json!(true));
    }

    #[test]
    fn search_and_top_sites_and_routing() {
        let mut m = Mem::default();
        exec("search.query", &[json!({ "text": "rust", "disposition": "NEW_TAB" })], &mut m, 0.0).unwrap();
        assert_eq!(m.searched[0].disposition, "NEW_TAB");
        assert!(exec("search.query", &[json!({ "text": "" })], &mut m, 0.0).is_err());
        m.hist = vec![HistoryRec { url: "https://a.com/".into(), title: "A".into(), visits: 3, last_visit: 1.0, ..Default::default() }];
        assert_eq!(exec("topSites.get", &[], &mut m, 1.0).unwrap().0, json!([{ "url": "https://a.com/", "title": "A" }]));
        assert!(is_app_data_method("history.search") && is_app_data_method("sessions.restore") && !is_app_data_method("sessions.getDevices") && !is_app_data_method("cookies.get"));
    }
}
