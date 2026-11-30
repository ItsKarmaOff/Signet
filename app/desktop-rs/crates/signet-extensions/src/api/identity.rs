//! `chrome.identity`. Signet has no Google account, so the token calls answer like Chrome with nobody signed in.
//! `launchWebAuthFlow` is real: the app opens the page, the host judges how it ended. `getRedirectURL` runs in the page.

use super::{errors, ApiNamespace, CallCx, Reply};
use crate::host::rtstate::{AuthFlow, AuthSpec, RtOp, WebAuthOutcome};
use crate::host::{Effect, ExtensionHost};
use serde_json::{json, Value};

pub struct Identity;

const NOT_SIGNED_IN: &str = "The user is not signed in.";
const INVALID_CLIENT_ID: &str = "Invalid OAuth2 Client ID.";
const INVALID_SCOPES: &str = "Invalid OAuth2 scopes.";
const INVALID_URL: &str = "\"url\" is invalid.";
const USER_REJECTED: &str = "The user did not approve access.";
const PAGE_LOAD_FAILURE: &str = "Authorization page could not be loaded.";
const INTERACTION_REQUIRED: &str = "User interaction required.";

/// `https://<id>.chromiumapp.org/`, the address a flow ends at.
pub fn redirect_base(extension_id: &str) -> String {
    format!("https://{extension_id}.chromiumapp.org/")
}

impl ApiNamespace for Identity {
    fn name(&self) -> &'static str {
        "identity"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["getAuthToken", "getProfileUserInfo", "removeCachedAuthToken", "clearAllCachedAuthTokens", "launchWebAuthFlow"].iter().map(|m| format!("identity.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let details = args.first().unwrap_or(&Value::Null);
        match method {
            "identity.getAuthToken" => match token_request(cx.manifest, details) {
                Ok(()) => Reply::err(NOT_SIGNED_IN),
                Err(e) => Reply::err(e),
            },
            // Nobody is signed in: no email, no id.
            "identity.getProfileUserInfo" => Reply::json(json!({ "email": "", "id": "" })),
            "identity.removeCachedAuthToken" | "identity.clearAllCachedAuthTokens" => Reply::ok(),
            "identity.launchWebAuthFlow" => launch(host, cx, details, fx),
            _ => Reply::err(errors::not_supported(method)),
        }
    }
}

/// The checks Chrome makes before it looks at the account: an OAuth2 client id and scopes, from the manifest or the call.
fn token_request(manifest: &Value, details: &Value) -> Result<(), &'static str> {
    let oauth = manifest.get("oauth2");
    let client = oauth.and_then(|o| o.get("client_id")).and_then(|c| c.as_str()).unwrap_or("");
    if client.is_empty() {
        return Err(INVALID_CLIENT_ID);
    }
    let scopes = |v: Option<&Value>| v.and_then(|s| s.as_array()).is_some_and(|a| a.iter().any(|s| s.as_str().is_some_and(|s| !s.is_empty())));
    if !scopes(details.get("scopes")) && !scopes(oauth.and_then(|o| o.get("scopes"))) {
        return Err(INVALID_SCOPES);
    }
    Ok(())
}

fn launch(host: &mut ExtensionHost, cx: &CallCx<'_>, details: &Value, fx: &mut Vec<Effect>) -> Reply {
    let url = details.get("url").and_then(|u| u.as_str()).unwrap_or("");
    if !url::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https")) {
        return Reply::err(INVALID_URL);
    }
    let flag = |k: &str, default: bool| details.get(k).and_then(|b| b.as_bool()).unwrap_or(default);
    let interactive = flag("interactive", false);
    host.rt.next_flow += 1;
    let flow = host.rt.next_flow;
    let redirect_prefix = redirect_base(cx.ext);
    host.rt.auth.insert(flow, AuthFlow { call_id: cx.call.id, redirect_prefix: redirect_prefix.clone() });
    fx.push(Effect::Rt(RtOp::AuthStart(AuthSpec {
        flow,
        extension_id: cx.ext.to_string(),
        url: url.to_string(),
        interactive,
        redirect_prefix,
        abort_on_load: flag("abortOnLoadForNonInteractive", true),
        timeout_ms: details.get("timeoutMsForNonInteractive").and_then(|t| t.as_u64()),
    })));
    Reply::Later
}

impl ExtensionHost {
    /// The app reports how the auth page ended.
    pub(crate) fn auth_flow_done(&mut self, flow: u64, outcome: WebAuthOutcome) -> Vec<Effect> {
        let Some(f) = self.rt.auth.remove(&flow) else { return vec![] };
        let result = match outcome {
            WebAuthOutcome::Redirect(url) if url.starts_with(&f.redirect_prefix) => crate::common::CrxResult::ok(json!(url)),
            WebAuthOutcome::Redirect(_) => crate::common::CrxResult::err("Did not redirect to the right URL."),
            WebAuthOutcome::Closed => crate::common::CrxResult::err(USER_REJECTED),
            WebAuthOutcome::LoadFailed => crate::common::CrxResult::err(PAGE_LOAD_FAILURE),
            WebAuthOutcome::NoRedirect | WebAuthOutcome::Timeout => crate::common::CrxResult::err(INTERACTION_REQUIRED),
        };
        vec![Effect::Rt(RtOp::AuthStop { flow }), Effect::Reply { call_id: f.call_id, result }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{ApiContext, ContextKind, CrxResult};
    use crate::host::rtstate::RtAnswer;
    use crate::host::{Call, HostConfig};
    use crate::tabs::{TabHost, TabInfo};

    struct NoTabs;
    impl TabHost for NoTabs {
        fn tab(&self, _: i64) -> Option<TabInfo> {
            None
        }
        fn active_tab(&self, _: Option<i64>) -> Option<TabInfo> {
            None
        }
        fn insert_css(&self, _: i64, _: &str, _: &str) -> Result<String, String> {
            Ok("k".into())
        }
        fn remove_css(&self, _: i64, _: &str) {}
        fn activate_at(&self, _: i64, _: Option<i64>) -> Option<Value> {
            None
        }
        fn read_extension_file(&self, _: &str, _: &str) -> Result<String, String> {
            Err("no".into())
        }
    }

    fn setup(extra: Value) -> (tempfile::TempDir, ExtensionHost, String) {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let dir = d.path().join("ext");
        std::fs::create_dir_all(&dir).expect("dir");
        let mut m = json!({ "manifest_version": 3, "name": "E", "version": "1.0", "permissions": ["identity"] });
        for (k, v) in extra.as_object().expect("object") {
            m[k] = v.clone();
        }
        std::fs::write(dir.join("manifest.json"), m.to_string()).expect("manifest");
        h.add_unpacked(&dir).expect("add");
        let id = crate::id::id_from_path(&dir);
        (d, h, id)
    }

    fn call(h: &mut ExtensionHost, id: &str, n: u64, method: &str, args: Value) -> Vec<Effect> {
        h.call(Call { id: n, extension_id: id.into(), context: ApiContext::new(ContextKind::Worker, "w", ""), method: json!(method), args }, &NoTabs)
    }

    fn reply(fx: &[Effect], n: u64) -> Option<CrxResult> {
        fx.iter().find_map(|e| if let Effect::Reply { call_id, result } = e { (*call_id == n).then(|| result.clone()) } else { None })
    }

    #[test]
    fn token_calls_answer_like_chrome_without_a_signed_in_user() {
        let (_d, mut h, id) = setup(json!({}));
        assert_eq!(reply(&call(&mut h, &id, 1, "identity.getAuthToken", json!([{ "interactive": true }])), 1), Some(CrxResult::err(INVALID_CLIENT_ID)));
        let (_d2, mut h2, id2) = setup(json!({ "oauth2": { "client_id": "x.apps.googleusercontent.com" } }));
        assert_eq!(reply(&call(&mut h2, &id2, 1, "identity.getAuthToken", json!([{}])), 1), Some(CrxResult::err(INVALID_SCOPES)));
        assert_eq!(reply(&call(&mut h2, &id2, 2, "identity.getAuthToken", json!([{ "scopes": ["email"] }])), 2), Some(CrxResult::err(NOT_SIGNED_IN)));
        let (_d3, mut h3, id3) = setup(json!({ "oauth2": { "client_id": "c", "scopes": ["profile"] } }));
        assert_eq!(reply(&call(&mut h3, &id3, 1, "identity.getAuthToken", json!([null])), 1), Some(CrxResult::err(NOT_SIGNED_IN)));
        assert_eq!(reply(&call(&mut h3, &id3, 2, "identity.getProfileUserInfo", json!([null])), 2), Some(CrxResult::ok(json!({ "email": "", "id": "" }))));
        assert_eq!(reply(&call(&mut h3, &id3, 3, "identity.removeCachedAuthToken", json!([{ "token": "t" }])), 3), Some(CrxResult::Ok(None)));
        assert_eq!(reply(&call(&mut h3, &id3, 4, "identity.clearAllCachedAuthTokens", json!([])), 4), Some(CrxResult::Ok(None)));
    }

    #[test]
    fn identity_needs_its_permission() {
        let (_d, mut h, id) = setup(json!({ "permissions": [] }));
        let r = reply(&call(&mut h, &id, 1, "identity.getProfileUserInfo", json!([null])), 1);
        assert!(matches!(r, Some(CrxResult::Err(m)) if m.contains("'identity' permission")));
    }

    #[test]
    fn a_flow_starts_the_page_and_ends_with_the_redirect() {
        let (_d, mut h, id) = setup(json!({}));
        let fx = call(&mut h, &id, 7, "identity.launchWebAuthFlow", json!([{ "url": "https://auth.test/authorize?x=1", "interactive": true }]));
        assert!(reply(&fx, 7).is_none(), "the call waits");
        let Some(Effect::Rt(RtOp::AuthStart(spec))) = fx.iter().find(|e| matches!(e, Effect::Rt(RtOp::AuthStart(_)))) else { panic!("no auth start") };
        assert_eq!(spec.redirect_prefix, format!("https://{id}.chromiumapp.org/"));
        assert!(spec.interactive && spec.abort_on_load && spec.timeout_ms.is_none());
        let done = format!("https://{id}.chromiumapp.org/cb?code=1");
        let out = h.rt_answer(RtAnswer::Auth { flow: spec.flow, outcome: WebAuthOutcome::Redirect(done.clone()) });
        assert_eq!(reply(&out, 7), Some(CrxResult::ok(json!(done))));
        assert!(out.contains(&Effect::Rt(RtOp::AuthStop { flow: spec.flow })));
        assert!(h.rt_answer(RtAnswer::Auth { flow: spec.flow, outcome: WebAuthOutcome::Closed }).is_empty(), "answered once");
    }

    #[test]
    fn flow_failures_use_chromes_texts() {
        let (_d, mut h, id) = setup(json!({}));
        let texts = [
            (WebAuthOutcome::Closed, USER_REJECTED),
            (WebAuthOutcome::LoadFailed, PAGE_LOAD_FAILURE),
            (WebAuthOutcome::NoRedirect, INTERACTION_REQUIRED),
            (WebAuthOutcome::Timeout, INTERACTION_REQUIRED),
            (WebAuthOutcome::Redirect("https://elsewhere.test/".into()), "Did not redirect to the right URL."),
        ];
        for (n, (outcome, text)) in texts.into_iter().enumerate() {
            let n = n as u64 + 10;
            let fx = call(&mut h, &id, n, "identity.launchWebAuthFlow", json!([{ "url": "https://auth.test/", "abortOnLoadForNonInteractive": false, "timeoutMsForNonInteractive": 500 }]));
            let Some(Effect::Rt(RtOp::AuthStart(spec))) = fx.into_iter().find(|e| matches!(e, Effect::Rt(RtOp::AuthStart(_)))) else { panic!("no auth start") };
            assert!(!spec.interactive && !spec.abort_on_load && spec.timeout_ms == Some(500));
            assert_eq!(reply(&h.rt_answer(RtAnswer::Auth { flow: spec.flow, outcome }), n), Some(CrxResult::err(text)));
        }
    }

    #[test]
    fn only_http_addresses_can_start_a_flow() {
        let (_d, mut h, id) = setup(json!({}));
        for bad in ["", "not a url", "javascript:alert(1)", "file:///etc/passwd", "chrome-extension://x/y"] {
            let fx = call(&mut h, &id, 1, "identity.launchWebAuthFlow", json!([{ "url": bad }]));
            assert_eq!(reply(&fx, 1), Some(CrxResult::err(INVALID_URL)), "{bad}");
        }
    }
}
