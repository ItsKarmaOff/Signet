//! Header hooks of `declarativeNetRequest` (`modifyHeaders`, `responseHeaders` conditions) on top of the web layer's network
//! stages, and the bookmark state that `declarativeContent` rules read.
//!
//! The stages run on the CEF IO thread (see `webapis::net_event`): the DNR decision is made after the `webRequest`
//! listeners had their say, so it sees the headers they produced. What CEF allows: request headers are replaced before the
//! request is sent; a response cannot be rewritten, so response header operations are decided by the engine but not
//! applied, and rules with `responseHeaders` conditions can only redirect.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use signet_extensions::dnr_engine::{DnrEvent, RequestDetails, RequestOutcome};
use signet_web::{NetAnswer, NetEvent, NetStage};

use super::bridge::frame_number;
use super::shared::Shared;
use crate::browser::Core;

/// The web layer stages a set of wanted DNR hooks needs.
pub(super) fn stage_mask(events: &[DnrEvent]) -> u32 {
    events.iter().fold(0, |m, e| match e {
        DnrEvent::OnBeforeRequest => m,
        DnrEvent::OnBeforeSendHeaders => m | NetStage::BeforeSendHeaders.bit(),
        DnrEvent::OnHeadersReceived => m | NetStage::HeadersReceived.bit(),
    })
}

impl Shared {
    /// Tells the web layer which stages anybody wants: `webRequest` listeners and DNR header rules.
    pub(super) fn apply_stages(&self) {
        signet_web::set_net_stages(self.web_stages.load(Ordering::Relaxed) | self.dnr_stages.load(Ordering::Relaxed));
    }
}

/// Response headers as the engine reads them: one entry per name with its values.
fn grouped(headers: &[(String, String)]) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for (k, v) in headers {
        match out.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(k)) {
            Some((_, vals)) => vals.push(v.clone()),
            None => out.push((k.clone(), vec![v.clone()])),
        }
    }
    out
}

fn details(s: &Shared, ev: &NetEvent) -> RequestDetails {
    RequestDetails {
        url: ev.url.clone(),
        method: ev.method.clone(),
        resource_type: Some(ev.resource_type.dnr_name().to_string()),
        tab_id: s.view_tab.read().ok().and_then(|m| m.get(&ev.view).copied()),
        frame_origin: Some(ev.initiator.clone()).filter(|i| !i.is_empty()),
        request_id: Some(ev.request_id.to_string()),
        frame_id: Some(frame_number(&ev.frame_id, ev.is_main_frame)),
        parent_frame_id: Some(if ev.is_main_frame { -1 } else { 0 }),
        request_headers: ev.request_headers.clone(),
        response_headers: grouped(&ev.response_headers),
        ..Default::default()
    }
}

/// Applies the DNR rules that act at this stage to what the `webRequest` side decided (`answer`).
pub(super) fn dnr_net_event(s: &Shared, ev: &NetEvent, answer: NetAnswer) -> NetAnswer {
    if s.dnr_stages.load(Ordering::Relaxed) & ev.stage.bit() == 0 {
        return answer;
    }
    match ev.stage {
        NetStage::BeforeSendHeaders => {
            let headers = match &answer {
                NetAnswer::Continue => ev.request_headers.clone(),
                NetAnswer::RequestHeaders(h) => h.clone(),
                _ => return answer,
            };
            let mut d = details(s, ev);
            d.request_headers = headers;
            let Some(mut host) = s.host_within(Duration::from_millis(20)) else { return answer };
            match host.dnr.send_headers(&d) {
                Some(h) => NetAnswer::RequestHeaders(h),
                None => answer,
            }
        }
        NetStage::HeadersReceived if matches!(answer, NetAnswer::Continue) => {
            let d = details(s, ev);
            let Some(mut host) = s.host_within(Duration::from_millis(20)) else { return answer };
            match host.dnr.headers_received(&d) {
                RequestOutcome::Redirect(url) => NetAnswer::Redirect(url),
                // CEF cannot cancel a response that arrived: a block by a header condition has no effect.
                _ => answer,
            }
        }
        _ => answer,
    }
}

/// Every `url` of a bookmark tree (bookmarks and folders with `children`).
fn collect_urls(v: &Value, out: &mut std::collections::HashSet<String>) {
    match v {
        Value::Array(list) => list.iter().for_each(|i| collect_urls(i, out)),
        Value::Object(o) => {
            if let Some(u) = o.get("url").and_then(|u| u.as_str()) {
                out.insert(u.to_string());
            }
            if let Some(c) = o.get("children") {
                collect_urls(c, out);
            }
        }
        _ => {}
    }
}

impl Core {
    /// Tells the host which tabs show a bookmarked page, while a declarative rule looks at it.
    pub(super) fn ext_sync_bookmarks(&mut self, shared: &Arc<Shared>) {
        if !shared.host().bookmarks_wanted() {
            return;
        }
        let idx = signet_core::model::active_space_idx(self.state());
        let tree = serde_json::to_value(self.state().spaces[idx].bookmarks.clone().unwrap_or_default()).unwrap_or(Value::Null);
        let mut urls = std::collections::HashSet::new();
        collect_urls(&tree, &mut urls);
        let snap = super::tabhost::snapshot(self, std::collections::HashMap::new());
        let tabs: Vec<(i64, String)> = snap.tabs.iter().map(|t| (t.id, t.url.clone())).collect();
        for (id, url) in tabs {
            let fx = shared.host().page_bookmarked(id, urls.contains(&url));
            self.ext_apply(fx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wanted_hooks_become_web_stages() {
        assert_eq!(stage_mask(&[DnrEvent::OnBeforeRequest]), 0);
        assert_eq!(stage_mask(&[DnrEvent::OnBeforeSendHeaders]), NetStage::BeforeSendHeaders.bit());
        assert_eq!(stage_mask(&[DnrEvent::OnBeforeSendHeaders, DnrEvent::OnHeadersReceived]), NetStage::BeforeSendHeaders.bit() | NetStage::HeadersReceived.bit());
    }

    #[test]
    fn response_headers_are_grouped_by_name() {
        let g = grouped(&[("Set-Cookie".into(), "a".into()), ("X".into(), "1".into()), ("set-cookie".into(), "b".into())]);
        assert_eq!(g, vec![("Set-Cookie".to_string(), vec!["a".to_string(), "b".to_string()]), ("X".to_string(), vec!["1".to_string()])]);
    }

    #[test]
    fn bookmark_urls_come_from_nested_folders() {
        let tree = serde_json::json!([{ "url": "https://a/" }, { "title": "f", "children": [{ "url": "https://b/" }, { "children": [{ "url": "https://c/" }] }] }]);
        let mut urls = std::collections::HashSet::new();
        collect_urls(&tree, &mut urls);
        assert_eq!(urls.len(), 3);
        assert!(urls.contains("https://c/"));
    }
}
