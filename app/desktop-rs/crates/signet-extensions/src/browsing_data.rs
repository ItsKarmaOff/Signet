//! `chrome.browsingData`: parsing of `RemovalOptions` and `DataTypeSet`, the answer of `settings()` and the plan the app
//! carries out (cookies, cache, history, downloads, per origin web storage).

use crate::common::{ApiError, ApiResult};
use crate::datacommon::{invocation_error, object_arg, opt_f64};
use serde_json::{json, Map, Value};

/// Every data type, in the order Chrome documents them.
pub const TYPES: [&str; 14] = ["appcache", "cache", "cacheStorage", "cookies", "downloads", "fileSystems", "formData", "history", "indexedDB", "localStorage", "passwords", "pluginData", "serviceWorkers", "webSQL"];

/// Types that can be removed for chosen origins only.
pub const FILTERABLE: [&str; 8] = ["appcache", "cacheStorage", "cookies", "fileSystems", "indexedDB", "localStorage", "serviceWorkers", "webSQL"];

/// Types Chrome removes by default in the clear-data dialog (`settings()`).
const DEFAULT_ON: [&str; 6] = ["cache", "cookies", "downloads", "formData", "history", "passwords"];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    /// Milliseconds since the epoch; 0 = everything.
    pub since: f64,
    pub origins: Option<Vec<String>>,
    pub exclude_origins: Option<Vec<String>>,
    pub types: Vec<String>,
}

impl Plan {
    pub fn to_json(&self) -> Value {
        json!({ "since": self.since, "origins": self.origins, "excludeOrigins": self.exclude_origins, "types": self.types })
    }

    pub fn from_json(v: &Value) -> Plan {
        let list = |k: &str| v.get(k).and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect::<Vec<_>>());
        Plan { since: v.get("since").and_then(|s| s.as_f64()).unwrap_or(0.0), origins: list("origins"), exclude_origins: list("excludeOrigins"), types: list("types").unwrap_or_default() }
    }

    pub fn wants(&self, t: &str) -> bool {
        self.types.iter().any(|x| x == t)
    }

    /// Does the plan cover this origin (`https://host`)? Without origin filters every origin counts.
    pub fn covers_origin(&self, origin: &str) -> bool {
        let o = origin.trim_end_matches('/');
        if let Some(list) = &self.origins {
            return list.iter().any(|x| x.trim_end_matches('/') == o);
        }
        if let Some(list) = &self.exclude_origins {
            return !list.iter().any(|x| x.trim_end_matches('/') == o);
        }
        true
    }
}

fn origin_list(o: &Map<String, Value>, key: &str, method: &str, sig: &str) -> ApiResult<Option<Vec<String>>> {
    let Some(v) = o.get(key).filter(|v| !v.is_null()) else { return Ok(None) };
    let a = v.as_array().ok_or_else(|| invocation_error(method, sig, "options", &format!("Property '{key}': Invalid type: expected array.")))?;
    let mut out = Vec::new();
    for e in a {
        let s = e.as_str().ok_or_else(|| invocation_error(method, sig, "options", &format!("Property '{key}': Invalid type: expected string.")))?;
        let u = url::Url::parse(s).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some());
        match u {
            Some(u) => out.push(u.origin().ascii_serialization()),
            None => return Err(ApiError::new(format!("Invalid origin: {s}"))),
        }
    }
    Ok(Some(out))
}

/// Plan of `remove(options, dataToRemove)`; the shortcut methods pass the one type they stand for.
pub fn parse(method: &str, args: &[Value], types_from_name: Option<&str>) -> ApiResult<Plan> {
    let sig = if types_from_name.is_some() { "object options, function callback" } else { "object options, object dataToRemove, function callback" };
    let o = object_arg(args, 0, method, sig, "options")?;
    let since = opt_f64(o, "since", method, sig, "options")?.unwrap_or(0.0).max(0.0);
    let origins = origin_list(o, "origins", method, sig)?;
    let exclude = origin_list(o, "excludeOrigins", method, sig)?;
    if origins.is_some() && exclude.is_some() {
        return Err(ApiError::new("Can't specify both 'origins' and 'excludeOrigins'."));
    }
    let types: Vec<String> = match types_from_name {
        Some(t) => vec![t.to_string()],
        None => {
            let d = object_arg(args, 1, method, sig, "dataToRemove")?;
            let mut v = Vec::new();
            for (k, val) in d {
                if !TYPES.contains(&k.as_str()) {
                    return Err(invocation_error(method, sig, "dataToRemove", &format!("Unexpected property: '{k}'.")));
                }
                match val {
                    Value::Bool(true) => v.push(k.clone()),
                    Value::Bool(false) | Value::Null => {}
                    _ => return Err(invocation_error(method, sig, "dataToRemove", &format!("Property '{k}': Invalid type: expected boolean."))),
                }
            }
            v
        }
    };
    if (origins.is_some() || exclude.is_some()) && types.iter().any(|t| !FILTERABLE.contains(&t.as_str())) {
        return Err(ApiError::new("At least one data type doesn't support filtering by origin."));
    }
    Ok(Plan { since, origins, exclude_origins: exclude, types })
}

/// Data type of `removeX`.
pub fn type_of_method(method: &str) -> Option<&'static str> {
    let n = method.strip_prefix("browsingData.remove")?;
    TYPES.iter().find(|t| t.eq_ignore_ascii_case(n)).copied()
}

/// `browsingData.settings()`: the defaults of the clear-data dialog; every type may be removed.
pub fn settings() -> Value {
    let flags = |f: &dyn Fn(&str) -> bool| Value::Object(TYPES.iter().map(|t| (t.to_string(), json!(f(t)))).collect());
    json!({
        "options": { "since": 0, "originTypes": { "unprotectedWeb": true, "protectedWeb": false, "extension": false } },
        "dataToRemove": flags(&|t| DEFAULT_ON.contains(&t)),
        "dataRemovalPermitted": flags(&|_| true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_collects_the_types() {
        let p = parse("browsingData.remove", &[json!({ "since": 5 }), json!({ "cookies": true, "cache": false, "history": true })], None).unwrap();
        assert_eq!(p.since, 5.0);
        assert_eq!(p.types, vec!["cookies", "history"]);
        assert!(p.origins.is_none());
    }

    #[test]
    fn origins_are_validated_and_normalised() {
        let p = parse("browsingData.remove", &[json!({ "origins": ["https://example.com/path"] }), json!({ "cookies": true })], None).unwrap();
        assert_eq!(p.origins, Some(vec!["https://example.com".to_string()]));
        assert!(p.covers_origin("https://example.com"));
        assert!(!p.covers_origin("https://other.com"));
        assert_eq!(parse("browsingData.remove", &[json!({ "origins": ["ftp://x"] }), json!({ "cookies": true })], None).unwrap_err().0, "Invalid origin: ftp://x");
        assert!(parse("browsingData.remove", &[json!({ "origins": ["https://a.com"], "excludeOrigins": ["https://b.com"] }), json!({})], None).is_err());
    }

    #[test]
    fn non_filterable_types_reject_origins() {
        let e = parse("browsingData.remove", &[json!({ "origins": ["https://a.com"] }), json!({ "cache": true })], None).unwrap_err();
        assert_eq!(e.0, "At least one data type doesn't support filtering by origin.");
    }

    #[test]
    fn exclude_origins_cover_the_rest() {
        let p = parse("browsingData.removeCookies", &[json!({ "excludeOrigins": ["https://a.com"] })], Some("cookies")).unwrap();
        assert!(!p.covers_origin("https://a.com"));
        assert!(p.covers_origin("https://b.com"));
    }

    #[test]
    fn unknown_data_type_is_an_error() {
        assert!(parse("browsingData.remove", &[json!({}), json!({ "bogus": true })], None).is_err());
    }

    #[test]
    fn method_names_map_to_types() {
        assert_eq!(type_of_method("browsingData.removeIndexedDB"), Some("indexedDB"));
        assert_eq!(type_of_method("browsingData.removeWebSQL"), Some("webSQL"));
        assert_eq!(type_of_method("browsingData.removeCache"), Some("cache"));
        assert_eq!(type_of_method("browsingData.remove"), None);
    }

    #[test]
    fn settings_shape() {
        let s = settings();
        assert_eq!(s["dataToRemove"]["cookies"], json!(true));
        assert_eq!(s["dataToRemove"]["localStorage"], json!(false));
        assert_eq!(s["dataRemovalPermitted"]["history"], json!(true));
        assert_eq!(s["options"]["originTypes"]["unprotectedWeb"], json!(true));
    }

    #[test]
    fn plan_round_trips() {
        let p = Plan { since: 3.0, origins: Some(vec!["https://a.com".into()]), exclude_origins: None, types: vec!["cookies".into()] };
        assert_eq!(Plan::from_json(&p.to_json()), p);
    }
}
