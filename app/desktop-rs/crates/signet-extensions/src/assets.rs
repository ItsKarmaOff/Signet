//! The page-side scripts (JavaScript files in `assets/`) and how to assemble them for a context.
//!
//! Bridge assumption: the web layer provides `window.__signetPost(channel, json)` (page to app) and calls
//! `window.__signetDispatch(channel, json)` in the page (app to page); `bridge.js` builds a promise based
//! request/response helper on top of the two.

pub const BRIDGE_JS: &str = include_str!("../assets/bridge.js");
pub const INSTALL_JS: &str = include_str!("../assets/extension-apis-install.js");
pub const NET_JS: &str = include_str!("../assets/extension-apis-net.js");
pub const EXTENSION_APIS_JS: &str = include_str!("../assets/extension-apis.js");
pub const WEBSTORE_JS: &str = include_str!("../assets/webstore.js");
pub const API_CATALOG_JSON: &str = crate::catalog::CATALOG_JSON;
/// Schema-driven binder (see README, "API binder"): generic builder, custom bindings, schema and per-namespace statuses.
pub const API_BINDER_JS: &str = include_str!("../assets/api-binder.js");
pub const API_CUSTOM_BINDINGS_JS: &str = include_str!("../assets/api-custom-bindings.js");
/// Page side of tts and publicSuffix, and the Public Suffix List it reads (only sent to extensions with that permission).
pub const API_OS_BINDINGS_JS: &str = include_str!("../assets/api-os-bindings.js");
/// Page side of pageCapture: wraps the MHTML text the host returns in a Blob.
pub const API_CDP_BINDINGS_JS: &str = include_str!("../assets/api-cdp-bindings.js");
pub const PUBLIC_SUFFIX_JS: &str = include_str!("../assets/public-suffix.js");
pub const API_SCHEMA_JSON: &str = include_str!("../assets/api-schema.json");
pub const API_STATUS_JSON: &str = include_str!("../assets/api-status.json");

/// Script for the Web Store pages (bridge + `chrome.webstorePrivate`).
pub fn webstore_script() -> String {
    format!("{BRIDGE_JS}\n;\n{WEBSTORE_JS}\n")
}

/// True when the schema-driven binder builds `chrome` (the default) instead of `extension-apis-install.js`: the config
/// flag `apiBinder`, or else `SIGNET_API_BINDER=0` / `false` in the environment switches it off for one release.
pub fn binder_enabled(config: &serde_json::Value) -> bool {
    config.get("apiBinder").and_then(|v| v.as_bool()).unwrap_or_else(crate::host::binder_default)
}

/// Script for an extension context: the config object, the bridge, the installer and the entry point.
/// `config` is built by `ExtensionHost::page_script`. Uses the binder when `binder_enabled`.
pub fn context_script(config: &serde_json::Value) -> String {
    if binder_enabled(config) {
        return binder_context_script(config);
    }
    format!("globalThis.__signetExtensionConfig = {config};\n{BRIDGE_JS}\n;\n{INSTALL_JS}\n;\n{NET_JS}\n;\n{EXTENSION_APIS_JS}\n")
}

/// Same as `context_script` but always with the binder. The config gets the binder's extras: the api-status of every
/// namespace, the platform, and no catalog (the schema replaces it). `ExtensionHost::page_script` also sends
/// `"argStyle": "full"` (validated full arity arguments and `__listen` reports), which the dispatcher expects.
pub fn binder_context_script(config: &serde_json::Value) -> String {
    let mut cfg = config.clone();
    if let Some(obj) = cfg.as_object_mut() {
        obj.insert("apiBinder".into(), true.into());
        obj.remove("catalog");
        obj.entry("status").or_insert_with(|| serde_json::from_str(API_STATUS_JSON).unwrap_or_default());
        obj.entry("platform").or_insert_with(|| (if cfg!(target_os = "macos") { "mac" } else if cfg!(windows) { "win" } else { "linux" }).into());
    }
    let wants_suffixes = cfg.pointer("/permissions/permissions").and_then(|p| p.as_array()).is_some_and(|p| p.iter().any(|s| s == "publicSuffix"));
    let suffixes = if wants_suffixes { PUBLIC_SUFFIX_JS } else { "" };
    format!(
        "globalThis.__signetExtensionConfig = {cfg};\nglobalThis.__signetApiSchema = {API_SCHEMA_JSON};\n{BRIDGE_JS}\n;\n{INSTALL_JS}\n;\n{API_BINDER_JS}\n;\n{API_CUSTOM_BINDINGS_JS}\n;\n{suffixes}\n;\n{API_OS_BINDINGS_JS}\n;\n{API_CDP_BINDINGS_JS}\n;\n{NET_JS}\n;\n{EXTENSION_APIS_JS}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_ascii_dash_free_and_assemble() {
        for (name, s) in [
            ("bridge", BRIDGE_JS),
            ("install", INSTALL_JS),
            ("net", NET_JS),
            ("entry", EXTENSION_APIS_JS),
            ("webstore", WEBSTORE_JS),
            ("catalog", API_CATALOG_JSON),
            ("binder", API_BINDER_JS),
            ("custom bindings", API_CUSTOM_BINDINGS_JS),
            ("os bindings", API_OS_BINDINGS_JS),
            ("cdp bindings", API_CDP_BINDINGS_JS),
            ("public suffix list", PUBLIC_SUFFIX_JS),
            ("schema", API_SCHEMA_JSON),
            ("status", API_STATUS_JSON),
        ] {
            assert!(!s.contains('\u{2014}') && !s.contains('\u{2013}'), "{name} has a long dash");
        }
        let s = context_script(&serde_json::json!({ "id": "x", "apiBinder": false }));
        assert!(s.starts_with("globalThis.__signetExtensionConfig = {\"apiBinder\":false,\"id\":\"x\"};") || s.starts_with("globalThis.__signetExtensionConfig = {\"id\":\"x\",\"apiBinder\":false};"));
        assert!(s.contains("__signetInstallApis") && s.contains("__signetCrx"));
        assert!(webstore_script().contains("webstorePrivate"));
    }

    #[test]
    fn the_binder_script_embeds_schema_status_and_the_flag() {
        let schema: serde_json::Value = serde_json::from_str(API_SCHEMA_JSON).unwrap();
        assert!(schema["namespaces"]["runtime"]["functions"]["getContexts"].is_object());
        let status: serde_json::Value = serde_json::from_str(API_STATUS_JSON).unwrap();
        assert_eq!(status.as_object().unwrap().len(), schema["namespaces"].as_object().unwrap().len());
        let s = binder_context_script(&serde_json::json!({ "id": "x", "catalog": { "a": 1 } }));
        assert!(s.contains("\"apiBinder\":true") && !s.contains("\"catalog\"") && s.contains("globalThis.__signetApiSchema = {"));
        assert!(s.contains("__signetBindApis") && s.contains("__signetInstallApis"));
        // the flag decides; without it the binder is the default
        assert!(!context_script(&serde_json::json!({ "id": "x", "apiBinder": false })).contains("globalThis.__signetApiSchema = "));
        assert!(context_script(&serde_json::json!({ "id": "x", "apiBinder": true })).contains("globalThis.__signetApiSchema = "));
        assert_eq!(binder_enabled(&serde_json::json!({})), crate::host::binder_default());
    }
}
