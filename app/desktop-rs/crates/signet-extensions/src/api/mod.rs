//! The API dispatcher: one module per namespace behind a trait, one gate for every call.
//!
//! A call goes through [`dispatch`]: the method must be registered by a namespace, the extension must be loaded, the method
//! must be available to the caller (schema: context kind, manifest version, platform, permissions, manifest keys), the
//! arguments must have the shape the schema says, and only then does the namespace run. Adding an API means writing one
//! `impl ApiNamespace`, listing it in [`all`], and keeping `assets/api-status/<namespace>.json` truthful (a test compares
//! the status files with what the namespaces register).
//!
//! Layout: `errors` (texts), `schema` (availability and argument shapes from `assets/api-schema.json`), `listeners`
//! (listener registry, lazy wake, host side filters), `browser` (typed browser operations), one file per namespace.

use crate::common::{ApiContext, ApiResult, CrxResult};
use crate::context_kind::PageType;
use crate::host::{Call, Effect, ExtensionHost};
use crate::tabs::TabHost;
use crate::urlmatch::Access;
use serde_json::Value;
use std::collections::HashMap;

pub mod browser;
pub mod debugger;
pub mod declarative_content;
pub mod errors;
pub mod listeners;
pub mod os;
pub mod os_parse;
pub mod prefmap;
pub mod schema;
pub mod tab_diff;
pub mod tab_events;
pub mod tab_ops;
pub mod tab_query;

mod action;
mod alarms;
mod data;
mod dnr;
mod font_settings;
mod idle;
mod extension;
mod i18n;
mod identity;
mod internal;
mod management;
mod menus;
mod notifications;
mod offscreen;
mod omnibox;
mod page_action;
mod page_capture;
mod permissions;
mod power;
mod proxy_error;
mod public_suffix;
mod runtime;
mod side_panel;
mod scripting;
mod settings;
mod storage;
#[cfg(test)]
mod tab_api_tests;
mod tab_groups;
mod system;
mod tabs;
mod tts;
mod web;
mod windows;

/// What a namespace sees of a call.
pub struct CallCx<'a> {
    pub call: &'a Call,
    pub ext: &'a str,
    pub ctx: &'a ApiContext,
    /// What the calling page is for (`None` for the worker and for content scripts).
    pub page: Option<PageType>,
    pub manifest: &'a Value,
    /// Effective permissions and host access (manifest plus grants).
    pub access: &'a Access,
    pub tabs: &'a dyn TabHost,
}

/// The answer of a namespace.
pub enum Reply {
    Now(CrxResult),
    /// The reply comes later as an `Effect::Reply` (permission dialog, browser operation...).
    Later,
}

impl Reply {
    pub fn value(r: ApiResult<Value>) -> Reply {
        Reply::Now(match r {
            Ok(Value::Null) => CrxResult::Ok(None),
            Ok(v) => CrxResult::ok(v),
            Err(e) => CrxResult::err(e.0),
        })
    }
    pub fn ok() -> Reply {
        Reply::Now(CrxResult::Ok(None))
    }
    pub fn json(v: Value) -> Reply {
        Reply::Now(CrxResult::ok(v))
    }
    pub fn err(e: impl Into<String>) -> Reply {
        Reply::Now(CrxResult::err(e))
    }
}

/// One API namespace (or a family of them) of the host.
pub trait ApiNamespace: Sync {
    /// Name for diagnostics.
    fn name(&self) -> &'static str;

    /// Every method this module answers, with the namespace prefix (`tabs.get`). Internal methods of the page scripts
    /// (`runtime.__reply`) are listed too.
    fn methods(&self, host: &ExtensionHost) -> Vec<String>;

    /// For internal methods (page script plumbing, not in the schema): the permissions of which one is needed (empty: none).
    /// `None` for a public method, which the schema judges.
    fn internal(&self, _method: &str) -> Option<&'static [&'static str]> {
        None
    }

    /// Runs the call. The gate already checked availability, permissions and the shape of `args` (full arity).
    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply;

    /// The first listener of `event` appeared, or the last one went (`count` is what is left across contexts).
    fn listeners_changed(&self, _host: &mut ExtensionHost, _ext: &str, _event: &str, _count: usize, _fx: &mut Vec<Effect>) {}
}

/// Every namespace module, in no particular order.
pub fn all() -> Vec<&'static dyn ApiNamespace> {
    vec![
        &alarms::Alarms,
        &permissions::Permissions,
        &dnr::DeclarativeNetRequest,
        &menus::Commands,
        &menus::ContextMenus,
        &notifications::Notifications,
        &idle::Idle,
        &power::Power,
        &system::System,
        &tts::Tts,
        &font_settings::FontSettingsApi,
        &public_suffix::PublicSuffix,
        &action::Action("action"),
        &action::Action("browserAction"),
        &page_action::PageAction,
        &side_panel::SidePanel,
        &omnibox::Omnibox,
        &tabs::Tabs,
        &windows::Windows,
        &tab_groups::TabGroups,
        &offscreen::Offscreen,
        &debugger::Debugger,
        &page_capture::PageCapture,
        &storage::Storage,
        &declarative_content::DeclarativeContentApi,
        &runtime::Runtime,
        &i18n::I18n,
        &identity::Identity,
        &extension::Extension,
        &management::Management,
        &internal::Internal,
        &settings::Settings,
        &scripting::Scripting("scripting"),
        &scripting::Scripting("userScripts"),
        &data::Data("cookies"),
        &data::Data("browsingData"),
        &data::Data("contentSettings"),
        &data::Data("history"),
        &data::Data("bookmarks"),
        &data::Data("topSites"),
        &data::Data("sessions"),
        &data::Data("search"),
        &data::Data("readingList"),
        &web::Web("webRequest"),
        &web::Web("webNavigation"),
        &web::Web("downloads"),
    ]
}

/// Method name to the module that answers it.
#[derive(Default)]
pub struct Registry {
    by_method: HashMap<String, &'static dyn ApiNamespace>,
}

impl Registry {
    pub fn build(host: &ExtensionHost) -> Self {
        let mut by_method: HashMap<String, &'static dyn ApiNamespace> = HashMap::new();
        for ns in all() {
            for m in ns.methods(host) {
                let clash = by_method.insert(m.clone(), ns).is_some();
                debug_assert!(!clash, "{m} is registered twice");
            }
        }
        Registry { by_method }
    }

    pub fn lookup(&self, method: &str) -> Option<&'static dyn ApiNamespace> {
        self.by_method.get(method).copied()
    }

    /// Every registered method, sorted, without the internal ones of the page scripts.
    pub fn methods(&self) -> Vec<String> {
        let mut v: Vec<String> = self.by_method.iter().filter(|(m, ns)| ns.internal(m).is_none()).map(|(m, _)| m.clone()).collect();
        v.sort();
        v
    }

    /// The module that produces an event: the one that registered a method of the same namespace (`tabs.onCreated` -> tabs).
    pub fn owner_of_event(&self, event: &str) -> Option<&'static dyn ApiNamespace> {
        let prefix = event.rsplit_once('.').map(|(ns, _)| format!("{ns}.")).unwrap_or_default();
        self.by_method.iter().find(|(m, _)| m.starts_with(&prefix)).map(|(_, ns)| *ns)
    }

    pub fn knows(&self, method: &str) -> bool {
        self.by_method.contains_key(method)
    }
}

/// What the gate found out about a call.
struct Gated {
    ns: &'static dyn ApiNamespace,
    manifest: Value,
    access: Access,
    page: Option<PageType>,
}

/// The single check every call passes: registered, extension loaded, available to this context, arguments well formed.
fn gate(host: &ExtensionHost, call: &Call, method: &str) -> Result<Gated, String> {
    let Some(ns) = host.apis.lookup(method) else { return Err(errors::not_supported(method)) };
    let Some(args) = call.args.as_array() else { return Err(errors::invocation(method)) };
    let Some(item) = host.registry.get(&call.extension_id).filter(|i| i.enabled && host.active.contains(&i.id)) else { return Err(errors::NOT_LOADED.into()) };
    let manifest = item.manifest.raw.clone();
    let access = host.access_of(&call.extension_id, &manifest);
    let page = host.page_type_of(&call.extension_id, &call.context);
    let kind = call.context.kind;
    // Which namespaces this kind of context may reach at all (content scripts: runtime, storage, i18n, extension, dom).
    if !crate::isolation::method_allowed(kind, method) {
        return Err(errors::not_available(method));
    }
    if let Some(perms) = ns.internal(method) {
        if kind == crate::context_kind::ContextKind::WebPage {
            return Err(errors::not_available(method));
        }
        if !perms.is_empty() && !perms.iter().any(|p| access.permissions.iter().any(|g| g == p)) {
            return Err(errors::permission(&perms.iter().map(|p| p.to_string()).collect::<Vec<_>>()));
        }
        return Ok(Gated { ns, manifest, access, page });
    }
    let unpacked = item.source == crate::registry::Source::Unpacked;
    let loc = check_path(host, unpacked, &call.context, &manifest, &access, page, method)?;
    // Full arity arguments come from the binder only; the old installer sends what the extension wrote.
    if host.cfg.api_binder {
        if let Some((schema::MemberKind::Function, spec)) = loc.member {
            if !schema::check_args(spec, args) {
                return Err(errors::invocation(method));
            }
        }
    }
    Ok(Gated { ns, manifest, access, page })
}

/// Is the schema member at `path` available to this caller? The one place that evaluates availability.
fn check_path(host: &ExtensionHost, unpacked: bool, ctx: &ApiContext, manifest: &Value, access: &Access, page: Option<PageType>, path: &str) -> Result<schema::Located, String> {
    let Some(loc) = schema::locate(path) else { return Err(errors::not_supported(path)) };
    let delegated = |n: &str| n == "userScripts";
    let env = schema::Env {
        feature: schema::feature_context(ctx.kind, page),
        manifest_version: manifest.get("manifest_version").and_then(|v| v.as_u64()).unwrap_or(2),
        platform: host.platform_name(),
        manifest,
        permissions: &access.permissions,
        // Only an MV3 background is a service worker; an MV2 one is a page.
        worker: ctx.kind == crate::context_kind::ContextKind::Worker && manifest.get("manifest_version").and_then(|v| v.as_u64()).unwrap_or(2) >= 3,
        unpacked,
        page_url: &ctx.url,
        delegated: &delegated,
    };
    match schema::check(&loc, &env) {
        Ok(()) => Ok(loc),
        Err(schema::Denied::Permission(p)) => Err(errors::permission(&p)),
        Err(schema::Denied::Unavailable) => Err(errors::not_available(path)),
    }
}

/// Availability of an event (or another member) for the caller of `cx`; `kind` says what the member must be.
pub(crate) fn available(host: &ExtensionHost, cx: &CallCx<'_>, path: &str, kind: Option<schema::MemberKind>) -> Result<(), String> {
    let unpacked = host.registry.get(cx.ext).is_some_and(|i| i.source == crate::registry::Source::Unpacked);
    let loc = check_path(host, unpacked, cx.ctx, cx.manifest, cx.access, cx.page, path)?;
    match (kind, loc.member) {
        (Some(k), Some((m, _))) if k == m => Ok(()),
        (Some(_), _) => Err(errors::not_available(path)),
        (None, _) => Ok(()),
    }
}

/// `ExtensionHost::call`: gate, run, then deliver what the models queued.
pub(crate) fn dispatch(host: &mut ExtensionHost, call: Call, tabs: &dyn TabHost) -> Vec<Effect> {
    let mut fx = Vec::new();
    let now = host.now();
    host.dnr.set_now(now);
    let method = call.method.as_str().unwrap_or("").to_string();
    match gate(host, &call, &method) {
        Err(e) => fx.push(Effect::Reply { call_id: call.id, result: CrxResult::err(e) }),
        // A tab or window opened on `javascript:` would run code in a page with the extension's say-so: Chrome's text.
        Ok(_) if crate::isolation::screen_call(&method, &call.args).is_err() => {
            let why = crate::isolation::screen_call(&method, &call.args).err().unwrap_or_default();
            fx.push(Effect::Reply { call_id: call.id, result: CrxResult::err(why) });
        }
        Ok(g) => {
            let args: Vec<Value> = call.args.as_array().cloned().unwrap_or_default();
            let cx = CallCx { call: &call, ext: &call.extension_id, ctx: &call.context, page: g.page, manifest: &g.manifest, access: &g.access, tabs };
            if let Reply::Now(result) = g.ns.call(host, &cx, &method, &args, &mut fx) {
                fx.push(Effect::Reply { call_id: call.id, result });
            }
        }
    }
    host.pump(&mut fx);
    fx
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::host::HostConfig;
    use std::collections::HashSet;
    use std::path::Path;

    fn host() -> (tempfile::TempDir, ExtensionHost) {
        let d = tempfile::tempdir().expect("tempdir");
        let h = ExtensionHost::new(HostConfig::new(d.path()));
        (d, h)
    }

    #[test]
    fn registered_methods_are_distinct_and_known_to_the_schema_or_internal() {
        let (_d, h) = host();
        let methods = h.apis.methods();
        assert!(methods.len() > 200, "{} methods", methods.len());
        for m in &methods {
            assert!(schema::locate(m).is_some(), "{m} is registered but its namespace is not in the schema");
        }
        assert!(h.apis.knows("tabs.query") && h.apis.knows("__listen") && !h.apis.knows("tabs.executeScript"));
    }

    /// What the page binder answers on its own (custom bindings, `fns['ns.member']`), without asking the host.
    fn client_side() -> HashSet<String> {
        let re = regex::Regex::new(r"fns\['([A-Za-z0-9.]+)'\]").expect("regex");
        ["assets/api-custom-bindings.js", "assets/api-os-bindings.js", "assets/api-cdp-bindings.js"]
            .iter()
            .flat_map(|f| {
                let js = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(f)).expect("custom bindings");
                re.captures_iter(&js).map(|c| c[1].to_string()).collect::<Vec<_>>()
            })
            .collect()
    }

    /// One source of truth for "what is implemented": the registered namespaces (plus the binder's own members). The
    /// status files, which the page binder and the Settings page read, must say the same.
    #[test]
    fn the_status_files_agree_with_the_registered_methods() {
        let (_d, h) = host();
        let implemented: HashSet<String> = h.implemented_methods().into_iter().chain(client_side()).collect();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/api-status");
        let mut wrong = Vec::new();
        for (ns, _) in schema::namespaces() {
            let status: Value = std::fs::read_to_string(dir.join(format!("{ns}.json"))).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
            assert!(!status.is_null(), "assets/api-status/{ns}.json is missing");
            let ns_ok = !matches!(status["status"].as_str(), Some("stub" | "absent"));
            for path in schema::function_paths(ns) {
                let member = path.strip_prefix(&format!("{ns}.")).unwrap_or("");
                let says = status["members"].get(member).and_then(|m| m["status"].as_str()).map(|s| s != "stub").unwrap_or(ns_ok);
                if says != implemented.contains(&path) {
                    wrong.push(format!("{path}: status file says {}, the host {}", if says { "implemented" } else { "stub" }, if says { "does not register it" } else { "registers it" }));
                }
            }
        }
        assert!(wrong.is_empty(), "update assets/api-status (python3 tools/gen_api_schema.py) or the namespace modules:\n{}", wrong.join("\n"));
    }
}
