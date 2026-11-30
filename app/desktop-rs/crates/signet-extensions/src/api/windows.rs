//! `chrome.windows`: the windows the host describes ([`TabHost::windows`]). Signet has one main window; private windows
//! are in memory profiles where extensions do not run, so they are never listed and `create({ incognito: true })`
//! opens one without returning it, like Chrome does for an extension that is not allowed in incognito.

use super::browser::{BrowserOp, Pending};
use super::tab_ops::*;
use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use crate::tabs::WindowInfo;
use serde_json::Value;

pub struct Windows;

const METHODS: [&str; 7] = ["getAll", "getCurrent", "get", "getLastFocused", "create", "update", "remove"];

type Res<T> = Result<T, String>;

impl ApiNamespace for Windows {
    fn name(&self) -> &'static str {
        "windows"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        METHODS.iter().map(|m| format!("windows.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        match run(host, cx, method, args, fx) {
            Ok(r) => r,
            Err(e) => Reply::err(e),
        }
    }
}

/// `getInfo.windowTypes` (default: normal and popup windows).
fn wanted_types(info: &Value) -> Vec<String> {
    match info.get("windowTypes").and_then(|t| t.as_array()) {
        Some(l) => l.iter().filter_map(|t| t.as_str().map(String::from)).collect(),
        None => vec!["normal".into(), "popup".into()],
    }
}

/// The window as the caller may see it: with its tabs when `populate`, which hides what the extension may not read.
fn window_json(cx: &CallCx<'_>, w: &WindowInfo, populate: bool) -> Value {
    let tabs = populate.then(|| {
        let mut all: Vec<_> = cx.tabs.all_tab_ids().into_iter().filter_map(|id| cx.tabs.tab(id)).filter(|t| t.window_id == w.id).collect();
        all.sort_by_key(|t| t.index);
        all.iter().map(|t| t.to_chrome_tab(tab_visible(cx.access, cx.ext, &t.url))).collect()
    });
    w.to_json(tabs)
}

fn bounds_of(o: &Value) -> Bounds {
    let n = |k: &str| o.get(k).and_then(|v| v.as_i64());
    Bounds { left: n("left"), top: n("top"), width: n("width"), height: n("height") }
}

fn check_state(state: Option<&str>, bounds: &Bounds) -> Res<()> {
    match state {
        Some("locked-fullscreen") => Err("Locked fullscreen is only available on ChromeOS.".into()),
        Some(s) if s != "normal" && bounds.any() => Err(format!("The 'minimized', 'maximized' and 'fullscreen' states cannot be combined with 'left', 'top', 'width' or 'height' (state: '{s}').")),
        _ => Ok(()),
    }
}

fn run(host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Res<Reply> {
    let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
    match method {
        "windows.getAll" => {
            let (info, types) = (a(0), wanted_types(a(0)));
            let populate = info.get("populate").and_then(|p| p.as_bool()) == Some(true);
            let list: Vec<Value> = cx.tabs.windows().iter().filter(|w| types.contains(&w.kind)).map(|w| window_json(cx, w, populate)).collect();
            Ok(Reply::json(Value::Array(list)))
        }
        "windows.getCurrent" | "windows.getLastFocused" | "windows.get" => {
            let (id, info) = if method == "windows.get" { (a(0).as_i64().unwrap_or(WINDOW_ID_NONE), a(1)) } else { (WINDOW_ID_CURRENT, a(0)) };
            let window = if method == "windows.getLastFocused" {
                last_focused_window(cx.tabs).ok_or("No last-focused window")?
            } else {
                let id = resolve_window(host, cx, Some(id))?;
                cx.tabs.windows().into_iter().find(|w| w.id == id).ok_or_else(|| no_window(id))?
            };
            // A window of another type than asked for does not exist for this call.
            if !wanted_types(info).contains(&window.kind) {
                return Err(no_window(window.id));
            }
            Ok(Reply::json(window_json(cx, &window, info.get("populate").and_then(|p| p.as_bool()) == Some(true))))
        }
        "windows.create" => {
            let d = a(0);
            let bounds = bounds_of(d);
            let state = d.get("state").and_then(|s| s.as_str());
            check_state(state, &bounds)?;
            let mut urls = Vec::new();
            match d.get("url") {
                Some(Value::String(u)) => urls.push(resolve_url(cx.ext, u)?),
                Some(Value::Array(l)) => {
                    for u in l.iter().filter_map(|u| u.as_str()) {
                        urls.push(resolve_url(cx.ext, u)?);
                    }
                }
                _ => {}
            }
            let tab_id = d.get("tabId").and_then(|t| t.as_i64());
            if let Some(id) = tab_id.filter(|id| cx.tabs.tab(*id).is_none()) {
                return Err(super::errors::no_tab(id));
            }
            if tab_id.is_some() && !urls.is_empty() {
                return Err("Both tabId and url were specified.".into());
            }
            let kind = d.get("type").and_then(|t| t.as_str()).unwrap_or("normal").to_string();
            let op = WindowOp::Create {
                urls,
                tab_id,
                focused: d.get("focused").and_then(|f| f.as_bool()).unwrap_or(true),
                incognito: d.get("incognito").and_then(|i| i.as_bool()) == Some(true),
                state: state.map(String::from),
                bounds,
                kind,
            };
            Ok(host.browser(cx, fx, Pending::Scrub(cx.ext.to_string()), BrowserOp::Window(op)))
        }
        "windows.update" => {
            let id = resolve_window(host, cx, a(0).as_i64())?;
            let info = a(1);
            let bounds = bounds_of(info);
            let state = info.get("state").and_then(|s| s.as_str());
            check_state(state, &bounds)?;
            let op = WindowOp::Update { window_id: id, state: state.map(String::from), focused: info.get("focused").and_then(|f| f.as_bool()), bounds };
            Ok(host.browser(cx, fx, Pending::Scrub(cx.ext.to_string()), BrowserOp::Window(op)))
        }
        "windows.remove" => {
            let id = resolve_window(host, cx, a(0).as_i64())?;
            Ok(host.browser(cx, fx, Pending::Plain, BrowserOp::Window(WindowOp::Remove { window_id: id })))
        }
        _ => Err(super::errors::not_supported(method)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn window_types_default_to_normal_and_popup() {
        assert_eq!(wanted_types(&json!({})), ["normal", "popup"]);
        assert_eq!(wanted_types(&json!({ "windowTypes": ["panel"] })), ["panel"]);
    }

    #[test]
    fn a_state_other_than_normal_cannot_come_with_bounds() {
        let b = bounds_of(&json!({ "width": 800, "top": 10 }));
        assert_eq!((b.width, b.top, b.left), (Some(800), Some(10), None));
        assert!(check_state(Some("maximized"), &b).unwrap_err().contains("cannot be combined"));
        assert!(check_state(Some("normal"), &b).is_ok());
        assert!(check_state(Some("maximized"), &Bounds::default()).is_ok());
        assert!(check_state(Some("locked-fullscreen"), &Bounds::default()).is_err());
    }
}
