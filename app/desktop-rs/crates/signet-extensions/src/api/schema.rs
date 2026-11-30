//! The generated API schema (`assets/api-schema.json`) read by the host: where a method lives, whether it is available
//! to a caller (context, manifest version, platform, permissions, manifest keys) and whether its arguments have the
//! right shape. The page-side binder evaluates the same rules for the same schema, so a forged call gets the same answer
//! as the missing function would.

use serde_json::{Map, Value};
use std::sync::OnceLock;

/// The parsed schema (empty when the embedded JSON is broken, which a test catches).
pub fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| serde_json::from_str(crate::assets::API_SCHEMA_JSON).unwrap_or(Value::Null))
}

pub fn namespaces() -> &'static Map<String, Value> {
    static EMPTY: OnceLock<Map<String, Value>> = OnceLock::new();
    schema().get("namespaces").and_then(|n| n.as_object()).unwrap_or_else(|| EMPTY.get_or_init(Map::new))
}

/// Which table of a namespace a member is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind {
    Function,
    Event,
    Property,
}

pub struct Located {
    /// Namespace name (`tabs`, `system.cpu`).
    pub ns: &'static str,
    pub spec: &'static Value,
    /// The member named right after the namespace, when the schema has it (`getInfo`, `onCreated`, `settings`).
    pub member: Option<(MemberKind, &'static Value)>,
}

/// Finds the namespace of a host method name (`storage.local.get` -> `storage`, `system.cpu.getInfo` -> `system.cpu`).
pub fn locate(method: &str) -> Option<Located> {
    let parts: Vec<&str> = method.split('.').collect();
    for i in (1..parts.len()).rev() {
        let ns = parts[..i].join(".");
        let Some((name, spec)) = namespaces().get_key_value(&ns) else { continue };
        let member = parts.get(i).and_then(|m| {
            [("functions", MemberKind::Function), ("events", MemberKind::Event), ("properties", MemberKind::Property)]
                .into_iter()
                .find_map(|(table, kind)| spec.get(table).and_then(|t| t.get(*m)).map(|v| (kind, v)))
        });
        return Some(Located { ns: name.as_str(), spec, member });
    }
    None
}

/// Names (`tabs.get`) of the functions of a namespace.
pub fn function_paths(ns: &str) -> Vec<String> {
    namespaces().get(ns).and_then(|s| s.get("functions")).and_then(|f| f.as_object()).map(|f| f.keys().map(|k| format!("{ns}.{k}")).collect()).unwrap_or_default()
}

/// Availability alternatives of a member (the first overload's, like the binder).
fn member_alts(m: &Value) -> Option<&Vec<Value>> {
    let s = m.get("overloads").and_then(|o| o.get(0)).unwrap_or(m);
    s.get("availability").and_then(|a| a.as_array())
}

/// Why a member is not available.
#[derive(Debug, Clone, PartialEq)]
pub enum Denied {
    /// Wrong context, manifest version, platform or setup.
    Unavailable,
    /// One of these permissions is needed.
    Permission(Vec<String>),
}

/// What availability depends on. Built by the host for each call.
pub struct Env<'a> {
    /// Chromium feature context: `privileged_extension`, `offscreen_extension`, `unprivileged_extension`, `content_script`,
    /// `user_script`, `web_page`.
    pub feature: &'static str,
    pub manifest_version: u64,
    pub platform: &'static str,
    pub manifest: &'a Value,
    /// Effective permissions: manifest ones plus runtime grants.
    pub permissions: &'a [String],
    /// The caller is the background service worker.
    pub worker: bool,
    pub unpacked: bool,
    pub page_url: &'a str,
    /// Answers features whose availability the host decides (`userScripts`).
    pub delegated: &'a dyn Fn(&str) -> bool,
}

fn permission_valid(name: &str, env: &Env) -> bool {
    match schema().get("permissions").and_then(|p| p.get(name)) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Array(alts)) => alts.iter().any(|a| mv_ok(a, env) && platform_ok(a, env)),
        _ => false,
    }
}

fn mv_ok(alt: &Value, env: &Env) -> bool {
    match alt.get("mv").and_then(|m| m.as_array()) {
        Some(r) => r.first().and_then(|v| v.as_u64()).is_none_or(|lo| env.manifest_version >= lo) && r.get(1).and_then(|v| v.as_u64()).is_none_or(|hi| env.manifest_version <= hi),
        None => true,
    }
}

fn platform_ok(alt: &Value, env: &Env) -> bool {
    alt.get("platforms").and_then(|p| p.as_array()).is_none_or(|l| l.iter().any(|p| p.as_str() == Some(env.platform)))
}

/// `matches` of a web page feature: `<all_urls>` or a pattern that covers the page.
fn page_matches(patterns: &[Value], env: &Env) -> bool {
    patterns.iter().filter_map(|p| p.as_str()).any(|p| p == "<all_urls>" || crate::urlmatch::MatchPattern::parse(p).is_some_and(|m| m.matches(env.page_url)))
}

fn dep_ok(dep: &str, env: &Env, depth: u8) -> bool {
    match dep.split_once(':') {
        Some(("permission", name)) => env.permissions.iter().any(|p| p == name) && permission_valid(name, env),
        Some(("manifest", key)) => env.manifest.get(key).is_some(),
        Some(("api", name)) => depth < 4 && namespace_available(name, env, depth + 1),
        _ => false,
    }
}

fn alt_ok(alt: &Value, parent: Option<&Vec<Value>>, ns: &str, env: &Env, depth: u8) -> Result<(), Denied> {
    let contexts = alt.get("contexts").and_then(|c| c.as_array());
    if let Some(c) = contexts {
        if !c.iter().any(|x| x.as_str() == Some("all") || x.as_str() == Some(env.feature)) {
            return Err(Denied::Unavailable);
        }
    }
    let flag = |k: &str| alt.get(k).and_then(|v| v.as_bool()) == Some(true);
    if let Some(m) = alt.get("matches").and_then(|m| m.as_array()) {
        if env.feature == "web_page" && !page_matches(m, env) {
            return Err(Denied::Unavailable);
        }
    }
    if !mv_ok(alt, env) || !platform_ok(alt, env) || (flag("noServiceWorker") && env.worker) || (flag("unpacked") && !env.unpacked) || (flag("delegated") && !(env.delegated)(ns)) {
        return Err(Denied::Unavailable);
    }
    if let Some(deps) = alt.get("deps").and_then(|d| d.as_array()) {
        let missing: Vec<&str> = deps.iter().filter_map(|d| d.as_str()).filter(|d| !dep_ok(d, env, depth)).collect();
        if !missing.is_empty() {
            let perms: Vec<String> = missing.iter().filter_map(|d| d.strip_prefix("permission:")).map(String::from).collect();
            return Err(if perms.is_empty() { Denied::Unavailable } else { Denied::Permission(perms) });
        }
    }
    if contexts.is_none() {
        if let Some(p) = parent {
            // A member with a feature of its own (`noParent`) takes the contexts of the namespace but not its permission.
            let inherited = |a: &Value| {
                let mut a = a.clone();
                if flag("noParent") {
                    if let Some(o) = a.as_object_mut() {
                        o.remove("deps");
                    }
                }
                alt_ok(&a, None, ns, env, depth).is_ok()
            };
            if !p.iter().any(inherited) {
                return Err(Denied::Unavailable);
            }
        }
    }
    Ok(())
}

fn any_alt(alts: Option<&Vec<Value>>, parent: Option<&Vec<Value>>, ns: &str, env: &Env, depth: u8) -> Result<(), Denied> {
    let Some(alts) = alts else { return Err(Denied::Unavailable) };
    let mut first = None;
    let mut missing: Vec<String> = Vec::new();
    for a in alts {
        match alt_ok(a, parent, ns, env, depth) {
            Ok(()) => return Ok(()),
            Err(Denied::Permission(p)) => {
                for x in p {
                    if !missing.contains(&x) {
                        missing.push(x);
                    }
                }
            }
            Err(e) => first = first.or(Some(e)),
        }
    }
    if !missing.is_empty() { Err(Denied::Permission(missing)) } else { Err(first.unwrap_or(Denied::Unavailable)) }
}

/// A namespace exists for the caller when its own feature is available or one of its members has a feature of its own that is
/// (that is how `chrome.runtime` and `chrome.storage` exist in content scripts).
pub fn namespace_available(name: &str, env: &Env, depth: u8) -> bool {
    let Some(spec) = namespaces().get(name) else { return false };
    if spec.get("internal").and_then(|i| i.as_bool()) == Some(true) {
        return false;
    }
    let own = spec.get("availability").and_then(|a| a.as_array());
    if any_alt(own, None, name, env, depth).is_ok() {
        return true;
    }
    ["functions", "events", "properties"].iter().any(|t| {
        spec.get(*t).and_then(|m| m.as_object()).is_some_and(|m| {
            m.values().any(|v| member_alts(v).is_some_and(|alts| alts.iter().any(|a| (a.get("contexts").is_some() || a.get("noParent").and_then(|b| b.as_bool()) == Some(true)) && alt_ok(a, own, name, env, depth).is_ok())))
        })
    })
}

/// Is this member available to the caller?
pub fn check(loc: &Located, env: &Env) -> Result<(), Denied> {
    let own = loc.spec.get("availability").and_then(|a| a.as_array());
    match loc.member.and_then(|(_, m)| member_alts(m)) {
        Some(alts) => any_alt(Some(alts), own, loc.ns, env, 0),
        None => any_alt(own, None, loc.ns, env, 0),
    }
}

/// Chromium feature context of a caller.
pub fn feature_context(kind: crate::context_kind::ContextKind, page: Option<crate::context_kind::PageType>) -> &'static str {
    use crate::context_kind::{ContextKind as K, PageType as P};
    match (kind, page) {
        (K::ContentScript, _) => "content_script",
        (K::UserScript, _) => "user_script",
        (K::WebPage, _) => "web_page",
        (_, Some(P::Offscreen)) => "offscreen_extension",
        (_, Some(P::Sandbox)) => "unprivileged_extension",
        _ => "privileged_extension",
    }
}

fn type_ok(want: &str, v: &Value) -> bool {
    match want {
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "integer" => v.is_i64() || v.is_u64() || v.as_f64().is_some_and(|f| f.fract() == 0.0),
        "number" => v.is_number(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        // `any`, `ref`, `choices`, `binary`, `function`: the module checks the contents.
        _ => true,
    }
}

/// Checks full-arity arguments against a function's parameters: no extra arguments, no missing required ones, basic types.
/// Functions with overloads are not checked (the page binder resolved them already).
pub fn check_args(spec: &Value, args: &[Value]) -> bool {
    if spec.get("overloads").is_some() {
        return true;
    }
    let Some(params) = spec.get("parameters").and_then(|p| p.as_array()) else { return true };
    if args.len() > params.len() {
        return false;
    }
    params.iter().enumerate().all(|(i, p)| {
        let v = args.get(i).unwrap_or(&Value::Null);
        let ty = p.get("type").and_then(|t| t.as_str()).unwrap_or("any");
        if v.is_null() {
            return p.get("optional").and_then(|o| o.as_bool()) == Some(true) || matches!(ty, "any" | "ref" | "choices" | "function");
        }
        type_ok(ty, v)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env<'a>(feature: &'static str, perms: &'a [String], manifest: &'a Value) -> Env<'a> {
        Env { feature, manifest_version: 3, platform: "mac", manifest, permissions: perms, worker: false, unpacked: false, page_url: "", delegated: &|ns| ns == "userScripts" }
    }

    #[test]
    fn locates_members_and_nested_names() {
        let l = locate("tabs.get").expect("tabs");
        assert!(l.ns == "tabs" && l.member.is_some_and(|(k, _)| k == MemberKind::Function));
        assert_eq!(locate("storage.local.get").map(|l| l.ns), Some("storage"));
        assert_eq!(locate("system.cpu.getInfo").map(|l| l.ns), Some("system.cpu"));
        assert!(locate("nope.nope").is_none());
    }

    #[test]
    fn permissions_and_contexts_decide() {
        let m = json!({ "manifest_version": 3 });
        let none: Vec<String> = vec![];
        let alarms = vec!["alarms".to_string()];
        let l = locate("alarms.create").expect("alarms");
        assert_eq!(check(&l, &env("privileged_extension", &none, &m)), Err(Denied::Permission(vec!["alarms".into()])));
        assert_eq!(check(&l, &env("privileged_extension", &alarms, &m)), Ok(()));
        assert!(check(&l, &env("content_script", &alarms, &m)).is_err());
        assert!(check(&l, &env("web_page", &alarms, &m)).is_err());
        let tabs = locate("tabs.query").expect("tabs");
        assert!(check(&tabs, &env("content_script", &none, &m)).is_err());
        assert_eq!(check(&tabs, &env("privileged_extension", &none, &m)), Ok(()));
    }

    #[test]
    fn content_scripts_keep_storage_and_runtime_messaging() {
        let m = json!({ "manifest_version": 3 });
        let storage = vec!["storage".to_string()];
        assert_eq!(check(&locate("storage.local.get").expect("s"), &env("content_script", &storage, &m)), Ok(()));
        assert_eq!(check(&locate("runtime.sendMessage").expect("r"), &env("content_script", &[], &m)), Ok(()));
        assert!(check(&locate("runtime.getContexts").expect("r"), &env("content_script", &[], &m)).is_err());
    }

    #[test]
    fn argument_shapes() {
        let f = |name: &str| locate(name).and_then(|l| l.member).map(|(_, m)| m).expect("fn");
        assert!(check_args(f("tabs.get"), &[json!(5)]));
        assert!(!check_args(f("tabs.get"), &[json!("5")]));
        assert!(!check_args(f("tabs.get"), &[]));
        assert!(!check_args(f("tabs.get"), &[json!(1), json!(2)]));
        assert!(check_args(f("alarms.create"), &[Value::Null, json!({ "delayInMinutes": 1 })]));
    }
}
