//! `chrome.tabs`. Reads come from the [`TabHost`] snapshot; anything that changes the browser leaves as a typed
//! [`BrowserOp`] and is answered by `ExtensionHost::browser_done`, which hides the url, title and icon of tabs the
//! extension may not see (`Pending::Scrub`). Events come from `tab_events`.

use super::browser::{BrowserOp, Pending};
use super::tab_ops::*;
use super::tab_query::{by_text, tab_matches, url_patterns, QueryEnv};
use super::{errors, ApiNamespace, CallCx, Reply};
use crate::context_kind::ContextKind;
use crate::host::{Effect, ExtensionHost};
use crate::messaging::Target;
use crate::tabs::{parse_capture_args, TabInfo};
use serde_json::{json, Value};

pub struct Tabs;

const METHODS: [&str; 27] = [
    "get", "query", "getCurrent", "sendMessage", "captureVisibleTab", "highlight", "insertCSS", "removeCSS", "detectLanguage", "create", "update", "remove", "reload", "goBack",
    "goForward", "duplicate", "move", "discard", "group", "ungroup", "connect", "getZoom", "setZoom", "getZoomSettings", "setZoomSettings", "getSelected", "getAllInWindow",
];

impl ApiNamespace for Tabs {
    fn name(&self) -> &'static str {
        "tabs"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        METHODS.iter().map(|m| format!("tabs.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        match run(host, cx, method, args, fx) {
            Ok(r) => r,
            Err(e) => Reply::err(e),
        }
    }
}

type Res<T> = Result<T, String>;

fn ask(host: &mut ExtensionHost, cx: &CallCx<'_>, fx: &mut Vec<Effect>, op: TabOp) -> Res<Reply> {
    Ok(host.browser(cx, fx, Pending::Scrub(cx.ext.to_string()), BrowserOp::Tab(op)))
}

fn opt_id(v: &Value) -> Option<i64> {
    v.as_i64()
}

/// The page the extension may see of a tab, or none.
fn json_of(cx: &CallCx<'_>, t: &TabInfo) -> Value {
    t.to_chrome_tab(tab_visible(cx.access, cx.ext, &t.url))
}

/// `setZoom([tabId], zoomFactor)`: the id may be missing. The binder sends full arity, the old installer drops it.
fn tab_and_value(args: &[Value]) -> (Option<i64>, &Value) {
    match args {
        [only] => (None, only),
        [first, second, ..] => (first.as_i64(), second),
        [] => (None, &Value::Null),
    }
}

/// `update([tabId], updateProperties)`: the id may be missing (full arity sends null, the old installer drops it).
fn tab_and_props(args: &[Value]) -> (Option<i64>, &Value) {
    let first = args.first().unwrap_or(&Value::Null);
    if first.is_object() { (None, first) } else { (first.as_i64(), args.get(1).unwrap_or(&Value::Null)) }
}

/// The opener must be a tab of the same window.
fn check_opener(cx: &CallCx<'_>, opener: Option<i64>, window: i64) -> Res<Option<i64>> {
    let Some(id) = opener else { return Ok(None) };
    // A negative id (`TAB_ID_NONE`) clears the opener.
    if id < 0 {
        return Ok(Some(-1));
    }
    let tab = cx.tabs.tab(id).ok_or_else(|| errors::no_tab(id))?;
    if tab.window_id != window {
        return Err("Tab opener must be in the same window as the updated tab.".into());
    }
    Ok(Some(id))
}

fn url_arg(ext: &str, props: &Value) -> Res<Option<String>> {
    props.get("url").and_then(|u| u.as_str()).map(|u| resolve_url(ext, u)).transpose()
}

fn run(host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Res<Reply> {
    let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
    let ext = cx.ext;
    match method {
        "tabs.get" => {
            let id = a(0).as_i64().unwrap_or(-1);
            let t = cx.tabs.tab(id).ok_or_else(|| errors::no_tab(id))?;
            Ok(Reply::json(json_of(cx, &t)))
        }
        "tabs.getCurrent" => {
            // Only a page that lives in a tab has a current tab.
            let tab = host.messaging.context(&cx.ctx.id).and_then(|c| c.tab_id).and_then(|id| cx.tabs.tab(id));
            Ok(match tab {
                Some(t) if cx.ctx.kind == ContextKind::ExtensionPage => Reply::json(json_of(cx, &t)),
                _ => Reply::ok(),
            })
        }
        "tabs.query" => {
            let q = a(0);
            let patterns = url_patterns(q)?;
            let windows = cx.tabs.windows();
            let env = QueryEnv { windows: &windows, current: current_window(host, cx).map(|w| w.id), last_focused: last_focused_window(cx.tabs).map(|w| w.id) };
            let mut candidates: Vec<TabInfo> = cx.tabs.all_tab_ids().into_iter().filter_map(|id| cx.tabs.tab(id)).collect();
            if let Some(active) = cx.tabs.active_tab(None).filter(|t| !candidates.iter().any(|c| c.id == t.id)) {
                candidates.push(active);
            }
            // Matching on the address or title would tell a tab's page to an extension that may not see it.
            let restrict = by_text(q);
            let out: Vec<Value> = candidates.iter().filter(|t| (!restrict || tab_visible(cx.access, ext, &t.url)) && tab_matches(q, &patterns, t, &env)).map(|t| json_of(cx, t)).collect();
            Ok(Reply::json(Value::Array(out)))
        }
        "tabs.getSelected" | "tabs.getAllInWindow" => {
            let window = resolve_window(host, cx, opt_id(a(0)))?;
            let tabs: Vec<TabInfo> = cx.tabs.all_tab_ids().into_iter().filter_map(|id| cx.tabs.tab(id)).filter(|t| t.window_id == window).collect();
            if method == "tabs.getAllInWindow" {
                return Ok(Reply::json(Value::Array(tabs.iter().map(|t| json_of(cx, t)).collect())));
            }
            let t = tabs.iter().find(|t| t.active).cloned().or_else(|| cx.tabs.active_tab(Some(window))).ok_or_else(|| errors::NO_ACTIVE_TAB.to_string())?;
            Ok(Reply::json(json_of(cx, &t)))
        }
        "tabs.sendMessage" => {
            let tab_id = a(0).as_i64().unwrap_or(-1);
            if cx.tabs.tab(tab_id).is_none() {
                return Err(errors::no_tab(tab_id));
            }
            let frame = a(2).get("frameId").and_then(|f| f.as_i64());
            let d = host.messaging.send(&cx.ctx.id, cx.call.id, a(1).clone(), Target::Tab { tab_id, frame_id: frame });
            host.deliveries(d, fx);
            Ok(Reply::Later)
        }
        "tabs.connect" => {
            let tab_id = a(0).as_i64().unwrap_or(-1);
            if cx.tabs.tab(tab_id).is_none() {
                return Err(errors::no_tab(tab_id));
            }
            let info = a(1);
            let name = info.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
            let frame = info.get("frameId").and_then(|f| f.as_i64());
            let (id, d) = host.messaging.connect(&cx.ctx.id, &name, Target::Tab { tab_id, frame_id: frame })?;
            host.deliver_with_tabs(d, cx.tabs, fx);
            Ok(Reply::json(json!(id)))
        }
        "tabs.insertCSS" | "tabs.removeCSS" => Ok(Reply::value(host.tabs_extras.call(cx.tabs, cx.access, ext, method, args))),
        "tabs.captureVisibleTab" => {
            let plan = parse_capture_args(a(0), a(1)).and_then(|p| host.tabs_extras.plan_capture(cx.tabs, cx.access, ext, p.window_id).map(|t| (t, p)));
            Ok(match plan {
                Ok((tab, p)) => host.browser(cx, fx, Pending::Plain, BrowserOp::CaptureVisibleTab { tab_id: tab.id, format: p.format, quality: p.quality }),
                Err(e) => Reply::err(e.0),
            })
        }
        "tabs.detectLanguage" => Ok(match host.tabs_extras.plan_language(cx.tabs, a(0)) {
            Ok(tab) => host.browser(cx, fx, Pending::Language, BrowserOp::DetectLanguage { tab_id: tab.id }),
            Err(e) => Reply::err(e.0),
        }),
        "tabs.create" => {
            let p = a(0);
            let window_id = resolve_window(host, cx, p.get("windowId").and_then(|w| w.as_i64()))?;
            let opener = check_opener(cx, p.get("openerTabId").and_then(|o| o.as_i64()), window_id)?;
            let url = url_arg(ext, p)?;
            let flag = |k: &str| p.get(k).and_then(|b| b.as_bool());
            let active = flag("active").or_else(|| flag("selected")).unwrap_or(true);
            let index = p.get("index").and_then(|i| i.as_i64()).filter(|i| *i >= 0);
            ask(host, cx, fx, TabOp::Create { url, active, pinned: flag("pinned") == Some(true), index, window_id, opener })
        }
        "tabs.update" => {
            let (id, props) = tab_and_props(args);
            let tab = resolve_tab(host, cx, id)?;
            let url = url_arg(ext, props)?;
            let opener = check_opener(cx, props.get("openerTabId").and_then(|o| o.as_i64()), tab.window_id)?;
            let flag = |k: &str| props.get(k).and_then(|b| b.as_bool());
            // `highlighted: true` and `selected: true` make the tab the active one, like `active: true`.
            let active = [flag("active"), flag("highlighted"), flag("selected")].contains(&Some(true));
            ask(host, cx, fx, TabOp::Update { tab_id: tab.id, url, muted: flag("muted"), pinned: flag("pinned"), active, auto_discardable: flag("autoDiscardable"), opener })
        }
        "tabs.remove" => {
            let mut ids = Vec::new();
            let mut then = None;
            for id in int_list(a(0)) {
                if cx.tabs.tab(id).is_none() {
                    then = Some(errors::no_tab(id));
                    break;
                }
                ids.push(id);
            }
            // Nothing to close before the unknown id: the host answers, the app is not bothered.
            if let Some(e) = then.clone().filter(|_| ids.is_empty()) {
                return Err(e);
            }
            ask(host, cx, fx, TabOp::Remove { ids, then })
        }
        "tabs.reload" => {
            let bypass = a(1).get("bypassCache").and_then(|b| b.as_bool()).unwrap_or(false);
            let tab = resolve_tab(host, cx, opt_id(a(0)))?;
            ask(host, cx, fx, TabOp::Reload { tab_id: tab.id, bypass_cache: bypass })
        }
        "tabs.duplicate" => {
            let tab = resolve_tab(host, cx, Some(a(0).as_i64().unwrap_or(-1)))?;
            ask(host, cx, fx, TabOp::Duplicate { tab_id: tab.id })
        }
        "tabs.goBack" | "tabs.goForward" => {
            let tab = resolve_tab(host, cx, opt_id(a(0)))?;
            if method == "tabs.goBack" {
                if !tab.can_go_back {
                    return Err("Cannot find a previous page in history.".into());
                }
                ask(host, cx, fx, TabOp::GoBack { tab_id: tab.id })
            } else {
                if !tab.can_go_forward {
                    return Err("Cannot find a next page in history.".into());
                }
                ask(host, cx, fx, TabOp::GoForward { tab_id: tab.id })
            }
        }
        "tabs.move" => {
            let ids = int_list(a(0));
            let props = a(1);
            let mut moving = Vec::new();
            for id in &ids {
                moving.push(cx.tabs.tab(*id).ok_or_else(|| errors::no_tab(*id))?);
            }
            let window = match props.get("windowId").and_then(|w| w.as_i64()) {
                Some(w) => resolve_window(host, cx, Some(w))?,
                None => moving.first().map(|t| t.window_id).map(Ok).unwrap_or_else(|| resolve_window(host, cx, None))?,
            };
            let index = props.get("index").and_then(|i| i.as_i64()).unwrap_or(-1);
            ask(host, cx, fx, TabOp::Move { ids, window_id: window, index: index.max(-1), single: !a(0).is_array() })
        }
        "tabs.discard" => {
            let tab = match opt_id(a(0)) {
                Some(id) => cx.tabs.tab(id).ok_or_else(|| errors::no_tab(id))?,
                None => least_important(cx).ok_or("Cannot find a tab to discard.")?,
            };
            if tab.discarded {
                return Ok(Reply::json(json_of(cx, &tab)));
            }
            if tab.active {
                return Err(format!("Cannot discard tab with id: {}.", tab.id));
            }
            ask(host, cx, fx, TabOp::Discard { tab_id: tab.id })
        }
        "tabs.group" => {
            let o = a(0);
            let ids = int_list(o.get("tabIds").unwrap_or(&Value::Null));
            let mut tabs = Vec::new();
            for id in &ids {
                tabs.push(cx.tabs.tab(*id).ok_or_else(|| errors::no_tab(*id))?);
            }
            let group_id = o.get("groupId").and_then(|g| g.as_i64());
            let window = match group_id {
                Some(g) => cx.tabs.groups().iter().find(|x| x.id == g).map(|x| x.window_id).ok_or_else(|| no_group(g))?,
                None => match o.get("createProperties").and_then(|c| c.get("windowId")).and_then(|w| w.as_i64()) {
                    Some(w) => resolve_window(host, cx, Some(w))?,
                    None => tabs.first().map(|t| t.window_id).map(Ok).unwrap_or_else(|| resolve_window(host, cx, None))?,
                },
            };
            if tabs.iter().any(|t| t.window_id != window) {
                return Err("Tabs can only be grouped within their own window.".into());
            }
            if group_id.is_none() && tabs.len() < 2 {
                return Err("Signet tab groups need at least two tabs.".into());
            }
            ask(host, cx, fx, TabOp::Group { ids, group_id, window_id: window })
        }
        "tabs.ungroup" => {
            let ids = int_list(a(0));
            for id in &ids {
                cx.tabs.tab(*id).ok_or_else(|| errors::no_tab(*id))?;
            }
            ask(host, cx, fx, TabOp::Ungroup { ids })
        }
        "tabs.getZoom" => {
            let tab = resolve_tab(host, cx, opt_id(a(0)))?;
            Ok(Reply::json(json!(tab.zoom.unwrap_or(1.0))))
        }
        "tabs.getZoomSettings" => {
            let tab = resolve_tab(host, cx, opt_id(a(0)))?;
            Ok(Reply::json(tab.zoom_settings.to_json()))
        }
        "tabs.setZoom" => {
            let (id, value) = tab_and_value(args);
            let factor = value.as_f64().unwrap_or(f64::NAN);
            let tab = resolve_tab(host, cx, id)?;
            if factor.is_nan() || !(factor == 0.0 || (MIN_ZOOM..=MAX_ZOOM).contains(&factor)) {
                return Err(format!("Zoom factor is not within the allowed range: it must be 0 (the default) or between {MIN_ZOOM} and {MAX_ZOOM}."));
            }
            if tab.zoom_settings.mode == "disabled" {
                return Err("Cannot zoom a tab with disabled zoom.".into());
            }
            ask(host, cx, fx, TabOp::Zoom { tab_id: tab.id, factor })
        }
        "tabs.setZoomSettings" => {
            let (id, value) = tab_and_value(args);
            let tab = resolve_tab(host, cx, id)?;
            let mode = value.get("mode").and_then(|m| m.as_str()).unwrap_or("automatic");
            let scope = value.get("scope").and_then(|s| s.as_str()).unwrap_or(if mode == "automatic" { "per-origin" } else { "per-tab" });
            if scope == "per-origin" && mode != "automatic" {
                return Err("Can only set scope to \"per-origin\" in \"automatic\" mode.".into());
            }
            ask(host, cx, fx, TabOp::ZoomSettings { tab_id: tab.id, mode: mode.into(), scope: scope.into() })
        }
        "tabs.highlight" => {
            let info = a(0);
            let window = resolve_window(host, cx, info.get("windowId").and_then(|w| w.as_i64()))?;
            let indexes = int_list(info.get("tabs").unwrap_or(&Value::Null));
            let in_window = |i: i64| cx.tabs.all_tab_ids().into_iter().filter_map(|id| cx.tabs.tab(id)).find(|t| t.window_id == window && t.index == i);
            let Some(first) = indexes.first() else { return Err("No highlighted tab".into()) };
            for i in &indexes {
                if in_window(*i).is_none() {
                    return Err(format!("No tab at index: {i}."));
                }
            }
            let tab = in_window(*first).ok_or_else(|| format!("No tab at index: {first}."))?;
            ask(host, cx, fx, TabOp::Highlight { tab_id: tab.id, window_id: window })
        }
        _ => Err(errors::not_supported(method)),
    }
}

/// The tab `discard()` takes without an id: sleeping candidates only, the longest unused first.
fn least_important(cx: &CallCx<'_>) -> Option<TabInfo> {
    let all: Vec<TabInfo> = cx.tabs.all_tab_ids().into_iter().filter_map(|id| cx.tabs.tab(id)).collect();
    all.into_iter().filter(|t| !t.active && !t.discarded && !t.audible && !t.pinned && t.auto_discardable).min_by(|a, b| a.last_accessed.unwrap_or(0.0).total_cmp(&b.last_accessed.unwrap_or(0.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn update_reads_an_optional_tab_id() {
        assert_eq!(tab_and_props(&[json!({ "url": "x" })]).0, None);
        let two = [json!(5), json!({ "muted": true })];
        assert_eq!(tab_and_props(&two).0, Some(5));
        assert_eq!(tab_and_props(&[Value::Null, json!({ "active": true })]).1, &json!({ "active": true }));
    }

    #[test]
    fn zoom_arguments_may_omit_the_tab() {
        assert_eq!(tab_and_value(&[json!(1.5)]), (None, &json!(1.5)));
        assert_eq!(tab_and_value(&[Value::Null, json!(2.0)]), (None, &json!(2.0)));
        assert_eq!(tab_and_value(&[json!(4), json!(2.0)]), (Some(4), &json!(2.0)));
    }
}
