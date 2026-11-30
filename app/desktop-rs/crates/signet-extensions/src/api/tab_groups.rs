//! `chrome.tabGroups`, over Signet's day tab groups (a run of two or more tabs of the Today list with a header: name,
//! hue, collapsed). The browser describes them through [`TabHost::groups`]; Chrome's nine colors map to the hues Signet
//! offers (see `color_of_hue`), and `grey`, which Signet has no hue for, reads back as `blue`.

use super::browser::{BrowserOp, Pending};
use super::tab_ops::*;
use super::tab_query::{group_matches, QueryEnv};
use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use serde_json::Value;

pub struct TabGroups;

const METHODS: [&str; 4] = ["get", "query", "update", "move"];

type Res<T> = Result<T, String>;

impl ApiNamespace for TabGroups {
    fn name(&self) -> &'static str {
        "tabGroups"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        METHODS.iter().map(|m| format!("tabGroups.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        match run(host, cx, method, args, fx) {
            Ok(r) => r,
            Err(e) => Reply::err(e),
        }
    }
}

fn run(host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Res<Reply> {
    let a = |i: usize| args.get(i).unwrap_or(&Value::Null);
    let group = |id: i64| cx.tabs.groups().into_iter().find(|g| g.id == id).ok_or_else(|| no_group(id));
    match method {
        "tabGroups.get" => Ok(Reply::json(group(a(0).as_i64().unwrap_or(TAB_GROUP_ID_NONE))?.to_json())),
        "tabGroups.query" => {
            let windows = cx.tabs.windows();
            let env = QueryEnv { windows: &windows, current: current_window(host, cx).map(|w| w.id), last_focused: last_focused_window(cx.tabs).map(|w| w.id) };
            let list: Vec<Value> = cx.tabs.groups().iter().filter(|g| group_matches(a(0), g, &env)).map(|g| g.to_json()).collect();
            Ok(Reply::json(Value::Array(list)))
        }
        "tabGroups.update" => {
            let g = group(a(0).as_i64().unwrap_or(TAB_GROUP_ID_NONE))?;
            let p = a(1);
            let op = GroupOp::Update {
                group_id: g.id,
                title: p.get("title").and_then(|t| t.as_str()).map(String::from),
                color: p.get("color").and_then(|c| c.as_str()).filter(|c| GROUP_COLORS.contains(c)).map(String::from),
                collapsed: p.get("collapsed").and_then(|c| c.as_bool()),
            };
            Ok(host.browser(cx, fx, Pending::Plain, BrowserOp::Group(op)))
        }
        "tabGroups.move" => {
            let g = group(a(0).as_i64().unwrap_or(TAB_GROUP_ID_NONE))?;
            let p = a(1);
            let window = match p.get("windowId").and_then(|w| w.as_i64()) {
                Some(w) => resolve_window(host, cx, Some(w))?,
                None => g.window_id,
            };
            if window != g.window_id {
                return Err("Signet has a single window: a tab group cannot move to another one.".into());
            }
            let index = p.get("index").and_then(|i| i.as_i64()).unwrap_or(-1);
            Ok(host.browser(cx, fx, Pending::Plain, BrowserOp::Group(GroupOp::Move { group_id: g.id, index, window_id: window })))
        }
        _ => Err(super::errors::not_supported(method)),
    }
}
