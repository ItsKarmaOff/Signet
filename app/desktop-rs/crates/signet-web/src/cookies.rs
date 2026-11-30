//! Cookie jar of a profile (`CefCookieManager`): list, set and delete, for the extension cookie APIs.
//!
//! All calls are asynchronous: the result comes back through a callback on the main thread (the CEF UI thread). CEF's
//! cookie struct has no partition key, so only unpartitioned cookies are visible here.

use std::sync::{Arc, Mutex};

use cef::*;

use crate::profile::context_for;
use crate::types::ProfileKind;

/// Microseconds between 1601-01-01 (CEF `cef_basetime_t`) and 1970-01-01.
const EPOCH_DELTA_US: i64 = 11_644_473_600_000_000;

/// A cookie in plain data. Times are seconds since the Unix epoch.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct RawCookie {
    pub name: String,
    pub value: String,
    /// Leading dot for domain cookies.
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    /// 0 unspecified, 1 no restriction, 2 lax, 3 strict.
    pub same_site: u8,
    pub creation: f64,
    pub expires: Option<f64>,
}

fn to_secs(t: &Basetime) -> f64 {
    (t.val - EPOCH_DELTA_US) as f64 / 1_000_000.0
}

fn from_secs(s: f64) -> Basetime {
    Basetime { val: (s * 1_000_000.0) as i64 + EPOCH_DELTA_US }
}

fn raw_of(c: &Cookie) -> RawCookie {
    RawCookie {
        name: c.name.to_string(),
        value: c.value.to_string(),
        domain: c.domain.to_string(),
        path: c.path.to_string(),
        secure: c.secure != 0,
        http_only: c.httponly != 0,
        same_site: match c.same_site.get_raw() {
            x if x == CookieSameSite::NO_RESTRICTION.get_raw() => 1,
            x if x == CookieSameSite::LAX_MODE.get_raw() => 2,
            x if x == CookieSameSite::STRICT_MODE.get_raw() => 3,
            _ => 0,
        },
        creation: to_secs(&c.creation),
        expires: (c.has_expires != 0).then(|| to_secs(&c.expires)),
    }
}

fn cookie_of(r: &RawCookie) -> Cookie {
    let same_site = match r.same_site {
        1 => CookieSameSite::NO_RESTRICTION,
        2 => CookieSameSite::LAX_MODE,
        3 => CookieSameSite::STRICT_MODE,
        _ => CookieSameSite::UNSPECIFIED,
    };
    Cookie {
        size: std::mem::size_of::<Cookie>(),
        name: CefString::from(r.name.as_str()),
        value: CefString::from(r.value.as_str()),
        domain: CefString::from(r.domain.as_str()),
        path: CefString::from(r.path.as_str()),
        secure: r.secure as i32,
        httponly: r.http_only as i32,
        creation: from_secs(r.creation),
        last_access: from_secs(r.creation),
        has_expires: r.expires.is_some() as i32,
        expires: from_secs(r.expires.unwrap_or(0.0)),
        same_site,
        ..Default::default()
    }
}

type Done<T> = Box<dyn FnOnce(T)>;

/// Collects the cookies; the callback runs once, when CEF releases the visitor (after the last cookie, or at once for an
/// empty jar).
struct Collect {
    cookies: Vec<RawCookie>,
    done: Option<Done<Result<Vec<RawCookie>, String>>>,
}

struct Guard(Mutex<Collect>);

impl Drop for Guard {
    fn drop(&mut self) {
        let Ok(mut c) = self.0.lock() else { return };
        if let Some(done) = c.done.take() {
            done(Ok(std::mem::take(&mut c.cookies)));
        }
    }
}

wrap_cookie_visitor! {
    struct Visitor { acc: Arc<Guard> }

    impl CookieVisitor {
        fn visit(&self, cookie: Option<&Cookie>, _count: ::std::os::raw::c_int, _total: ::std::os::raw::c_int, _delete_cookie: Option<&mut ::std::os::raw::c_int>) -> ::std::os::raw::c_int {
            if let (Some(c), Ok(mut g)) = (cookie, self.acc.0.lock()) {
                g.cookies.push(raw_of(c));
            }
            1
        }
    }
}

wrap_set_cookie_callback! {
    struct SetDone { done: Arc<Mutex<Option<Done<bool>>>> }

    impl SetCookieCallback {
        fn on_complete(&self, success: ::std::os::raw::c_int) {
            if let Some(d) = self.done.lock().ok().and_then(|mut g| g.take()) {
                d(success != 0);
            }
        }
    }
}

wrap_delete_cookies_callback! {
    struct DeleteDone { done: Arc<Mutex<Option<Done<i32>>>> }

    impl DeleteCookiesCallback {
        fn on_complete(&self, num_deleted: ::std::os::raw::c_int) {
            if let Some(d) = self.done.lock().ok().and_then(|mut g| g.take()) {
                d(num_deleted);
            }
        }
    }
}

/// Every cookie of the profile.
pub fn list_cookies(profile: &ProfileKind, done: impl FnOnce(Result<Vec<RawCookie>, String>) + 'static) {
    let Some(cm) = context_for(profile).and_then(|c| c.cookie_manager(None)) else { return done(Err("The cookie store is not available.".into())) };
    let guard = Arc::new(Guard(Mutex::new(Collect { cookies: vec![], done: Some(Box::new(done)) })));
    let mut visitor = Visitor::new(guard.clone());
    if cm.visit_all_cookies(Some(&mut visitor)) != 1 {
        if let Ok(mut g) = guard.0.lock() {
            if let Some(d) = g.done.take() {
                d(Err("The cookie store is not available.".into()));
            }
        }
    }
}

/// Writes a cookie for `url`; `done(true)` when the store accepted it.
pub fn set_cookie(profile: &ProfileKind, url: &str, cookie: &RawCookie, done: impl FnOnce(bool) + 'static) {
    let Some(cm) = context_for(profile).and_then(|c| c.cookie_manager(None)) else { return done(false) };
    let slot: Arc<Mutex<Option<Done<bool>>>> = Arc::new(Mutex::new(Some(Box::new(done))));
    let mut cb = SetDone::new(slot.clone());
    if cm.set_cookie(Some(&CefString::from(url)), Some(&cookie_of(cookie)), Some(&mut cb)) != 1 {
        if let Some(d) = slot.lock().ok().and_then(|mut g| g.take()) {
            d(false);
        }
    }
}

/// Deletes the cookies of `url` named `name`; `done` gets the number deleted.
pub fn remove_cookies(profile: &ProfileKind, url: &str, name: &str, done: impl FnOnce(i32) + 'static) {
    let Some(cm) = context_for(profile).and_then(|c| c.cookie_manager(None)) else { return done(0) };
    let slot: Arc<Mutex<Option<Done<i32>>>> = Arc::new(Mutex::new(Some(Box::new(done))));
    let mut cb = DeleteDone::new(slot.clone());
    if cm.delete_cookies(Some(&CefString::from(url)), Some(&CefString::from(name)), Some(&mut cb)) != 1 {
        if let Some(d) = slot.lock().ok().and_then(|mut g| g.take()) {
            d(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basetime_round_trips() {
        let t = from_secs(1_700_000_000.5);
        assert!((to_secs(&t) - 1_700_000_000.5).abs() < 1e-3);
    }
}
