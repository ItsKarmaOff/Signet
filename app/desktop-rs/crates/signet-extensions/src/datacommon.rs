//! Small helpers shared by the data namespaces (cookies, history, bookmarks, sessions, ...): argument access and the
//! error text Chrome gives for a badly formed call.

use crate::common::{ApiError, ApiResult};
use serde_json::Value;

/// `Error in invocation of ns.method(sig): Error at parameter 'name': message`
pub fn invocation_error(method: &str, signature: &str, param: &str, message: &str) -> ApiError {
    ApiError::new(format!("Error in invocation of {method}({signature}): Error at parameter '{param}': {message}"))
}

/// The argument at `index` must be an object.
pub fn object_arg<'a>(args: &'a [Value], index: usize, method: &str, signature: &str, param: &str) -> ApiResult<&'a serde_json::Map<String, Value>> {
    match args.get(index) {
        Some(Value::Object(m)) => Ok(m),
        Some(Value::Null) | None => Err(invocation_error(method, signature, param, "Parameter is required (was undefined).")),
        Some(_) => Err(invocation_error(method, signature, param, "Invalid type: expected object.")),
    }
}

/// Optional string property; a wrong type is an error naming the property.
pub fn opt_str(o: &serde_json::Map<String, Value>, key: &str, method: &str, signature: &str, param: &str) -> ApiResult<Option<String>> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invocation_error(method, signature, param, &format!("Property '{key}': Invalid type: expected string."))),
    }
}

pub fn req_str(o: &serde_json::Map<String, Value>, key: &str, method: &str, signature: &str, param: &str) -> ApiResult<String> {
    opt_str(o, key, method, signature, param)?.ok_or_else(|| invocation_error(method, signature, param, &format!("Missing required property '{key}'.")))
}

pub fn opt_bool(o: &serde_json::Map<String, Value>, key: &str, method: &str, signature: &str, param: &str) -> ApiResult<Option<bool>> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(invocation_error(method, signature, param, &format!("Property '{key}': Invalid type: expected boolean."))),
    }
}

pub fn opt_f64(o: &serde_json::Map<String, Value>, key: &str, method: &str, signature: &str, param: &str) -> ApiResult<Option<f64>> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(_) => Err(invocation_error(method, signature, param, &format!("Property '{key}': Invalid type: expected number."))),
    }
}

/// Registrable-ish host of a URL, lowercase.
pub fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
}

/// URLs the history and bookmarks APIs accept: anything that parses with a scheme.
pub fn valid_url(url: &str) -> bool {
    url::Url::parse(url).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn invocation_errors_name_the_parameter() {
        let args = [json!(5)];
        let e = object_arg(&args, 0, "history.search", "object query, function callback", "query").unwrap_err();
        assert_eq!(e.0, "Error in invocation of history.search(object query, function callback): Error at parameter 'query': Invalid type: expected object.");
    }

    #[test]
    fn missing_property_is_reported() {
        let o = json!({}).as_object().cloned().unwrap_or_default();
        let e = req_str(&o, "url", "m", "s", "details").unwrap_err();
        assert!(e.0.ends_with("Missing required property 'url'."));
    }
}
