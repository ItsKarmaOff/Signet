//! Who listens to which event. Fed by the binder's `__listen` / `__unlisten` and by context closing.
//!
//! - Lazy wake: the listeners a background worker registered are remembered per extension version (like Chromium's lazy
//!   listeners), so an event only starts a stopped worker when it asked for that event the last time it ran.
//! - Host side filters: an event with listeners that all carry a `url` filter that does not match is not delivered.
//!
//! Events nobody reported about (extension unknown to the registry, old installer) behave as before: delivered, and the
//! worker is woken when the emitter asked for it.

use crate::common::JsonStore;
use crate::webnavigation::UrlFilter;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq)]
pub struct Listener {
    pub event: String,
    pub id: u64,
    /// The `filters` object (`{ url: [...] }`), or null.
    pub filter: Value,
}

#[derive(Debug, Clone, PartialEq)]
struct Lazy {
    version: String,
    events: Vec<(String, Value)>,
}

struct Live {
    ext: String,
    worker: bool,
    listeners: Vec<Listener>,
}

/// What to do with an event for an extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wants {
    /// Send it to the running contexts.
    pub deliver: bool,
    /// Start the background worker if it is not running.
    pub wake: bool,
}

#[derive(Default)]
pub struct ListenerRegistry {
    live: HashMap<String, Live>,
    lazy: HashMap<String, Lazy>,
    store: Option<JsonStore>,
}

/// Does `filter` accept the event arguments? Only the `url` filter is evaluated here; other keys are the page's business.
pub fn filter_accepts(filter: &Value, args: &[Value]) -> bool {
    let Some(urls) = filter.get("url").and_then(|u| u.as_array()) else { return true };
    let Some(url) = args.first().and_then(|d| d.get("url")).and_then(|u| u.as_str()) else { return true };
    urls.iter().filter_map(|f| UrlFilter::parse(f).ok()).any(|f| f.matches(url))
}

impl ListenerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// A registry that remembers the lazy listeners in `path`.
    pub fn persistent(path: impl Into<PathBuf>) -> Self {
        let store = JsonStore::new(path);
        let mut lazy = HashMap::new();
        if let Some(Value::Object(m)) = store.read() {
            for (ext, v) in m {
                let version = v.get("version").and_then(|s| s.as_str()).unwrap_or("").to_string();
                let events = v
                    .get("events")
                    .and_then(|e| e.as_array())
                    .map(|a| a.iter().filter_map(|p| Some((p.get(0)?.as_str()?.to_string(), p.get(1).cloned().unwrap_or(Value::Null)))).collect())
                    .unwrap_or_default();
                lazy.insert(ext, Lazy { version, events });
            }
        }
        ListenerRegistry { live: HashMap::new(), lazy, store: Some(store) }
    }

    fn touch(&mut self) {
        if let Some(s) = self.store.as_mut() {
            s.request();
        }
    }

    pub fn flush(&mut self) {
        let doc: serde_json::Map<String, Value> = self.lazy.iter().map(|(e, l)| (e.clone(), json!({ "version": l.version, "events": l.events.iter().map(|(n, f)| json!([n, f])).collect::<Vec<_>>() }))).collect();
        if let Some(s) = self.store.as_mut() {
            s.flush(&Value::Object(doc));
        }
    }

    /// A context added a listener. `worker` marks the background; its listeners are remembered for `version`.
    pub fn add(&mut self, ctx: &str, ext: &str, worker: bool, version: &str, l: Listener) {
        let live = self.live.entry(ctx.to_string()).or_insert_with(|| Live { ext: ext.to_string(), worker, listeners: vec![] });
        live.listeners.retain(|x| !(x.event == l.event && x.id == l.id));
        if worker {
            let lazy = self.lazy.entry(ext.to_string()).or_insert_with(|| Lazy { version: version.to_string(), events: vec![] });
            if lazy.version != version {
                *lazy = Lazy { version: version.to_string(), events: vec![] };
            }
            let key = (l.event.clone(), l.filter.clone());
            if !lazy.events.contains(&key) {
                lazy.events.push(key);
            }
            self.touch();
        }
        if let Some(live) = self.live.get_mut(ctx) {
            live.listeners.push(l);
        }
    }

    pub fn remove(&mut self, ctx: &str, event: &str, id: u64) {
        let Some(live) = self.live.get_mut(ctx) else { return };
        let Some(pos) = live.listeners.iter().position(|l| l.event == event && l.id == id) else { return };
        let gone = live.listeners.remove(pos);
        let (ext, worker) = (live.ext.clone(), live.worker);
        if worker && !self.live.values().any(|c| c.ext == ext && c.worker && c.listeners.iter().any(|l| l.event == gone.event && l.filter == gone.filter)) {
            if let Some(lazy) = self.lazy.get_mut(&ext) {
                lazy.events.retain(|(e, f)| !(*e == gone.event && *f == gone.filter));
                self.touch();
            }
        }
    }

    pub fn context_gone(&mut self, ctx: &str) {
        self.live.remove(ctx);
    }

    /// The extension was uninstalled: its remembered listeners go.
    pub fn forget(&mut self, ext: &str) {
        self.live.retain(|_, l| l.ext != ext);
        if self.lazy.remove(ext).is_some() {
            self.touch();
        }
    }

    /// The extension stopped (unload or reload): live listeners are gone, the remembered ones stay.
    pub fn unloaded(&mut self, ext: &str) {
        self.live.retain(|_, l| l.ext != ext);
    }

    /// The extension is loaded at `version`: what an older version registered no longer counts.
    pub fn begin(&mut self, ext: &str, version: &str) {
        if self.lazy.get(ext).is_some_and(|l| l.version != version) {
            self.lazy.remove(ext);
            self.touch();
        }
    }

    pub fn known(&self, ext: &str) -> bool {
        self.lazy.contains_key(ext)
    }

    pub fn has_listener(&self, ext: &str, event: &str) -> bool {
        self.count(ext, event) > 0
    }

    /// Live listeners of `event` across the contexts of the extension.
    pub fn count(&self, ext: &str, event: &str) -> usize {
        self.live.values().filter(|c| c.ext == ext).flat_map(|c| c.listeners.iter()).filter(|l| l.event == event).count()
    }

    /// How to treat `event` for `ext`. `filtered`: the event has a filter in the schema.
    pub fn wants(&self, ext: &str, event: &str, args: &[Value]) -> Wants {
        let live: Vec<&Listener> = self.live.values().filter(|c| c.ext == ext).flat_map(|c| c.listeners.iter()).filter(|l| l.event == event).collect();
        let lazy: Vec<&Value> = self.lazy.get(ext).map(|l| l.events.iter().filter(|(e, _)| e == event).map(|(_, f)| f).collect()).unwrap_or_default();
        let known = self.known(ext);
        // Without any report the old behavior holds: deliver, and let the emitter decide to wake.
        let wake = !known || lazy.iter().any(|f| filter_accepts(f, args));
        let any_filter = live.iter().map(|l| &l.filter).chain(lazy.iter().copied()).any(|f| !f.is_null());
        let deliver = !any_filter || live.iter().map(|l| &l.filter).chain(lazy.iter().copied()).any(|f| filter_accepts(f, args));
        Wants { deliver, wake }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(event: &str, id: u64, filter: Value) -> Listener {
        Listener { event: event.into(), id, filter }
    }

    #[test]
    fn an_unknown_extension_keeps_the_old_behavior() {
        let r = ListenerRegistry::new();
        assert_eq!(r.wants("x", "alarms.onAlarm", &[]), Wants { deliver: true, wake: true });
    }

    #[test]
    fn only_remembered_events_wake_the_worker() {
        let mut r = ListenerRegistry::new();
        r.add("w1", "x", true, "1", l("alarms.onAlarm", 1, Value::Null));
        assert!(r.known("x"));
        assert!(r.wants("x", "alarms.onAlarm", &[]).wake);
        assert!(!r.wants("x", "tabs.onCreated", &[]).wake);
        // the worker stops: listeners stay remembered
        r.context_gone("w1");
        assert!(r.wants("x", "alarms.onAlarm", &[]).wake);
        // a new version starts from scratch
        r.add("w2", "x", true, "2", l("runtime.onMessage", 1, Value::Null));
        assert!(!r.wants("x", "alarms.onAlarm", &[]).wake);
    }

    #[test]
    fn removing_the_last_worker_listener_forgets_it() {
        let mut r = ListenerRegistry::new();
        r.add("w", "x", true, "1", l("alarms.onAlarm", 1, Value::Null));
        r.remove("w", "alarms.onAlarm", 1);
        assert!(!r.wants("x", "alarms.onAlarm", &[]).wake);
        assert!(!r.has_listener("x", "alarms.onAlarm"));
    }

    #[test]
    fn page_listeners_do_not_wake_the_worker() {
        let mut r = ListenerRegistry::new();
        r.add("w", "x", true, "1", l("runtime.onMessage", 1, Value::Null));
        r.add("p", "x", false, "1", l("tabs.onCreated", 1, Value::Null));
        assert!(r.has_listener("x", "tabs.onCreated"));
        assert!(!r.wants("x", "tabs.onCreated", &[]).wake);
        assert!(r.wants("x", "tabs.onCreated", &[]).deliver);
    }

    #[test]
    fn url_filters_are_applied_on_the_host() {
        let mut r = ListenerRegistry::new();
        let f = json!({ "url": [{ "hostEquals": "a.test" }] });
        r.add("w", "x", true, "1", l("webNavigation.onCommitted", 1, f));
        let hit = [json!({ "url": "https://a.test/p" })];
        let miss = [json!({ "url": "https://b.test/p" })];
        assert_eq!(r.wants("x", "webNavigation.onCommitted", &hit), Wants { deliver: true, wake: true });
        assert_eq!(r.wants("x", "webNavigation.onCommitted", &miss), Wants { deliver: false, wake: false });
    }

    #[test]
    fn lazy_listeners_survive_a_restart_of_the_host() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("extension-listeners.json");
        let mut r = ListenerRegistry::persistent(&path);
        r.add("w", "x", true, "1", l("alarms.onAlarm", 1, Value::Null));
        r.flush();
        let again = ListenerRegistry::persistent(&path);
        assert!(again.known("x") && again.wants("x", "alarms.onAlarm", &[]).wake && !again.wants("x", "tabs.onCreated", &[]).wake);
    }
}
