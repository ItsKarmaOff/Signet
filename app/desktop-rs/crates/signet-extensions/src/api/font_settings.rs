//! `chrome.fontSettings`: fonts and sizes of web pages, stored as `webkit.webprefs.*` engine preferences.
//!
//! Like a `ChromeSetting`, every value has at most one controlling extension (the last to set it) and a level of control
//! per caller. The state is persisted and re-applied when its owner loads. `getFontList` asks the OS for installed fonts.

use super::os::OsBackend;
use super::{ApiNamespace, CallCx, Reply};
use crate::common::{ApiError, ApiResult, Emitter, JsonStore};
use crate::host::{Effect, ExtensionHost};
use crate::settings::Apply;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

pub const FAMILIES: [&str; 7] = ["standard", "sansserif", "serif", "fixed", "cursive", "fantasy", "math"];
/// Script used when a call names none: the common script, which is Chrome's own default.
pub const DEFAULT_SCRIPT: &str = "Zyyy";

const SIZES: [(&str, &str, &str, i64); 3] = [
    // (method suffix, key suffix, event, default pixel size)
    ("DefaultFontSize", "default", "fontSettings.onDefaultFontSizeChanged", 16),
    ("DefaultFixedFontSize", "fixed", "fontSettings.onDefaultFixedFontSizeChanged", 13),
    ("MinimumFontSize", "minimum", "fontSettings.onMinimumFontSizeChanged", 0),
];

/// The font Chrome shows for a family before anybody changes it (the platform's own defaults).
pub fn default_font(family: &str) -> &'static str {
    #[cfg(target_os = "macos")]
    {
        match family {
            "sansserif" => "Helvetica",
            "fixed" => "Courier",
            "cursive" => "Apple Chancery",
            "fantasy" => "Papyrus",
            _ => "Times",
        }
    }
    #[cfg(target_os = "windows")]
    {
        match family {
            "sansserif" => "Arial",
            "fixed" => "Consolas",
            "cursive" => "Comic Sans MS",
            "fantasy" => "Impact",
            _ => "Times New Roman",
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        match family {
            "sansserif" => "Arial",
            "fixed" => "Monospace",
            "cursive" => "Comic Sans MS",
            "fantasy" => "Impact",
            _ => "Times New Roman",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Controller {
    ext: String,
    value: Value,
}

pub struct FontSettings {
    state: HashMap<String, Controller>,
    store: JsonStore,
    emitter: Arc<dyn Emitter>,
    applies: Vec<Apply>,
}

/// `fontSettings.font.<family>.<script>`.
fn font_key(family: &str, script: &str) -> String {
    format!("fontSettings.font.{family}.{script}")
}

/// A script code is four ASCII letters (`Zyyy`, `Hans`, `Arab`...); anything else could name another preference.
fn valid_script(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_alphabetic())
}

impl FontSettings {
    pub fn new(file: impl AsRef<Path>, emitter: Arc<dyn Emitter>) -> Self {
        let store = JsonStore::new(file.as_ref());
        let mut s = FontSettings { state: HashMap::new(), store, emitter, applies: Vec::new() };
        if let Some(Value::Object(map)) = s.store.read().and_then(|d| d.get("settings").cloned()) {
            for (key, c) in map {
                let (Some(ext), Some(value)) = (c.get("extensionId").and_then(|e| e.as_str()), c.get("value")) else { continue };
                if key.starts_with("fontSettings.") {
                    s.state.insert(key, Controller { ext: ext.to_string(), value: value.clone() });
                }
            }
        }
        s
    }

    pub fn flush(&mut self) -> bool {
        let settings: serde_json::Map<String, Value> = self.state.iter().map(|(k, c)| (k.clone(), json!({ "extensionId": c.ext, "value": c.value }))).collect();
        self.store.flush(&json!({ "version": 1, "settings": settings }))
    }

    pub fn take_applies(&mut self) -> Vec<Apply> {
        std::mem::take(&mut self.applies)
    }

    /// An extension that controls values loaded: they are applied again.
    pub fn reapply(&mut self, ext: &str) {
        let mut keys: Vec<&String> = self.state.iter().filter(|(_, c)| c.ext == ext).map(|(k, _)| k).collect();
        keys.sort();
        let applies: Vec<Apply> = keys.into_iter().map(|k| Apply { key: k.clone(), value: self.state[k].value.clone() }).collect();
        self.applies.extend(applies);
    }

    /// The extension was uninstalled: it controls nothing any more.
    pub fn release(&mut self, ext: &str) {
        let keys: Vec<String> = self.state.iter().filter(|(_, c)| c.ext == ext).map(|(k, _)| k.clone()).collect();
        for k in keys {
            self.change(&k, ext, None, &Value::Null);
        }
    }

    fn level(&self, key: &str, ext: &str) -> &'static str {
        match self.state.get(key) {
            None => "controllable_by_this_extension",
            Some(c) if c.ext == ext => "controlled_by_this_extension",
            Some(_) => "controlled_by_other_extensions",
        }
    }

    fn value_or(&self, key: &str, default: Value) -> Value {
        self.state.get(key).map(|c| c.value.clone()).unwrap_or(default)
    }

    /// Changes who controls `key` and tells every extension whose view of it changed. `details` is what the event carries
    /// besides the value and the level (`genericFamily`, `script`).
    fn change(&mut self, key: &str, caller: &str, next: Option<Controller>, details: &Value) {
        let (event, field, default) = self.describe(key);
        let before = self.state.get(key).map(|c| c.ext.clone());
        let mut audience = self.emitter.extensions_with("fontSettings");
        for id in [Some(caller.to_string()), before.clone()].into_iter().flatten() {
            if !audience.contains(&id) {
                audience.push(id);
            }
        }
        let view = |s: &Self, id: &str| (s.value_or(key, default.clone()), s.level(key, id));
        let was: Vec<_> = audience.iter().map(|id| view(self, id)).collect();
        let owner = next.as_ref().map(|c| c.ext.clone());
        match &next {
            Some(c) => {
                self.state.insert(key.to_string(), c.clone());
            }
            None => {
                self.state.remove(key);
            }
        }
        self.store.request();
        self.applies.push(Apply { key: key.to_string(), value: next.map(|c| c.value).unwrap_or(Value::Null) });
        for (id, a) in audience.iter().zip(was) {
            let b = view(self, id);
            if a == b {
                continue;
            }
            let mut d = details.clone();
            d[field] = b.0;
            d["levelOfControl"] = json!(b.1);
            let wake = Some(id) == before.as_ref() || Some(id) == owner.as_ref();
            self.emitter.emit(id, event, vec![d], wake, true);
        }
    }

    /// `(event name, the event's value field, default value)` of a key.
    fn describe(&self, key: &str) -> (&'static str, &'static str, Value) {
        if let Some(size) = SIZES.iter().find(|s| key == format!("fontSettings.size.{}", s.1)) {
            return (size.2, "pixelSize", json!(size.3));
        }
        let family = key.strip_prefix("fontSettings.font.").and_then(|r| r.split('.').next()).unwrap_or("standard");
        ("fontSettings.onFontChanged", "fontId", json!(default_font(family)))
    }

    fn family_and_script(details: &Value) -> ApiResult<(String, String)> {
        let family = details.get("genericFamily").and_then(|v| v.as_str()).unwrap_or("");
        if !FAMILIES.contains(&family) {
            return Err(ApiError::new(format!("Invalid value for argument 1. Property 'genericFamily': Value must be one of: [{}].", FAMILIES.join(", "))));
        }
        let script = details.get("script").and_then(|v| v.as_str()).unwrap_or(DEFAULT_SCRIPT);
        if !valid_script(script) {
            return Err(ApiError::new("Invalid value for argument 1. Property 'script': Value must be a script code."));
        }
        Ok((family.to_string(), script.to_string()))
    }

    pub fn call(&mut self, ext: &str, method: &str, args: &[Value], os: &dyn OsBackend) -> ApiResult<Value> {
        let details = args.first().cloned().unwrap_or(Value::Null);
        let name = method.strip_prefix("fontSettings.").unwrap_or(method);
        match name {
            "getFont" | "setFont" | "clearFont" => {
                let (family, script) = Self::family_and_script(&details)?;
                let key = font_key(&family, &script);
                match name {
                    "getFont" => Ok(json!({ "fontId": self.value_or(&key, json!(default_font(&family))), "levelOfControl": self.level(&key, ext) })),
                    "setFont" => {
                        let id = details.get("fontId").and_then(|v| v.as_str()).ok_or_else(|| ApiError::new("Invalid value for argument 1. Property 'fontId': Expected 'string'."))?;
                        let event = json!({ "genericFamily": family, "script": script });
                        self.change(&key, ext, Some(Controller { ext: ext.to_string(), value: json!(id) }), &event);
                        Ok(Value::Null)
                    }
                    _ => {
                        if self.state.get(&key).is_some_and(|c| c.ext == ext) {
                            self.change(&key, ext, None, &json!({ "genericFamily": family, "script": script }));
                        }
                        Ok(Value::Null)
                    }
                }
            }
            "getFontList" => Ok(Value::Array(os.fonts().into_iter().map(|f| json!({ "fontId": f.id, "displayName": f.display_name })).collect())),
            _ => {
                let Some((_, key_suffix, _, default)) = SIZES.iter().find(|s| name.ends_with(s.0)) else { return Err(ApiError::new(format!("Unknown Extension API - {method}"))) };
                let key = format!("fontSettings.size.{key_suffix}");
                match name.split_at(s_len(name)).0 {
                    "get" => Ok(json!({ "pixelSize": self.value_or(&key, json!(default)), "levelOfControl": self.level(&key, ext) })),
                    "set" => {
                        let px = details.get("pixelSize").and_then(|v| v.as_i64()).ok_or_else(|| ApiError::new("Invalid value for argument 1. Property 'pixelSize': Expected 'integer'."))?;
                        self.change(&key, ext, Some(Controller { ext: ext.to_string(), value: json!(px.max(0)) }), &Value::Null);
                        Ok(Value::Null)
                    }
                    _ => {
                        if self.state.get(&key).is_some_and(|c| c.ext == ext) {
                            self.change(&key, ext, None, &Value::Null);
                        }
                        Ok(Value::Null)
                    }
                }
            }
        }
    }
}

/// Splits `getDefaultFontSize` into the verb (`get`, `set`, `clear`) and the rest.
fn s_len(name: &str) -> usize {
    ["get", "set", "clear"].iter().find(|v| name.starts_with(**v)).map(|v| v.len()).unwrap_or(0)
}

pub struct FontSettingsApi;

impl ApiNamespace for FontSettingsApi {
    fn name(&self) -> &'static str {
        "fontSettings"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        let mut v: Vec<String> = ["getFont", "setFont", "clearFont", "getFontList"].iter().map(|m| format!("fontSettings.{m}")).collect();
        for verb in ["get", "set", "clear"] {
            v.extend(SIZES.iter().map(|s| format!("fontSettings.{verb}{}", s.0)));
        }
        v
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        let backend = host.os.backend.clone();
        Reply::value(host.os.fonts.call(cx.ext, method, args, backend.as_ref()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Outbox;

    struct NoOs;
    impl OsBackend for NoOs {}

    fn make(dir: &Path) -> (FontSettings, Arc<Outbox>) {
        let out = Arc::new(Outbox::new());
        out.set_holders("fontSettings", vec!["A".into(), "B".into()]);
        (FontSettings::new(dir.join("f.json"), out.clone()), out)
    }
    fn call(s: &mut FontSettings, ext: &str, m: &str, a: Value) -> ApiResult<Value> {
        s.call(ext, &format!("fontSettings.{m}"), &[a], &NoOs)
    }

    #[test]
    fn a_font_is_set_read_back_and_applied_to_the_engine() {
        let d = tempfile::tempdir().unwrap();
        let (mut s, out) = make(d.path());
        let before = call(&mut s, "A", "getFont", json!({ "genericFamily": "serif" })).unwrap();
        assert_eq!(before["levelOfControl"], "controllable_by_this_extension");
        call(&mut s, "A", "setFont", json!({ "genericFamily": "serif", "fontId": "Georgia" })).unwrap();
        let after = call(&mut s, "A", "getFont", json!({ "genericFamily": "serif", "script": "Zyyy" })).unwrap();
        assert_eq!((after["fontId"].clone(), after["levelOfControl"].clone()), (json!("Georgia"), json!("controlled_by_this_extension")));
        assert_eq!(call(&mut s, "B", "getFont", json!({ "genericFamily": "serif" })).unwrap()["levelOfControl"], "controlled_by_other_extensions");
        assert_eq!(s.take_applies(), [Apply { key: "fontSettings.font.serif.Zyyy".into(), value: json!("Georgia") }]);
        let ev = out.drain();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].name, "fontSettings.onFontChanged");
        assert_eq!((ev[0].args[0]["fontId"].clone(), ev[0].args[0]["genericFamily"].clone()), (json!("Georgia"), json!("serif")));
    }

    #[test]
    fn only_the_controller_can_clear_and_clearing_applies_null() {
        let d = tempfile::tempdir().unwrap();
        let (mut s, _) = make(d.path());
        call(&mut s, "A", "setDefaultFontSize", json!({ "pixelSize": 20 })).unwrap();
        s.take_applies();
        call(&mut s, "B", "clearDefaultFontSize", json!({})).unwrap();
        assert!(s.take_applies().is_empty());
        call(&mut s, "A", "clearDefaultFontSize", json!({})).unwrap();
        assert_eq!(s.take_applies(), [Apply { key: "fontSettings.size.default".into(), value: Value::Null }]);
        assert_eq!(call(&mut s, "A", "getDefaultFontSize", json!({})).unwrap()["pixelSize"], 16);
    }

    #[test]
    fn sizes_have_chromes_defaults_and_their_own_events() {
        let d = tempfile::tempdir().unwrap();
        let (mut s, out) = make(d.path());
        assert_eq!(call(&mut s, "A", "getDefaultFixedFontSize", json!({})).unwrap()["pixelSize"], 13);
        assert_eq!(call(&mut s, "A", "getMinimumFontSize", json!({})).unwrap()["pixelSize"], 0);
        call(&mut s, "A", "setMinimumFontSize", json!({ "pixelSize": 12 })).unwrap();
        assert_eq!(out.drain()[0].name, "fontSettings.onMinimumFontSizeChanged");
    }

    #[test]
    fn bad_families_and_scripts_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let (mut s, _) = make(d.path());
        assert!(call(&mut s, "A", "getFont", json!({ "genericFamily": "comic" })).is_err());
        assert!(call(&mut s, "A", "getFont", json!({ "genericFamily": "serif", "script": "../x" })).is_err());
        assert!(call(&mut s, "A", "setFont", json!({ "genericFamily": "serif" })).is_err());
    }

    #[test]
    fn control_survives_a_restart_and_is_reapplied() {
        let d = tempfile::tempdir().unwrap();
        let (mut s, _) = make(d.path());
        call(&mut s, "A", "setFont", json!({ "genericFamily": "fixed", "script": "Hans", "fontId": "SimSun" })).unwrap();
        assert!(s.flush());
        let (mut again, _) = make(d.path());
        again.reapply("A");
        assert_eq!(again.take_applies(), [Apply { key: "fontSettings.font.fixed.Hans".into(), value: json!("SimSun") }]);
        again.release("A");
        assert_eq!(call(&mut again, "B", "getFont", json!({ "genericFamily": "fixed", "script": "Hans" })).unwrap()["levelOfControl"], "controllable_by_this_extension");
    }
}
