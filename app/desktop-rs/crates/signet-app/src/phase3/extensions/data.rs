//! Data APIs of the extension host in the app: cookies, browsing data, history, bookmarks, top sites, sessions, search.
//!
//! The Chrome rules live in `signet-extensions` (`data_exec`, `cookies`, `browsing_data`). This file adapts Signet's data
//! to them: `CoreData` (history, bookmarks of the active space, closed tabs, search) for the synchronous calls, CEF cookie
//! managers for the asynchronous ones, plus a light poll (about every 2 s, only while an extension holds the permission)
//! that raises `cookies.onChanged`, `history.onVisited/onVisitRemoved`, `bookmarks.*` and `sessions.onChanged` for changes
//! the user makes while browsing.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};
use signet_core::ids::now_ms;
use signet_core::model::OpenOptions;
use signet_extensions::bookmarks::Tree;
use signet_extensions::browsing_data::Plan;
use signet_extensions::cookies::{self, CookieRec};
use signet_extensions::data_exec::{self, AppData, Events};
use signet_extensions::history::HistoryRec;
use signet_extensions::host::Effect;
use signet_extensions::sessions::{ClosedRec, SearchPlan};
use signet_web::{ProfileKind, RawCookie, WebView};

use super::bridge::tab_number;
use super::shared::{Inbox, Shared};
use crate::browser::Core;

const POLL_MS: i64 = 2000;

/// Methods the app answers through this module.
pub(super) fn handles(method: &str) -> bool {
    method.starts_with("cookies.") || method.starts_with("browsingData.") || data_exec::is_app_data_method(method)
}

#[derive(Default)]
struct Snapshots {
    cookies: HashMap<String, Vec<CookieRec>>,
    history: Option<Vec<HistoryRec>>,
    bookmarks: Option<Tree>,
    closed: Option<usize>,
    last_poll: i64,
}

thread_local! {
    static SNAP: RefCell<Snapshots> = RefCell::new(Snapshots::default());
}

fn secs() -> f64 {
    now_ms() as f64 / 1000.0
}

/// Adapter over the core for `data_exec`.
struct CoreData<'a>(&'a mut Core);

impl AppData for CoreData<'_> {
    fn history(&mut self) -> Vec<HistoryRec> {
        history_records(self.0)
    }

    fn history_add(&mut self, url: &str, title: &str) {
        self.0.history.record(url, title, None, false);
    }

    fn history_remove(&mut self, urls: &[String]) {
        for u in urls {
            self.0.history.remove(u);
        }
    }

    fn history_clear(&mut self) {
        self.0.history.clear();
    }

    fn bookmarks(&mut self) -> Value {
        bookmarks_json(self.0)
    }

    fn set_bookmarks(&mut self, list: Value) {
        let Ok(items) = serde_json::from_value::<Vec<signet_core::types::Bookmark>>(list) else { return };
        let idx = signet_core::model::active_space_idx(self.0.state());
        self.0.store.data.state.spaces[idx].bookmarks = if items.is_empty() { None } else { Some(items) };
        self.0.store.schedule_bookmarks();
        self.0.changed();
    }

    fn closed_tabs(&mut self) -> Vec<ClosedRec> {
        closed_records(self.0)
    }

    fn restore_closed(&mut self, _position: usize) -> Result<(), String> {
        self.0.reopen_closed();
        Ok(())
    }

    fn search(&mut self, plan: &SearchPlan) -> Result<(), String> {
        let url = self.0.search.engine_search_url(&plan.text);
        let opts = OpenOptions { activate: true, after_tab_id: None, opener_id: None };
        match (plan.tab_id, plan.disposition.as_str()) {
            (Some(n), _) => {
                let id = signet_core::model::tab_ids_in_order(self.0.state()).into_iter().find(|t| tab_number(t) == n).ok_or_else(|| format!("No tab with id: {n}."))?;
                self.0.load_url(&id, &url, false);
            }
            (None, "CURRENT_TAB") => match self.0.active_tab_id() {
                Some(id) => self.0.load_url(&id, &url, false),
                None => {
                    self.0.open_tab(&url, opts);
                }
            },
            _ => {
                self.0.open_tab(&url, opts);
            }
        }
        Ok(())
    }
}

fn history_records(core: &mut Core) -> Vec<HistoryRec> {
    core.history.list("", 0, usize::MAX).into_iter().map(|e| HistoryRec { url: e.url, title: e.title, visits: e.visits, typed: e.typed.unwrap_or(0), last_visit: e.last_visit as f64 }).collect()
}

fn bookmarks_json(core: &Core) -> Value {
    let idx = signet_core::model::active_space_idx(core.state());
    serde_json::to_value(core.state().spaces[idx].bookmarks.clone().unwrap_or_default()).unwrap_or_else(|_| json!([]))
}

fn closed_records(core: &Core) -> Vec<ClosedRec> {
    core.store.data.closed.iter().map(|c| ClosedRec { url: c.url.clone(), title: c.custom_title.clone().unwrap_or_else(|| c.title.clone()), favicon: c.favicon.clone(), pinned: c.pinned_url.is_some() }).collect()
}

/// Cookie stores: the default profile, each isolated space and each private window.
fn stores(core: &Core) -> Vec<(String, ProfileKind)> {
    let mut v = vec![("0".to_string(), ProfileKind::persistent("default"))];
    v.extend(core.state().spaces.iter().filter(|s| s.is_isolated()).map(|s| (format!("space-{}", s.id), ProfileKind::persistent(format!("space-{}", s.id)))));
    v.extend(core.private_sessions().into_iter().map(|(s, _)| (format!("private-{s}"), ProfileKind::private(s))));
    v
}

fn to_rec(c: &RawCookie, store: &str) -> CookieRec {
    CookieRec {
        name: c.name.clone(),
        value: c.value.clone(),
        domain: c.domain.clone(),
        path: c.path.clone(),
        secure: c.secure,
        http_only: c.http_only,
        same_site: ["unspecified", "no_restriction", "lax", "strict"][c.same_site.min(3) as usize].to_string(),
        expiration_date: c.expires,
        creation: c.creation,
        store_id: store.to_string(),
    }
}

fn to_raw(c: &CookieRec) -> RawCookie {
    RawCookie {
        name: c.name.clone(),
        value: c.value.clone(),
        domain: c.domain.clone(),
        path: c.path.clone(),
        secure: c.secure,
        http_only: c.http_only,
        same_site: ["unspecified", "no_restriction", "lax", "strict"].iter().position(|s| *s == c.same_site).unwrap_or(0) as u8,
        creation: c.creation,
        expires: c.expiration_date,
    }
}

fn access_of(ctx: &Value) -> signet_extensions::urlmatch::Access {
    let list = |k: &str| ctx.get("access").and_then(|a| a.get(k)).and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default();
    signet_extensions::urlmatch::Access { permissions: list("permissions"), origins: list("origins") }
}

fn change_events(changes: Vec<cookies::Change>) -> Events {
    changes.into_iter().map(|c| ("cookies.onChanged".to_string(), vec![c.to_chrome()])).collect()
}

impl Core {
    /// Runs a data call for the host. Synchronous ones answer at once; cookies and browsing data answer later through the
    /// inbox (`Inbox::Data`).
    pub(super) fn ext_data_action(&mut self, shared: &Arc<Shared>, call_id: u64, method: &str, args: Vec<Value>) -> Vec<Effect> {
        if data_exec::is_app_data_method(method) {
            let r = data_exec::exec(method, &args, &mut CoreData(self), now_ms() as f64);
            self.data_snapshots_refresh();
            let mut host = shared.host();
            return match r {
                Ok((v, ev)) => {
                    let mut fx = host.data_events(ev);
                    fx.extend(host.tab_action_done(call_id, Ok(v)));
                    fx
                }
                Err(e) => host.tab_action_done(call_id, Err(e)),
            };
        }
        if method.starts_with("cookies.") {
            self.ext_cookies(shared, call_id, method, &args);
        } else {
            self.ext_browsing_data(shared, call_id, &args);
        }
        vec![]
    }

    // ------------------------------------------------------------------ cookies

    fn ext_cookies(&mut self, shared: &Arc<Shared>, call_id: u64, method: &str, args: &[Value]) {
        let done = {
            let shared = shared.clone();
            move |r: Result<Value, String>, ev: Events| shared.push(Inbox::Data { call: Some((call_id, r)), events: ev })
        };
        let all = stores(self);
        if method == "cookies.getAllCookieStores" {
            let snap = super::tabhost::snapshot(self, HashMap::new());
            let default_tabs: Vec<i64> = snap.tabs.iter().filter(|t| !t.incognito).map(|t| t.id).collect();
            let private = self.private_sessions();
            let out: Vec<Value> = all
                .iter()
                .map(|(id, p)| match p {
                    ProfileKind::Private(s) => json!({ "id": id, "tabIds": private.iter().find(|(x, _)| x == s).map(|(_, t)| t.iter().map(|t| tab_number(t)).collect::<Vec<_>>()).unwrap_or_default() }),
                    _ if id == "0" => json!({ "id": id, "tabIds": default_tabs }),
                    _ => json!({ "id": id, "tabIds": [] }),
                })
                .collect();
            return done(Ok(Value::Array(out)), vec![]);
        }
        let first = args.first().cloned().unwrap_or(Value::Null);
        let ctx = args.get(1).cloned().unwrap_or(Value::Null);
        let access = access_of(&ctx);
        let ext = ctx.get("ext").and_then(|e| e.as_str()).unwrap_or("").to_string();
        let now = ctx.get("now").and_then(|n| n.as_f64()).unwrap_or(0.0) / 1000.0;
        let requested = first.get("storeId").and_then(|s| s.as_str()).map(String::from);
        let store_id = requested.clone().unwrap_or_else(|| "0".into());
        let Some(profile) = all.iter().find(|(id, _)| *id == store_id).map(|(_, p)| p.clone()) else {
            return done(Err(format!("Invalid cookie store id: \"{store_id}\".")), vec![]);
        };
        let method = method.to_string();
        let args = [first];
        match method.as_str() {
            "cookies.get" | "cookies.getAll" => {
                let parsed: Result<_, _> = if method == "cookies.get" { cookies::parse_key_details(&method, &args, &access, &ext).map(|d| (Some(d), None)) } else { cookies::parse_filter(&args, &access, &ext).map(|f| (None, Some(f))) };
                let (key, filter) = match parsed {
                    Ok(p) => p,
                    Err(e) => return done(Err(e.0), vec![]),
                };
                signet_web::list_cookies(&profile, move |r| match r {
                    Ok(raw) => {
                        let jar: Vec<CookieRec> = raw.iter().map(|c| to_rec(c, &store_id)).collect();
                        let v = match (key, filter) {
                            (Some(k), _) => cookies::pick(&jar, &k).map(|c| c.to_chrome()).unwrap_or(Value::Null),
                            (_, Some(f)) => Value::Array(cookies::select(&jar, &f, &access, &ext).iter().map(|c| c.to_chrome()).collect()),
                            _ => Value::Null,
                        };
                        done(Ok(v), vec![]);
                    }
                    Err(e) => done(Err(e), vec![]),
                });
            }
            "cookies.set" => {
                let plan = match cookies::parse_set(&args, &access, &ext, now) {
                    Ok(p) => p,
                    Err(e) => return done(Err(e.0), vec![]),
                };
                let fail = format!("Failed to parse or set cookie named \"{}\".", plan.cookie.name);
                let mut cookie = plan.cookie.clone();
                cookie.store_id = store_id.clone();
                let cookie2 = cookie.clone();
                let p2 = profile.clone();
                signet_web::list_cookies(&profile, move |before| {
                    let before: Vec<CookieRec> = before.unwrap_or_default().iter().map(|c| to_rec(c, &store_id)).collect();
                    let p3 = p2.clone();
                    let finish = move |ok: bool| {
                        if !ok {
                            return done(Err(fail), vec![]);
                        }
                        signet_web::list_cookies(&p2, move |after| {
                            let after: Vec<CookieRec> = after.unwrap_or_default().iter().map(|c| to_rec(c, &cookie.store_id)).collect();
                            let ev = change_events(cookies::diff(&before, &after, secs()));
                            let found = after.iter().find(|c| c.name == cookie.name && c.domain == cookie.domain && c.path == cookie.path).map(|c| c.to_chrome()).unwrap_or(Value::Null);
                            SNAP.with(|s| s.borrow_mut().cookies.insert(cookie.store_id.clone(), after));
                            done(Ok(found), ev);
                        });
                    };
                    if plan.expired {
                        signet_web::remove_cookies(&p3, &plan.url, &plan.cookie.name, move |_| finish(true));
                    } else {
                        signet_web::set_cookie(&p3, &plan.url, &to_raw(&cookie2), finish);
                    }
                });
            }
            _ => {
                // remove
                let d = match cookies::parse_key_details(&method, &args, &access, &ext) {
                    Ok(d) => d,
                    Err(e) => return done(Err(e.0), vec![]),
                };
                let p2 = profile.clone();
                signet_web::list_cookies(&profile, move |before| {
                    let before: Vec<CookieRec> = before.unwrap_or_default().iter().map(|c| to_rec(c, &store_id)).collect();
                    let sid = store_id.clone();
                    let (url, name, p3) = (d.url.clone(), d.name.clone(), p2.clone());
                    signet_web::remove_cookies(&p3, &url, &name, move |_| {
                        signet_web::list_cookies(&p2, move |after| {
                            let after: Vec<CookieRec> = after.unwrap_or_default().iter().map(|c| to_rec(c, &sid)).collect();
                            let ev = change_events(cookies::diff(&before, &after, secs()));
                            SNAP.with(|s| s.borrow_mut().cookies.insert(sid.clone(), after));
                            done(Ok(cookies::removed_details(&d, &sid)), ev);
                        });
                    });
                });
            }
        }
    }

    // ------------------------------------------------------------------ browsing data

    fn ext_browsing_data(&mut self, shared: &Arc<Shared>, call_id: u64, args: &[Value]) {
        let plan = Plan::from_json(args.first().unwrap_or(&Value::Null));
        let since = plan.since;
        let all = stores(self).into_iter().filter(|(_, p)| matches!(p, ProfileKind::Persistent(_))).collect::<Vec<_>>();
        // History and downloads are Signet's own data: done now.
        if plan.wants("history") {
            for r in history_records(self) {
                if r.last_visit >= since {
                    self.history.remove(&r.url);
                }
            }
        }
        if plan.wants("downloads") {
            self.store.data.state.downloads.retain(|d| (d.started_at as f64) < since);
            self.changed();
        }
        if plan.wants("cache") {
            for (_, p) in &all {
                signet_web::clear_profile_cache(p);
            }
        }
        // Web storage of the origins that are known (open tabs, history) or named by the call.
        let storage: Vec<&str> = [("cacheStorage", "cache_storage"), ("fileSystems", "file_systems"), ("indexedDB", "indexeddb"), ("localStorage", "local_storage"), ("serviceWorkers", "service_workers"), ("webSQL", "websql"), ("appcache", "appcache")]
            .iter()
            .filter(|(n, _)| plan.wants(n))
            .map(|(_, t)| *t)
            .collect();
        let origins: Vec<String> = match &plan.origins {
            Some(o) => o.clone(),
            None => {
                let mut set: Vec<String> = history_records(self).iter().filter_map(|r| url::Url::parse(&r.url).ok()).filter(|u| matches!(u.scheme(), "http" | "https")).map(|u| u.origin().ascii_serialization()).collect();
                set.sort();
                set.dedup();
                set.into_iter().filter(|o| plan.covers_origin(o)).collect()
            }
        };
        let view = self.views.ids().into_iter().find_map(|id| self.views.view_of(&id));
        if let (false, Some(view)) = (storage.is_empty(), view) {
            for o in &origins {
                clear_storage(view, o, &storage.join(","));
            }
        }
        // Cookies are asynchronous: the call ends when the last deletion is done.
        let shared = shared.clone();
        let finish = move |ev: Events| shared.push(Inbox::Data { call: Some((call_id, Ok(Value::Null))), events: ev });
        if !plan.wants("cookies") {
            return finish(vec![]);
        }
        let remaining = std::rc::Rc::new(std::cell::Cell::new(all.len()));
        let events = std::rc::Rc::new(RefCell::new(Events::new()));
        let finish = std::rc::Rc::new(RefCell::new(Some(finish)));
        if all.is_empty() {
            if let Some(f) = finish.borrow_mut().take() {
                f(vec![]);
            }
        }
        for (store, profile) in all {
            let (plan, remaining, events, finish, p2) = (plan.clone(), remaining.clone(), events.clone(), finish.clone(), profile.clone());
            signet_web::list_cookies(&profile, move |r| {
                let before: Vec<CookieRec> = r.unwrap_or_default().iter().map(|c| to_rec(c, &store)).collect();
                let doomed: Vec<CookieRec> = before
                    .iter()
                    .filter(|c| {
                        let host = c.domain.trim_start_matches('.');
                        let (https, http) = (plan.covers_origin(&format!("https://{host}")), plan.covers_origin(&format!("http://{host}")));
                        let covered = if plan.exclude_origins.is_some() { https && http } else { https || http };
                        c.creation * 1000.0 >= since && covered
                    })
                    .cloned()
                    .collect();
                let left = std::rc::Rc::new(std::cell::Cell::new(doomed.len()));
                let step = {
                    let (remaining, events, finish, before, store, left) = (remaining.clone(), events.clone(), finish.clone(), before.clone(), store.clone(), left.clone());
                    let p3 = p2.clone();
                    move || {
                        if left.get() > 0 {
                            return;
                        }
                        let (remaining, events, finish, before, store) = (remaining.clone(), events.clone(), finish.clone(), before.clone(), store.clone());
                        signet_web::list_cookies(&p3, move |after| {
                            let after: Vec<CookieRec> = after.unwrap_or_default().iter().map(|c| to_rec(c, &store)).collect();
                            events.borrow_mut().extend(change_events(cookies::diff(&before, &after, secs())));
                            SNAP.with(|s| s.borrow_mut().cookies.insert(store.clone(), after));
                            remaining.set(remaining.get().saturating_sub(1));
                            if remaining.get() == 0 {
                                if let Some(f) = finish.borrow_mut().take() {
                                    f(std::mem::take(&mut *events.borrow_mut()));
                                }
                            }
                        });
                    }
                };
                if doomed.is_empty() {
                    return step();
                }
                let step = std::rc::Rc::new(step);
                for c in doomed {
                    let (left, step) = (left.clone(), step.clone());
                    signet_web::remove_cookies(&p2, &c.url(), &c.name, move |_| {
                        left.set(left.get().saturating_sub(1));
                        step();
                    });
                }
            });
        }
    }

    // ------------------------------------------------------------------ polling for changes made while browsing

    fn data_snapshots_refresh(&mut self) {
        let Some(shared) = self.ext_shared() else { return };
        let (h, b, s) = {
            let host = shared.host();
            (host.has_holder("history"), host.has_holder("bookmarks"), host.has_holder("sessions"))
        };
        let hist = h.then(|| history_records(self));
        let bm = b.then(|| Tree::from_signet(&bookmarks_json(self)));
        let closed = s.then(|| closed_records(self).len());
        SNAP.with(|sn| {
            let mut sn = sn.borrow_mut();
            if hist.is_some() {
                sn.history = hist;
            }
            if bm.is_some() {
                sn.bookmarks = bm;
            }
            if closed.is_some() {
                sn.closed = closed;
            }
        });
    }

    /// Raises the data events for changes since the last look (called on every extension tick).
    pub(super) fn ext_data_poll(&mut self, shared: &Arc<Shared>) {
        let now = now_ms();
        let due = SNAP.with(|s| {
            let mut s = s.borrow_mut();
            if now - s.last_poll >= POLL_MS {
                s.last_poll = now;
                true
            } else {
                false
            }
        });
        if !due {
            return;
        }
        let (h, b, s, c) = {
            let host = shared.host();
            (host.has_holder("history"), host.has_holder("bookmarks"), host.has_holder("sessions"), host.wants_cookie_changes())
        };
        let mut events = Events::new();
        if h {
            let now_list = history_records(self);
            SNAP.with(|sn| {
                let mut sn = sn.borrow_mut();
                if let Some(old) = &sn.history {
                    events.extend(data_exec::diff_history(old, &now_list));
                }
                sn.history = Some(now_list);
            });
        }
        if b {
            let tree = Tree::from_signet(&bookmarks_json(self));
            SNAP.with(|sn| {
                let mut sn = sn.borrow_mut();
                if let Some(old) = &sn.bookmarks {
                    events.extend(signet_extensions::bookmarks::diff(old, &tree));
                }
                sn.bookmarks = Some(tree);
            });
        }
        if s {
            let n = closed_records(self).len();
            SNAP.with(|sn| {
                let mut sn = sn.borrow_mut();
                if sn.closed.is_some_and(|old| old != n) {
                    events.push(("sessions.onChanged".to_string(), vec![]));
                }
                sn.closed = Some(n);
            });
        }
        if !events.is_empty() {
            shared.push(Inbox::Data { call: None, events });
        }
        if c {
            for (store, profile) in stores(self) {
                let shared = shared.clone();
                signet_web::list_cookies(&profile, move |r| {
                    let Ok(raw) = r else { return };
                    let after: Vec<CookieRec> = raw.iter().map(|c| to_rec(c, &store)).collect();
                    let ev = SNAP.with(|sn| {
                        let mut sn = sn.borrow_mut();
                        let ev = sn.cookies.get(&store).map(|old| change_events(cookies::diff(old, &after, secs()))).unwrap_or_default();
                        sn.cookies.insert(store.clone(), after);
                        ev
                    });
                    if !ev.is_empty() {
                        shared.push(Inbox::Data { call: None, events: ev });
                    }
                });
            }
        }
    }
}

/// Clears the given storage types of one origin through DevTools (`Storage.clearDataForOrigin`).
fn clear_storage(view: WebView, origin: &str, types: &str) {
    let p = json!({ "origin": origin, "storageTypes": types }).to_string();
    view.execute_devtools_method("Storage.clearDataForOrigin", &p, |_| {});
}
