//! `chrome.power`: keep the system or the display awake. `reportActivity` is ChromeOS only and absent here.

use super::os::{KeepAwake, OsBackend};
use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;
use std::collections::HashMap;

/// Requests by extension. The strongest one is what the OS is asked for; releasing the last one lets the OS sleep again.
#[derive(Default)]
pub struct PowerState {
    requests: HashMap<String, KeepAwake>,
    held: Option<KeepAwake>,
}

impl PowerState {
    /// What the OS must hold now: `Display` beats `System`.
    fn wanted(&self) -> Option<KeepAwake> {
        self.requests.values().copied().max()
    }

    fn sync(&mut self, os: &dyn OsBackend) {
        let want = self.wanted();
        if want == self.held {
            return;
        }
        match want {
            Some(level) => {
                // A failed request is not remembered, so the next call tries again.
                self.held = if os.keep_awake(level) { Some(level) } else { None };
            }
            None => {
                os.release_keep_awake();
                self.held = None;
            }
        }
    }

    pub fn request(&mut self, ext: &str, level: KeepAwake, os: &dyn OsBackend) {
        self.requests.insert(ext.to_string(), level);
        self.sync(os);
    }

    pub fn release(&mut self, ext: &str, os: &dyn OsBackend) {
        if self.requests.remove(ext).is_some() {
            self.sync(os);
        }
    }

    #[cfg(test)]
    pub fn held(&self) -> Option<KeepAwake> {
        self.held
    }
}

pub struct Power;

impl ApiNamespace for Power {
    fn name(&self) -> &'static str {
        "power"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["requestKeepAwake", "releaseKeepAwake"].iter().map(|m| format!("power.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        let os = &mut host.os;
        if method == "power.releaseKeepAwake" {
            os.power.release(cx.ext, os.backend.as_ref());
            return Reply::ok();
        }
        match args.first().and_then(|v| v.as_str()).and_then(KeepAwake::parse) {
            Some(level) => {
                os.power.request(cx.ext, level, os.backend.as_ref());
                Reply::ok()
            }
            None => Reply::err("Invalid value for argument 1. Value must be one of: [system, display]."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        log: Mutex<Vec<String>>,
        fail: bool,
    }
    impl OsBackend for Fake {
        fn keep_awake(&self, level: KeepAwake) -> bool {
            if let Ok(mut l) = self.log.lock() {
                l.push(format!("hold {level:?}"));
            }
            !self.fail
        }
        fn release_keep_awake(&self) {
            if let Ok(mut l) = self.log.lock() {
                l.push("release".into());
            }
        }
    }
    fn log(f: &Fake) -> Vec<String> {
        f.log.lock().map(|l| l.clone()).unwrap_or_default()
    }

    #[test]
    fn the_strongest_request_wins_and_the_last_release_frees_the_os() {
        let (os, mut p) = (Fake::default(), PowerState::default());
        p.request("a", KeepAwake::System, &os);
        p.request("b", KeepAwake::Display, &os);
        p.request("a", KeepAwake::System, &os);
        assert_eq!(p.held(), Some(KeepAwake::Display));
        p.release("b", &os);
        assert_eq!(p.held(), Some(KeepAwake::System));
        p.release("a", &os);
        p.release("a", &os);
        assert_eq!(log(&os), ["hold System", "hold Display", "hold System", "release"]);
        assert_eq!(p.held(), None);
    }

    #[test]
    fn a_failed_hold_is_retried_on_the_next_request() {
        let (os, mut p) = (Fake { fail: true, ..Default::default() }, PowerState::default());
        p.request("a", KeepAwake::System, &os);
        assert_eq!(p.held(), None);
        p.request("a", KeepAwake::System, &os);
        assert_eq!(log(&os).len(), 2);
    }
}
