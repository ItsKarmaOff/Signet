//! `chrome.storage.managed`: the policy an administrator set for an extension, checked against the extension's
//! `storage.managed_schema`.
//!
//! Chrome reads enterprise policy from the OS (registry, plist, `/etc/.../policies/managed/*.json`). Signet reads the JSON
//! policy files of those folders (the `3rdparty.extensions.<id>` branch, the same file format as Chrome's) plus its own
//! `<data>/policies/managed`. With no policy the area is an empty object. The schema is the policy schema subset Chrome
//! accepts: `type`, `properties`, `items`, `additionalProperties`, `enum`, `minimum`, `maximum`, `$ref` with `definitions`.

use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// Where policy files are looked for, most specific last (later files win).
pub fn policy_dirs(data_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if cfg!(target_os = "linux") {
        dirs.push(PathBuf::from("/etc/opt/chrome/policies/managed"));
        dirs.push(PathBuf::from("/etc/chromium/policies/managed"));
    }
    dirs.push(data_dir.join("policies").join("managed"));
    dirs
}

/// The policy of `ext`: the merged `3rdparty.extensions.<id>` objects of every `*.json` file of `dirs` (sorted by name).
pub fn read_policy(dirs: &[PathBuf], ext: &str) -> Map<String, Value> {
    let mut out = Map::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
        files.sort();
        for file in files {
            let Some(doc) = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
            if let Some(map) = doc.pointer(&format!("/3rdparty/extensions/{ext}")).and_then(|v| v.as_object()) {
                for (k, v) in map {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
    }
    out
}

const TYPES: [&str; 7] = ["object", "array", "string", "integer", "number", "boolean", "null"];

/// Checks a schema the way Chrome does when it loads the extension: a top level object with `properties`, known types.
pub fn validate_schema(schema: &Value) -> Result<(), String> {
    let Some(root) = schema.as_object() else { return Err("Schema is not an object.".into()) };
    if root.get("type").and_then(|t| t.as_str()) != Some("object") {
        return Err("The top level of the schema must have \"type\": \"object\".".into());
    }
    if !root.get("properties").is_some_and(|p| p.is_object()) {
        return Err("The top level of the schema must have a \"properties\" dictionary.".into());
    }
    check_node(schema, schema, "#", 0)
}

fn check_node(root: &Value, node: &Value, path: &str, depth: usize) -> Result<(), String> {
    if depth > 32 {
        return Err(format!("{path}: schema nested too deeply."));
    }
    let Some(obj) = node.as_object() else { return Err(format!("{path}: schema is not an object.")) };
    if let Some(r) = obj.get("$ref") {
        let target = r.as_str().and_then(|r| r.strip_prefix("#/definitions/")).and_then(|n| root.get("definitions")?.get(n));
        return if target.is_some() { Ok(()) } else { Err(format!("{path}: unresolved $ref.")) };
    }
    match obj.get("type").and_then(|t| t.as_str()) {
        Some(t) if TYPES.contains(&t) => {}
        _ => return Err(format!("{path}: missing or unknown \"type\".")),
    }
    if let Some(props) = obj.get("properties") {
        let Some(props) = props.as_object() else { return Err(format!("{path}: \"properties\" must be an object.")) };
        for (k, v) in props {
            check_node(root, v, &format!("{path}/{k}"), depth + 1)?;
        }
    }
    if let Some(items) = obj.get("items") {
        check_node(root, items, &format!("{path}/items"), depth + 1)?;
    }
    if let Some(a) = obj.get("additionalProperties").filter(|a| a.is_object()) {
        check_node(root, a, &format!("{path}/additionalProperties"), depth + 1)?;
    }
    if let Some(defs) = obj.get("definitions").and_then(|d| d.as_object()) {
        for (k, v) in defs {
            check_node(root, v, &format!("{path}/definitions/{k}"), depth + 1)?;
        }
    }
    Ok(())
}

fn resolve<'a>(root: &'a Value, node: &'a Value) -> &'a Value {
    node.get("$ref").and_then(|r| r.as_str()).and_then(|r| r.strip_prefix("#/definitions/")).and_then(|n| root.get("definitions")?.get(n)).unwrap_or(node)
}

/// Keeps what the schema accepts. Invalid values are dropped and described in `errors` (Chrome ignores them too).
pub fn sanitize(schema: &Value, value: &Value, errors: &mut Vec<String>) -> Option<Value> {
    clean(schema, schema, value, "", errors, 0)
}

fn clean(root: &Value, node: &Value, value: &Value, path: &str, errors: &mut Vec<String>, depth: usize) -> Option<Value> {
    let node = resolve(root, node);
    let fail = |errors: &mut Vec<String>, why: &str| {
        errors.push(format!("{}: {why}", if path.is_empty() { "/" } else { path }));
        None
    };
    if depth > 32 {
        return fail(errors, "nested too deeply");
    }
    let ty = node.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let ok_type = match ty {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some() || value.as_f64().is_some_and(|f| f.fract() == 0.0 && f.is_finite()),
        "number" => value.is_number(),
        _ => false,
    };
    if !ok_type {
        return fail(errors, &format!("expected {ty}"));
    }
    if let Some(list) = node.get("enum").and_then(|e| e.as_array()) {
        if !list.contains(value) {
            return fail(errors, "not one of the allowed values");
        }
    }
    if let Some(n) = value.as_f64() {
        if node.get("minimum").and_then(|m| m.as_f64()).is_some_and(|m| n < m) {
            return fail(errors, "below the minimum");
        }
        if node.get("maximum").and_then(|m| m.as_f64()).is_some_and(|m| n > m) {
            return fail(errors, "above the maximum");
        }
    }
    match value {
        Value::Object(map) => {
            let props = node.get("properties").and_then(|p| p.as_object());
            let extra = node.get("additionalProperties").filter(|a| a.is_object());
            let mut out = Map::new();
            for (k, v) in map {
                let sub = props.and_then(|p| p.get(k)).or(extra);
                match sub {
                    Some(s) => {
                        if let Some(c) = clean(root, s, v, &format!("{path}/{k}"), errors, depth + 1) {
                            out.insert(k.clone(), c);
                        }
                    }
                    None => errors.push(format!("{path}/{k}: unknown property")),
                }
            }
            Some(Value::Object(out))
        }
        Value::Array(list) => {
            let Some(items) = node.get("items") else { return Some(value.clone()) };
            Some(Value::Array(list.iter().enumerate().filter_map(|(i, v)| clean(root, items, v, &format!("{path}/{i}"), errors, depth + 1)).collect()))
        }
        other => Some(other.clone()),
    }
}

/// The managed values of `ext`: the policy, sanitized with the schema of its manifest (`storage.managed_schema`, a file of
/// the extension). Without a schema file nothing is accepted, like Chrome (the area stays empty). Returns the values and
/// what was dropped or wrong.
pub fn load(dirs: &[PathBuf], ext: &str, ext_dir: &Path, manifest: &Value) -> (Map<String, Value>, Vec<String>) {
    let Some(rel) = manifest.pointer("/storage/managed_schema").and_then(|s| s.as_str()) else { return (Map::new(), vec![]) };
    let mut notes = Vec::new();
    let schema = crate::urlmatch::extension_file_path(ext_dir, ext, rel).and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let Some(schema) = schema else { return (Map::new(), vec![format!("storage.managed_schema \"{rel}\" cannot be read")]) };
    if let Err(e) = validate_schema(&schema) {
        return (Map::new(), vec![format!("storage.managed_schema is invalid: {e}")]);
    }
    let policy = read_policy(dirs, ext);
    if policy.is_empty() {
        return (policy, notes);
    }
    let cleaned = sanitize(&schema, &Value::Object(policy), &mut notes);
    (cleaned.and_then(|v| v.as_object().cloned()).unwrap_or_default(), notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string" },
                "retries": { "type": "integer", "minimum": 0, "maximum": 5 },
                "mode": { "type": "string", "enum": ["a", "b"] },
                "tags": { "type": "array", "items": { "type": "string" } },
                "nested": { "$ref": "#/definitions/n" }
            },
            "definitions": { "n": { "type": "object", "properties": { "on": { "type": "boolean" } } } }
        })
    }

    #[test]
    fn a_schema_needs_an_object_with_properties_and_known_types() {
        assert!(validate_schema(&schema()).is_ok());
        assert!(validate_schema(&json!({ "type": "array" })).is_err());
        assert!(validate_schema(&json!({ "type": "object" })).is_err());
        assert!(validate_schema(&json!({ "type": "object", "properties": { "a": { "type": "nope" } } })).is_err());
        assert!(validate_schema(&json!({ "type": "object", "properties": { "a": { "$ref": "#/definitions/missing" } } })).is_err());
    }

    #[test]
    fn invalid_values_are_dropped_and_reported() {
        let mut errors = vec![];
        let v = json!({ "url": "https://x", "retries": 9, "mode": "c", "tags": ["x", 1], "nested": { "on": true, "extra": 1 }, "unknown": 1 });
        let out = sanitize(&schema(), &v, &mut errors).unwrap();
        assert_eq!(out, json!({ "url": "https://x", "tags": ["x"], "nested": { "on": true } }));
        assert_eq!(errors.len(), 5, "{errors:?}");
    }

    #[test]
    fn policy_is_read_from_the_third_party_branch_and_later_files_win() {
        let d = tempfile::tempdir().unwrap();
        let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        std::fs::write(d.path().join("a.json"), json!({ "3rdparty": { "extensions": { id: { "url": "one", "mode": "a" } } } }).to_string()).unwrap();
        std::fs::write(d.path().join("b.json"), json!({ "3rdparty": { "extensions": { id: { "url": "two" } } } }).to_string()).unwrap();
        std::fs::write(d.path().join("c.json"), "not json").unwrap();
        let p = read_policy(&[d.path().to_path_buf(), d.path().join("missing")], id);
        assert_eq!(Value::Object(p), json!({ "url": "two", "mode": "a" }));
        assert!(read_policy(&[d.path().to_path_buf()], "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").is_empty());
    }

    #[test]
    fn load_needs_the_schema_and_checks_the_policy_against_it() {
        let data = tempfile::tempdir().unwrap();
        let ext_dir = tempfile::tempdir().unwrap();
        let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let pol = data.path().join("policies").join("managed");
        std::fs::create_dir_all(&pol).unwrap();
        std::fs::write(pol.join("p.json"), json!({ "3rdparty": { "extensions": { id: { "url": "u", "bad": 1 } } } }).to_string()).unwrap();
        let dirs = policy_dirs(data.path());
        // No schema in the manifest: nothing.
        assert!(load(&dirs, id, ext_dir.path(), &json!({})).0.is_empty());
        // A schema that is missing or broken: nothing, with a note.
        let m = json!({ "storage": { "managed_schema": "schema.json" } });
        let (v, notes) = load(&dirs, id, ext_dir.path(), &m);
        assert!(v.is_empty() && notes.len() == 1);
        std::fs::write(ext_dir.path().join("schema.json"), schema().to_string()).unwrap();
        let (v, notes) = load(&dirs, id, ext_dir.path(), &m);
        assert_eq!(Value::Object(v), json!({ "url": "u" }));
        assert_eq!(notes.len(), 1);
    }
}
