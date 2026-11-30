//! `chrome.idle`: user activity from the OS input clock and the lock state.

use super::os::{OsBackend, OsHub};
use super::{ApiNamespace, CallCx, Reply};
use crate::common::Emitter;
use crate::host::{Effect, ExtensionHost};
use serde_json::{json, Value};
use std::collections::HashMap;

pub const STATE_EVENT: &str = "idle.onStateChanged";
/// Chrome's default detection interval, in seconds, and its lower bound.
pub const DEFAULT_INTERVAL: u64 = 60;
pub const MIN_INTERVAL: u64 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Active,
    Idle,
    Locked,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Active => "active",
            State::Idle => "idle",
            State::Locked => "locked",
        }
    }
}

/// The state for a detection interval: locked wins over idle, idle needs `interval` seconds without input.
pub fn state_for(idle_seconds: Option<u64>, locked: bool, interval: u64) -> State {
    if locked {
        State::Locked
    } else if idle_seconds.is_some_and(|s| s >= interval) {
        State::Idle
    } else {
        State::Active
    }
}

/// Per-extension detection interval and the last state each one was told.
#[derive(Default)]
pub struct IdleState {
    intervals: HashMap<String, u64>,
    last: HashMap<String, State>,
}

impl IdleState {
    pub fn interval(&self, ext: &str) -> u64 {
        self.intervals.get(ext).copied().unwrap_or(DEFAULT_INTERVAL)
    }

    pub fn set_interval(&mut self, ext: &str, seconds: u64) {
        self.intervals.insert(ext.to_string(), seconds.max(MIN_INTERVAL));
    }

    pub fn forget(&mut self, ext: &str) {
        self.intervals.remove(ext);
        self.last.remove(ext);
    }

    /// Tells every extension whose state changed since the last look.
    pub fn tick(&mut self, os: &dyn OsBackend, emitter: &dyn Emitter) {
        let holders = emitter.extensions_with("idle");
        self.last.retain(|id, _| holders.contains(id));
        if holders.is_empty() {
            return;
        }
        let (idle, locked) = (os.idle_seconds(), os.screen_locked());
        for id in holders {
            let now = state_for(idle, locked, self.interval(&id));
            let before = self.last.insert(id.clone(), now).unwrap_or(State::Active);
            if before != now {
                emitter.emit(&id, STATE_EVENT, vec![json!(now.as_str())], true, true);
            }
        }
    }
}

pub struct Idle;

impl ApiNamespace for Idle {
    fn name(&self) -> &'static str {
        "idle"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["queryState", "setDetectionInterval"].iter().map(|m| format!("idle.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        let secs = args.first().and_then(|v| v.as_u64()).unwrap_or(DEFAULT_INTERVAL).max(MIN_INTERVAL);
        let os: &mut OsHub = &mut host.os;
        match method {
            "idle.queryState" => Reply::json(json!(state_for(os.backend.idle_seconds(), os.backend.screen_locked(), secs).as_str())),
            _ => {
                os.idle.set_interval(cx.ext, secs);
                Reply::ok()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Outbox;
    use std::sync::{Arc, Mutex};

    struct Fake(Mutex<(Option<u64>, bool)>);
    impl OsBackend for Fake {
        fn idle_seconds(&self) -> Option<u64> {
            self.0.lock().map(|g| g.0).unwrap_or(None)
        }
        fn screen_locked(&self) -> bool {
            self.0.lock().map(|g| g.1).unwrap_or(false)
        }
    }

    #[test]
    fn locked_beats_idle_and_idle_needs_the_interval() {
        assert_eq!(state_for(Some(10), false, 60), State::Active);
        assert_eq!(state_for(Some(60), false, 60), State::Idle);
        assert_eq!(state_for(Some(5), true, 60), State::Locked);
        assert_eq!(state_for(None, false, 15), State::Active);
    }

    #[test]
    fn interval_has_a_floor_and_a_default() {
        let mut s = IdleState::default();
        assert_eq!(s.interval("a"), 60);
        s.set_interval("a", 3);
        assert_eq!(s.interval("a"), 15);
    }

    #[test]
    fn events_fire_once_per_change_with_each_extensions_own_interval() {
        let out = Arc::new(Outbox::new());
        out.set_holders("idle", vec!["a".into(), "b".into()]);
        let os = Fake(Mutex::new((Some(0), false)));
        let mut s = IdleState::default();
        s.set_interval("b", 120);
        s.tick(&os, out.as_ref());
        assert!(out.drain().is_empty());
        if let Ok(mut g) = os.0.lock() {
            *g = (Some(70), false);
        }
        s.tick(&os, out.as_ref());
        s.tick(&os, out.as_ref());
        let ev = out.drain();
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].extension_id.as_str(), ev[0].name.as_str(), ev[0].args.clone()), ("a", STATE_EVENT, vec![json!("idle")]));
        if let Ok(mut g) = os.0.lock() {
            *g = (Some(0), true);
        }
        s.tick(&os, out.as_ref());
        assert_eq!(out.drain().len(), 2);
    }
}
