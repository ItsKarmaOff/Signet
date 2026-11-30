//! `chrome.tabs`. Reads come from the [`TabHost`] snapshot; anything that changes the browser leaves as a typed
//! [`BrowserOp`] and is answered by `ExtensionHost::browser_done`.

use super::browser::{BrowserOp, Pending};
use super::{errors, ApiNamespace, CallCx, Reply};
use crate::context_kind::ContextKind;
use crate::host::{query_matches, Effect, ExtensionHost};
use crate::messaging::Target;
use crate::tabs::{parse_capture_args, TabInfo};
use crate::urlmatch::{can_access_url, Access};
use serde_json::Value;

pub struct Tabs;

const METHODS: [&str; 16] = [
    "get", "query", "getCurrent", "sendMessage", "captureVisibleTab", "highlight", "insertCSS", "removeCSS", "detectLanguage", "create", "update", "remove",
    "reload", "goBack", "goForward", "duplicate",
];

impl ApiNamespace for Tabs {
    fn name(&self) -> &'static str {
        "tabs"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        METHODS.iter().map(|m| format!("tabs.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let ext = cx.ext;
        // `url`, `title` and `favIconUrl` need the `tabs` permission or host access for the tab.
        let has_tabs = cx.access.permissions.iter().any(|p| p == "tabs");
        let hosts_only = Access { permissions: vec![], origins: cx.access.origins.clone() };
        let visible = |t: &TabInfo| has_tabs || can_access_url(&hosts_only, ext, &t.url);
        match method {
            "tabs.get" => match a(0).as_i64().and_then(|id| cx.tabs.tab(id)) {
                Some(t) => Reply::json(t.to_chrome_tab(visible(&t))),
                None => Reply::err(errors::no_tab(a(0).as_i64().unwrap_or(-1))),
            },
            "tabs.getCurrent" => {
                // Only a page that lives in a tab has a current tab.
                let tab = host.messaging.context(&cx.ctx.id).and_then(|c| c.tab_id).and_then(|id| cx.tabs.tab(id));
                match tab {
                    Some(t) if cx.ctx.kind == ContextKind::ExtensionPage => Reply::json(t.to_chrome_tab(true)),
                    _ => Reply::ok(),
                }
            }
            "tabs.query" => {
                let q = a(0);
                let active = cx.tabs.active_tab(None);
                let mut candidates: Vec<TabInfo> = active.iter().cloned().collect();
                for id in cx.tabs.all_tab_ids() {
                    if let Some(t) = cx.tabs.tab(id).filter(|t| !candidates.iter().any(|c| c.id == t.id)) {
                        candidates.push(t);
                    }
                }
                // Filtering on `url` or `title` would tell a tab's address to an extension that may not see it.
                let by_text = q.get("url").is_some_and(|v| !v.is_null()) || q.get("title").is_some_and(|v| !v.is_null());
                let out: Vec<Value> = candidates.iter().filter(|t| (!by_text || visible(t)) && query_matches(q, t, &active)).map(|t| t.to_chrome_tab(visible(t))).collect();
                Reply::json(Value::Array(out))
            }
            "tabs.sendMessage" => {
                let tab_id = a(0).as_i64().unwrap_or(-1);
                let frame = a(2).get("frameId").and_then(|f| f.as_i64());
                let d = host.messaging.send(&cx.ctx.id, cx.call.id, a(1).clone(), Target::Tab { tab_id, frame_id: frame });
                host.deliveries(d, fx);
                Reply::Later
            }
            "tabs.highlight" | "tabs.insertCSS" | "tabs.removeCSS" => Reply::value(host.tabs_extras.call(cx.tabs, cx.access, ext, method, args)),
            "tabs.captureVisibleTab" => {
                let plan = parse_capture_args(a(0), a(1)).and_then(|p| host.tabs_extras.plan_capture(cx.tabs, cx.access, ext, p.window_id).map(|t| (t, p)));
                match plan {
                    Ok((tab, p)) => host.browser(cx, fx, Pending::Plain, BrowserOp::CaptureVisibleTab { tab_id: tab.id, format: p.format, quality: p.quality }),
                    Err(e) => Reply::err(e.0),
                }
            }
            "tabs.detectLanguage" => match host.tabs_extras.plan_language(cx.tabs, a(0)) {
                Ok(tab) => host.browser(cx, fx, Pending::Language, BrowserOp::DetectLanguage { tab_id: tab.id }),
                Err(e) => Reply::err(e.0),
            },
            "tabs.create" => {
                let p = a(0);
                let url = match p.get("url").and_then(|u| u.as_str()) {
                    Some(u) => match resolve_url(ext, u) {
                        Ok(u) => Some(u),
                        Err(e) => return Reply::err(e),
                    },
                    None => None,
                };
                let op = BrowserOp::CreateTab { url, active: p.get("active").and_then(|b| b.as_bool()).unwrap_or(true), pinned: p.get("pinned").and_then(|b| b.as_bool()) == Some(true) };
                host.browser(cx, fx, Pending::Plain, op)
            }
            "tabs.update" => {
                let (tab_id, props) = tab_and_props(args);
                let url = match props.get("url").and_then(|u| u.as_str()) {
                    Some(u) => match resolve_url(ext, u) {
                        Ok(u) => Some(u),
                        Err(e) => return Reply::err(e),
                    },
                    None => None,
                };
                if let Some(id) = tab_id.filter(|id| cx.tabs.tab(*id).is_none()) {
                    return Reply::err(errors::no_tab(id));
                }
                let flag = |k: &str| props.get(k).and_then(|b| b.as_bool());
                host.browser(cx, fx, Pending::Plain, BrowserOp::UpdateTab { tab_id, url, muted: flag("muted"), pinned: flag("pinned"), active: flag("active") })
            }
            "tabs.remove" => {
                let ids: Vec<i64> = match a(0) {
                    Value::Array(l) => l.iter().filter_map(|v| v.as_i64()).collect(),
                    v => v.as_i64().into_iter().collect(),
                };
                if let Some(missing) = ids.iter().find(|id| cx.tabs.tab(**id).is_none()) {
                    return Reply::err(errors::no_tab(*missing));
                }
                host.browser(cx, fx, Pending::Plain, BrowserOp::RemoveTabs { ids })
            }
            "tabs.reload" => {
                let bypass = a(1).get("bypassCache").and_then(|b| b.as_bool()).unwrap_or(false) || a(0).get("bypassCache").and_then(|b| b.as_bool()).unwrap_or(false);
                let tab_id = a(0).as_i64();
                if let Some(id) = tab_id.filter(|id| cx.tabs.tab(*id).is_none()) {
                    return Reply::err(errors::no_tab(id));
                }
                host.browser(cx, fx, Pending::Plain, BrowserOp::ReloadTab { tab_id, bypass_cache: bypass })
            }
            "tabs.duplicate" | "tabs.goBack" | "tabs.goForward" => {
                let tab_id = a(0).as_i64();
                if let Some(id) = tab_id.filter(|id| cx.tabs.tab(*id).is_none()) {
                    return Reply::err(errors::no_tab(id));
                }
                host.browser(
                    cx,
                    fx,
                    Pending::Plain,
                    match method {
                        "tabs.duplicate" => BrowserOp::DuplicateTab { tab_id },
                        "tabs.goBack" => BrowserOp::GoBack { tab_id },
                        _ => BrowserOp::GoForward { tab_id },
                    },
                )
            }
            _ => Reply::err(errors::not_supported(method)),
        }
    }
}

/// `update([tabId], updateProperties)`: the id may be missing (full arity sends null, the old installer drops it).
fn tab_and_props(args: &[Value]) -> (Option<i64>, &Value) {
    let first = args.first().unwrap_or(&Value::Null);
    if first.is_object() { (None, first) } else { (first.as_i64(), args.get(1).unwrap_or(&Value::Null)) }
}

/// A URL given by an extension: relative ones are pages of the extension; `javascript:` is refused like Chrome does.
fn resolve_url(ext: &str, url: &str) -> Result<String, String> {
    let lower = url.trim_start().to_ascii_lowercase();
    if lower.starts_with("javascript:") {
        return Err("I'm sorry. I'm afraid I can't do that.".into());
    }
    if url.contains("://") || ["about:", "data:", "blob:", "mailto:"].iter().any(|p| lower.starts_with(p)) {
        return Ok(url.to_string());
    }
    Ok(format!("chrome-extension://{ext}/{}", url.trim_start_matches('/')))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn urls_are_resolved_against_the_extension_and_javascript_is_refused() {
        assert_eq!(resolve_url("abc", "page.html").as_deref(), Ok("chrome-extension://abc/page.html"));
        assert_eq!(resolve_url("abc", "/a/b.html").as_deref(), Ok("chrome-extension://abc/a/b.html"));
        assert_eq!(resolve_url("abc", "https://x.test/").as_deref(), Ok("https://x.test/"));
        assert_eq!(resolve_url("abc", "about:blank").as_deref(), Ok("about:blank"));
        assert!(resolve_url("abc", " JavaScript:alert(1)").is_err());
    }

    #[test]
    fn update_reads_an_optional_tab_id() {
        assert_eq!(tab_and_props(&[json!({ "url": "x" })]).0, None);
        let two = [json!(5), json!({ "muted": true })];
        assert_eq!(tab_and_props(&two).0, Some(5));
        assert_eq!(tab_and_props(&[Value::Null, json!({ "active": true })]).1, &json!({ "active": true }));
    }
}
