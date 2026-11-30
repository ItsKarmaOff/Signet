//! `chrome.downloads`: the list of downloads as extensions see it, `search`, the calls and the events.
//!
//! The browser reports downloads it starts (`created`, `progress`) and the host turns them into `onCreated`, `onChanged`
//! and `onErased`. Calls that need the browser (start, pause, show...) come out as [`DownloadAction`]s.

use crate::common::{ApiError, ApiResult, Emitter, JsonStore};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

pub const SUGGEST_METHOD: &str = "downloads.__suggest";
pub const FILENAME_LISTENER_METHOD: &str = "downloads.__filenameListener";
/// How long a download waits for `onDeterminingFilename` listeners.
pub const DETERMINING_TIMEOUT_MS: u64 = 10_000;
const MAX_ITEMS: usize = 1000;

pub const ERR_INVALID_URL: &str = "Invalid URL";
pub const ERR_INVALID_FILENAME: &str = "Invalid filename";
pub const ERR_INVALID_ID: &str = "Invalid downloadId";
pub const ERR_NOT_IN_PROGRESS: &str = "Download must be in progress";
pub const ERR_NOT_COMPLETE: &str = "Download must be complete";
pub const ERR_NOT_DANGEROUS: &str = "Download must be dangerous";
pub const ERR_NOT_RESUMABLE: &str = "DownloadItem.canResume must be true";
pub const ERR_ALREADY_DELETED: &str = "Download file already deleted";
pub const ERR_OPEN_PERMISSION: &str = "The \"downloads.open\" permission is required";
pub const ERR_SHELF_PERMISSION: &str = "downloads.setShelfEnabled requires the \"downloads.shelf\" permission";
pub const ERR_UI_PERMISSION: &str = "downloads.setUiOptions requires the \"downloads.ui\" permission";
pub const ERR_TOO_MANY_LISTENERS: &str = "Each extension may have at most one onDeterminingFilename listener between all of its renderer execution contexts.";

/// A request to the browser.
#[derive(Debug, Clone, PartialEq)]
pub enum DownloadAction {
    Start { id: i64, url: String, filename: Option<String>, conflict: String, save_as: bool, method: String, headers: Vec<(String, String)>, body: Option<String> },
    Pause { engine_id: u32 },
    Resume { engine_id: u32 },
    Cancel { engine_id: u32 },
    Show { path: String },
    Open { path: String },
    ShowDefaultFolder,
    UiOptions { enabled: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: i64,
    pub engine_id: Option<u32>,
    pub url: String,
    pub final_url: String,
    pub referrer: String,
    pub filename: String,
    pub incognito: bool,
    pub mime: String,
    pub start_time: String,
    pub end_time: Option<String>,
    pub state: String,
    pub paused: bool,
    pub can_resume: bool,
    pub error: Option<String>,
    pub bytes_received: i64,
    pub total_bytes: i64,
    pub file_size: i64,
    pub exists: bool,
    pub by_ext: Option<(String, String)>,
}

/// ISO 8601 UTC time of `ms` since the epoch (`2024-05-01T10:00:00.000Z`).
pub fn iso(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem % 3600 / 60, rem % 60, ms % 1000)
}

impl Item {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "id": self.id, "url": self.url, "finalUrl": self.final_url, "referrer": self.referrer, "filename": self.filename,
            "incognito": self.incognito, "danger": "safe", "mime": self.mime, "startTime": self.start_time, "state": self.state,
            "paused": self.paused, "canResume": self.can_resume, "bytesReceived": self.bytes_received, "totalBytes": self.total_bytes,
            "fileSize": self.file_size, "exists": self.exists,
        });
        if let Some(e) = &self.end_time {
            v["endTime"] = json!(e);
        }
        if let Some(e) = &self.error {
            v["error"] = json!(e);
        }
        if let Some((id, name)) = &self.by_ext {
            v["byExtensionId"] = json!(id);
            v["byExtensionName"] = json!(name);
        }
        v
    }

    fn from_json(v: &Value) -> Option<Item> {
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let n = |k: &str| v.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
        Some(Item {
            id: v.get("id")?.as_i64()?, engine_id: None, url: s("url"), final_url: s("finalUrl"), referrer: s("referrer"), filename: s("filename"),
            incognito: false, mime: s("mime"), start_time: s("startTime"), end_time: v.get("endTime").and_then(|x| x.as_str()).map(String::from),
            // A download that was running when the app quit cannot be resumed.
            state: if s("state") == "in_progress" { "interrupted".into() } else { s("state") }, paused: false, can_resume: false,
            error: v.get("error").and_then(|x| x.as_str()).map(String::from).or_else(|| (s("state") == "in_progress").then(|| "USER_CANCELED".into())),
            bytes_received: n("bytesReceived"), total_bytes: n("totalBytes"), file_size: n("fileSize"), exists: v.get("exists").and_then(|x| x.as_bool()).unwrap_or(false),
            by_ext: v.get("byExtensionId").and_then(|x| x.as_str()).map(|i| (i.to_string(), s("byExtensionName"))),
        })
    }
}

/// A download waiting for `onDeterminingFilename` answers.
struct Determining {
    engine_id: u32,
    expected: HashSet<String>,
    suggestions: Vec<(u32, String, String)>,
    deadline: u64,
    default_name: String,
}

/// The answer for a download that waited for listeners: the name relative to the downloads folder (None: keep CEF's).
#[derive(Debug, Clone, PartialEq)]
pub struct FilenameDecision {
    pub engine_id: u32,
    pub filename: Option<String>,
    pub conflict: String,
}

pub struct Downloads {
    emitter: Arc<dyn Emitter>,
    store: JsonStore,
    items: BTreeMap<i64, Item>,
    next_id: i64,
    /// Extension id to its `onDeterminingFilename` listener context.
    determiners: HashMap<String, String>,
    determining: HashMap<i64, Determining>,
    /// Calls to `download()` the browser has not reported yet: (url, item id).
    started: Vec<(String, i64)>,
    shelf_off: HashSet<String>,
    ui_off: HashSet<String>,
    speeds: HashMap<i64, i64>,
}

impl Downloads {
    pub fn new(emitter: Arc<dyn Emitter>, path: PathBuf) -> Self {
        let store = JsonStore::new(path);
        let mut items = BTreeMap::new();
        let mut next_id = 0;
        if let Some(Value::Object(o)) = store.read() {
            next_id = o.get("next").and_then(|n| n.as_i64()).unwrap_or(0);
            for it in o.get("items").and_then(|i| i.as_array()).into_iter().flatten().filter_map(Item::from_json) {
                next_id = next_id.max(it.id + 1);
                items.insert(it.id, it);
            }
        }
        Downloads { emitter, store, items, next_id, determiners: HashMap::new(), determining: HashMap::new(), started: vec![], shelf_off: HashSet::new(), ui_off: HashSet::new(), speeds: HashMap::new() }
    }

    fn save(&mut self) {
        self.store.request();
    }

    /// Writes the history when something changed.
    pub fn flush(&mut self) {
        let items: Vec<Value> = self.items.values().map(Item::to_json).collect();
        let v = json!({ "next": self.next_id, "items": items });
        self.store.flush(&v);
    }

    fn holders(&self) -> Vec<String> {
        self.emitter.extensions_with("downloads")
    }

    fn emit_all(&self, name: &str, args: Vec<Value>) {
        for id in self.holders() {
            self.emitter.emit(&id, name, args.clone(), false, false);
        }
    }

    pub fn get(&self, id: i64) -> Option<&Item> {
        self.items.get(&id)
    }

    pub fn item_by_engine(&self, engine: u32) -> Option<&Item> {
        self.items.values().find(|i| i.engine_id == Some(engine))
    }

    // ------------------------------------------------------------ browser reports

    /// The browser starts a download (any origin). Returns the item id; `Wait` when listeners must name the file.
    pub fn created(&mut self, engine_id: u32, url: &str, suggested: &str, mime: &str, total: i64, referrer: &str, now: u64, incognito: bool) -> (i64, Vec<String>) {
        let by_ext = self.started.iter().position(|(u, _)| u == url).map(|i| self.started.remove(i).1);
        let id = by_ext.filter(|i| self.items.contains_key(i)).unwrap_or_else(|| {
            let id = self.next_id;
            self.next_id += 1;
            id
        });
        let prior = self.items.remove(&id);
        let item = Item {
            id, engine_id: Some(engine_id), url: url.into(), final_url: url.into(), referrer: referrer.into(), filename: suggested.into(), incognito,
            mime: mime.into(), start_time: iso(now), end_time: None, state: "in_progress".into(), paused: false, can_resume: false, error: None,
            bytes_received: 0, total_bytes: total.max(-1), file_size: total.max(0), exists: false, by_ext: prior.and_then(|p| p.by_ext),
        };
        self.items.insert(id, item.clone());
        while self.items.len() > MAX_ITEMS {
            let first = self.items.keys().next().copied();
            if let Some(k) = first {
                self.items.remove(&k);
            }
        }
        self.save();
        self.emit_all("downloads.onCreated", vec![item.to_json()]);
        let listeners: Vec<String> = self.determiners.keys().filter(|e| self.holders().contains(e)).cloned().collect();
        if !listeners.is_empty() {
            let mut expected = HashSet::new();
            for ext in &listeners {
                expected.insert(ext.clone());
                self.emitter.emit(ext, "downloads.onDeterminingFilename", vec![json!(id), item.to_json()], false, false);
            }
            self.determining.insert(id, Determining { engine_id, expected, suggestions: vec![], deadline: now + DETERMINING_TIMEOUT_MS, default_name: suggested.into() });
        }
        (id, listeners)
    }

    pub fn is_determining(&self, id: i64) -> bool {
        self.determining.contains_key(&id)
    }

    /// Progress of a download: updates the item and raises `onChanged` with the fields that differ.
    #[allow(clippy::too_many_arguments)]
    pub fn progress(&mut self, engine_id: u32, state: &str, path: &str, received: i64, total: i64, paused: bool, speed_bps: i64, error: Option<&str>, now: u64) {
        let Some(id) = self.item_by_engine(engine_id).map(|i| i.id) else { return };
        let Some(item) = self.items.get_mut(&id) else { return };
        let before = item.clone();
        item.state = state.into();
        if !path.is_empty() {
            item.filename = path.into();
        }
        item.bytes_received = received;
        if total >= 0 {
            item.total_bytes = total;
        }
        item.paused = paused && state == "in_progress";
        item.can_resume = state == "in_progress" && paused || state == "interrupted" && error != Some("USER_CANCELED");
        item.error = error.map(String::from);
        if state != "in_progress" {
            item.end_time = Some(iso(now));
            item.file_size = if state == "complete" { received.max(0) } else { item.file_size };
            item.exists = state == "complete" && !item.filename.is_empty();
        } else {
            item.file_size = item.total_bytes.max(received).max(0);
        }
        let after = item.clone();
        self.speeds.insert(id, speed_bps);
        self.delta(&before, &after);
        self.save();
    }

    fn delta(&self, a: &Item, b: &Item) {
        let mut d = Map::new();
        d.insert("id".into(), json!(b.id));
        let mut put = |k: &str, old: Value, new: Value| {
            if old != new {
                let mut m = Map::new();
                if !old.is_null() {
                    m.insert("previous".into(), old);
                }
                if !new.is_null() {
                    m.insert("current".into(), new);
                }
                d.insert(k.into(), Value::Object(m));
            }
        };
        put("url", json!(a.url), json!(b.url));
        put("finalUrl", json!(a.final_url), json!(b.final_url));
        put("filename", json!(a.filename), json!(b.filename));
        put("mime", json!(a.mime), json!(b.mime));
        put("state", json!(a.state), json!(b.state));
        put("paused", json!(a.paused), json!(b.paused));
        put("canResume", json!(a.can_resume), json!(b.can_resume));
        put("error", json!(a.error), json!(b.error));
        put("totalBytes", json!(a.total_bytes), json!(b.total_bytes));
        put("fileSize", json!(a.file_size), json!(b.file_size));
        put("exists", json!(a.exists), json!(b.exists));
        put("endTime", json!(a.end_time), json!(b.end_time));
        if d.len() > 1 {
            self.emit_all("downloads.onChanged", vec![Value::Object(d)]);
        }
    }

    // ------------------------------------------------------------ onDeterminingFilename

    pub fn set_determiner(&mut self, ext: &str, ctx: &str, count: usize) -> ApiResult<()> {
        if count > 1 {
            return Err(ApiError::new(ERR_TOO_MANY_LISTENERS));
        }
        if count == 0 {
            if self.determiners.get(ext).is_some_and(|c| c == ctx) {
                self.determiners.remove(ext);
            }
        } else {
            self.determiners.insert(ext.into(), ctx.into());
        }
        Ok(())
    }

    pub fn context_gone(&mut self, ctx: &str) -> Vec<FilenameDecision> {
        let exts: Vec<String> = self.determiners.iter().filter(|(_, c)| c.as_str() == ctx).map(|(e, _)| e.clone()).collect();
        let mut out = vec![];
        for e in exts {
            self.determiners.remove(&e);
            let ids: Vec<i64> = self.determining.iter().filter(|(_, d)| d.expected.contains(&e)).map(|(i, _)| *i).collect();
            for id in ids {
                if let Some(d) = self.determining.get_mut(&id) {
                    d.expected.remove(&e);
                }
                out.extend(self.settle(id, false));
            }
        }
        out
    }

    /// `suggest({ filename, conflictAction })`, or a bare answer (`None`) to keep the name.
    pub fn suggest(&mut self, ext: &str, rank: u32, id: i64, suggestion: &Value) -> ApiResult<Option<FilenameDecision>> {
        let Some(d) = self.determining.get_mut(&id) else { return Err(ApiError::new(format!("Download ID {id} is not in progress or has already been determined"))) };
        if !d.expected.remove(ext) {
            return Ok(None);
        }
        if let Some(name) = suggestion.get("filename").and_then(|f| f.as_str()) {
            if !valid_relative_name(name) {
                return Err(ApiError::new(ERR_INVALID_FILENAME));
            }
            let conflict = suggestion.get("conflictAction").and_then(|c| c.as_str()).unwrap_or("uniquify").to_string();
            d.suggestions.push((rank, name.to_string(), conflict));
        }
        Ok(self.settle(id, false))
    }

    fn settle(&mut self, id: i64, force: bool) -> Option<FilenameDecision> {
        let d = self.determining.get(&id)?;
        if !d.expected.is_empty() && !force {
            return None;
        }
        let d = self.determining.remove(&id)?;
        let best = d.suggestions.into_iter().max_by_key(|s| s.0);
        let _ = d.default_name;
        Some(match best {
            Some((_, name, conflict)) => FilenameDecision { engine_id: d.engine_id, filename: Some(name), conflict },
            None => FilenameDecision { engine_id: d.engine_id, filename: None, conflict: "uniquify".into() },
        })
    }

    /// Listeners that did not answer in time stop holding the download.
    pub fn tick(&mut self, now: u64) -> Vec<FilenameDecision> {
        let late: Vec<i64> = self.determining.iter().filter(|(_, d)| d.deadline <= now).map(|(i, _)| *i).collect();
        late.into_iter().filter_map(|id| self.settle(id, true)).collect()
    }

    // ------------------------------------------------------------ calls

    pub fn flag(&mut self, ext: &str, kind: &str, enabled: bool) -> Vec<DownloadAction> {
        let set = if kind == "shelf" { &mut self.shelf_off } else { &mut self.ui_off };
        if enabled { set.remove(ext) } else { set.insert(ext.into()) };
        if kind == "ui" { vec![DownloadAction::UiOptions { enabled: self.ui_off.is_empty() }] } else { vec![] }
    }

    pub fn download(&mut self, ext: &str, ext_name: &str, o: &Value, now: u64) -> ApiResult<(i64, DownloadAction)> {
        let url = o.get("url").and_then(|u| u.as_str()).unwrap_or("");
        let parsed = url::Url::parse(url).map_err(|_| ApiError::new(ERR_INVALID_URL))?;
        if !["http", "https", "file", "ftp", "data", "blob", "filesystem"].contains(&parsed.scheme()) {
            return Err(ApiError::new(ERR_INVALID_URL));
        }
        let filename = match o.get("filename").and_then(|f| f.as_str()) {
            Some(f) if valid_relative_name(f) => Some(f.to_string()),
            Some(_) => return Err(ApiError::new(ERR_INVALID_FILENAME)),
            None => None,
        };
        let method = o.get("method").and_then(|m| m.as_str()).unwrap_or("GET").to_string();
        if method != "GET" && method != "POST" {
            return Err(ApiError::new("Invalid value for argument 1. Property 'method': Value must be one of: [GET, POST]."));
        }
        let mut headers = vec![];
        for h in o.get("headers").and_then(|h| h.as_array()).into_iter().flatten() {
            let name = h.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let value = h.get("value").and_then(|n| n.as_str()).unwrap_or("");
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_graphic() && b != b':') {
                return Err(ApiError::new("Invalid request header name"));
            }
            if is_unsafe_download_header(name) {
                return Err(ApiError::new("Unsafe request header name"));
            }
            if value.contains(['\r', '\n', '\0']) {
                return Err(ApiError::new("Invalid request header value"));
            }
            headers.push((name.to_string(), value.to_string()));
        }
        let conflict = o.get("conflictAction").and_then(|c| c.as_str()).unwrap_or("uniquify").to_string();
        if !["uniquify", "overwrite", "prompt"].contains(&conflict.as_str()) {
            return Err(ApiError::new("Invalid value for argument 1. Property 'conflictAction': Value must be one of: [uniquify, overwrite, prompt]."));
        }
        let id = self.next_id;
        self.next_id += 1;
        let item = Item {
            id, engine_id: None, url: url.into(), final_url: url.into(), referrer: String::new(), filename: filename.clone().unwrap_or_default(), incognito: false,
            mime: String::new(), start_time: iso(now), end_time: None, state: "in_progress".into(), paused: false, can_resume: false, error: None,
            bytes_received: 0, total_bytes: -1, file_size: 0, exists: false, by_ext: Some((ext.into(), ext_name.into())),
        };
        self.items.insert(id, item);
        self.started.push((url.to_string(), id));
        Ok((id, DownloadAction::Start {
            id, url: url.into(), filename, conflict, save_as: o.get("saveAs").and_then(|s| s.as_bool()).unwrap_or(false), method, headers,
            body: o.get("body").and_then(|b| b.as_str()).map(String::from),
        }))
    }

    /// The browser could not start a download the extension asked for.
    pub fn start_failed(&mut self, id: i64, error: &str, now: u64) {
        self.started.retain(|(_, i)| *i != id);
        if let Some(it) = self.items.get_mut(&id) {
            let before = it.clone();
            it.state = "interrupted".into();
            it.error = Some(error.into());
            it.end_time = Some(iso(now));
            let after = it.clone();
            self.emit_all("downloads.onCreated", vec![after.to_json()]);
            self.delta(&before, &after);
            self.save();
        }
    }

    pub fn search(&self, q: &Value) -> ApiResult<Vec<Value>> {
        let o = q.as_object().cloned().unwrap_or_default();
        let re = |k: &str| -> ApiResult<Option<Regex>> {
            match o.get(k).and_then(|v| v.as_str()) {
                Some(s) => Regex::new(s).map(Some).map_err(|_| ApiError::new("Invalid query filter")),
                None => Ok(None),
            }
        };
        let (filename_re, url_re, final_re) = (re("filenameRegex")?, re("urlRegex")?, re("finalUrlRegex")?);
        if let Some(s) = o.get("state").and_then(|s| s.as_str()) {
            if !["in_progress", "interrupted", "complete"].contains(&s) {
                return Err(ApiError::new("Invalid state"));
            }
        }
        if let Some(s) = o.get("danger").and_then(|s| s.as_str()) {
            if !["file", "url", "content", "uncommon", "host", "unwanted", "safe", "accepted", "allowlistedByPolicy", "asyncScanning", "asyncLocalPasswordScanning", "passwordProtected", "blockedTooLarge", "sensitiveContentWarning", "sensitiveContentBlock", "deepScannedFailed", "deepScannedSafe", "deepScannedOpenedDangerous", "promptForScanning", "promptForLocalPasswordScanning", "accountCompromise", "blockedScanFailed"].contains(&s) {
                return Err(ApiError::new("Invalid danger type"));
            }
        }
        let limit = match o.get("limit") {
            Some(v) => usize::try_from(v.as_i64().ok_or_else(|| ApiError::new("Invalid query limit"))?).map_err(|_| ApiError::new("Invalid query limit"))?,
            None => 1000,
        };
        let terms: Vec<String> = o.get("query").and_then(|q| q.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(|s| s.to_lowercase())).collect()).unwrap_or_default();
        let order: Vec<String> = o.get("orderBy").and_then(|q| q.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default();
        let fields = ["id", "url", "finalUrl", "filename", "danger", "mime", "startTime", "endTime", "state", "paused", "error", "bytesReceived", "totalBytes", "fileSize", "exists"];
        for f in &order {
            let name = f.strip_prefix('-').unwrap_or(f);
            if !fields.contains(&name) {
                return Err(ApiError::new("Invalid orderBy field"));
            }
        }
        let mut found: Vec<Value> = self
            .items
            .values()
            .map(|i| i.to_json())
            .filter(|j| {
                let s = |k: &str| j.get(k).and_then(|v| v.as_str()).unwrap_or("");
                let n = |k: &str| j.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
                let hay = format!("{} {}", s("filename").to_lowercase(), s("url").to_lowercase());
                for t in &terms {
                    let hit = match t.strip_prefix('-') {
                        Some(neg) => !hay.contains(neg),
                        None => hay.contains(t.as_str()),
                    };
                    if !hit {
                        return false;
                    }
                }
                for k in ["id", "bytesReceived", "totalBytes", "fileSize"] {
                    if o.get(k).and_then(|v| v.as_i64()).is_some_and(|w| w != n(k)) {
                        return false;
                    }
                }
                for k in ["url", "finalUrl", "filename", "danger", "mime", "startTime", "endTime", "state", "error"] {
                    if o.get(k).and_then(|v| v.as_str()).is_some_and(|w| w != s(k)) {
                        return false;
                    }
                }
                for k in ["paused", "exists"] {
                    if o.get(k).and_then(|v| v.as_bool()).is_some_and(|w| Some(w) != j.get(k).and_then(|v| v.as_bool())) {
                        return false;
                    }
                }
                let t = |k: &str| o.get(k).and_then(|v| v.as_str());
                if t("startedBefore").is_some_and(|w| s("startTime") >= w) || t("startedAfter").is_some_and(|w| s("startTime") <= w) {
                    return false;
                }
                let end = s("endTime");
                if t("endedBefore").is_some_and(|w| end.is_empty() || end >= w) || t("endedAfter").is_some_and(|w| end.is_empty() || end <= w) {
                    return false;
                }
                if o.get("totalBytesGreater").and_then(|v| v.as_i64()).is_some_and(|w| n("totalBytes") <= w) || o.get("totalBytesLess").and_then(|v| v.as_i64()).is_some_and(|w| n("totalBytes") >= w) {
                    return false;
                }
                filename_re.as_ref().is_none_or(|r| r.is_match(s("filename"))) && url_re.as_ref().is_none_or(|r| r.is_match(s("url"))) && final_re.as_ref().is_none_or(|r| r.is_match(s("finalUrl")))
            })
            .collect();
        let key_order = |a: &Value, b: &Value| {
            for f in &order {
                let (name, desc) = match f.strip_prefix('-') {
                    Some(n) => (n, true),
                    None => (f.as_str(), false),
                };
                let ord = cmp_json(a.get(name), b.get(name));
                let ord = if desc { ord.reverse() } else { ord };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        };
        found.sort_by(key_order);
        found.truncate(limit);
        Ok(found)
    }

    fn need(&self, id: &Value) -> ApiResult<&Item> {
        id.as_i64().and_then(|i| self.items.get(&i)).ok_or_else(|| ApiError::new(ERR_INVALID_ID))
    }

    pub fn pause(&mut self, id: &Value) -> ApiResult<Vec<DownloadAction>> {
        let it = self.need(id)?;
        let (state, engine, iid) = (it.state.clone(), it.engine_id, it.id);
        if state != "in_progress" {
            return Err(ApiError::new(ERR_NOT_IN_PROGRESS));
        }
        let before = self.items[&iid].clone();
        if let Some(it) = self.items.get_mut(&iid) {
            it.paused = true;
            it.can_resume = true;
        }
        let after = self.items[&iid].clone();
        self.delta(&before, &after);
        Ok(engine.map(|e| DownloadAction::Pause { engine_id: e }).into_iter().collect())
    }

    pub fn resume(&mut self, id: &Value) -> ApiResult<Vec<DownloadAction>> {
        let it = self.need(id)?;
        if !it.can_resume {
            return Err(ApiError::new(ERR_NOT_RESUMABLE));
        }
        let (engine, iid) = (it.engine_id, it.id);
        let before = self.items[&iid].clone();
        if let Some(it) = self.items.get_mut(&iid) {
            it.paused = false;
            it.can_resume = false;
        }
        let after = self.items[&iid].clone();
        self.delta(&before, &after);
        Ok(engine.map(|e| DownloadAction::Resume { engine_id: e }).into_iter().collect())
    }

    pub fn cancel(&mut self, id: &Value, now: u64) -> ApiResult<Vec<DownloadAction>> {
        let it = self.need(id)?;
        if it.state != "in_progress" {
            return Ok(vec![]);
        }
        let (engine, iid) = (it.engine_id, it.id);
        let before = self.items[&iid].clone();
        if let Some(it) = self.items.get_mut(&iid) {
            it.state = "interrupted".into();
            it.error = Some("USER_CANCELED".into());
            it.paused = false;
            it.can_resume = false;
            it.end_time = Some(iso(now));
        }
        let after = self.items[&iid].clone();
        self.delta(&before, &after);
        self.save();
        Ok(engine.map(|e| DownloadAction::Cancel { engine_id: e }).into_iter().collect())
    }

    pub fn erase(&mut self, q: &Value) -> ApiResult<Vec<i64>> {
        let ids: Vec<i64> = self.search(q)?.iter().filter_map(|j| j.get("id").and_then(|i| i.as_i64())).collect();
        for id in &ids {
            self.items.remove(id);
            self.emit_all("downloads.onErased", vec![json!(id)]);
        }
        self.save();
        Ok(ids)
    }

    pub fn remove_file(&mut self, id: &Value) -> ApiResult<()> {
        let it = self.need(id)?;
        if it.state != "complete" {
            return Err(ApiError::new(ERR_NOT_COMPLETE));
        }
        let (iid, path) = (it.id, it.filename.clone());
        if !it.exists || !std::path::Path::new(&path).exists() {
            return Err(ApiError::new(ERR_ALREADY_DELETED));
        }
        std::fs::remove_file(&path).map_err(|_| ApiError::new("Unable to remove file"))?;
        let before = self.items[&iid].clone();
        if let Some(it) = self.items.get_mut(&iid) {
            it.exists = false;
        }
        let after = self.items[&iid].clone();
        self.delta(&before, &after);
        self.save();
        Ok(())
    }

    pub fn path_of(&self, id: &Value) -> ApiResult<String> {
        let it = self.need(id)?;
        Ok(it.filename.clone())
    }

    pub fn accept_danger(&mut self, id: &Value) -> ApiResult<()> {
        self.need(id)?;
        Err(ApiError::new(ERR_NOT_DANGEROUS))
    }

    /// Items the browser should forget (no file on disk any more) are marked when `refresh` runs.
    pub fn refresh_exists(&mut self) {
        let ids: Vec<i64> = self.items.values().filter(|i| i.exists).map(|i| i.id).collect();
        for id in ids {
            let gone = self.items.get(&id).is_some_and(|i| !std::path::Path::new(&i.filename).exists());
            if gone {
                let before = self.items[&id].clone();
                if let Some(it) = self.items.get_mut(&id) {
                    it.exists = false;
                }
                let after = self.items[&id].clone();
                self.delta(&before, &after);
            }
        }
    }

    /// Estimated end time of an in-progress download (for `estimatedEndTime`), from the last speed report.
    pub fn estimated_end(&self, id: i64, now: u64) -> Option<String> {
        let it = self.items.get(&id)?;
        let speed = *self.speeds.get(&id)?;
        (it.state == "in_progress" && speed > 0 && it.total_bytes > it.bytes_received).then(|| iso(now + ((it.total_bytes - it.bytes_received) as u64 * 1000 / speed as u64)))
    }
}

fn cmp_json(a: Option<&Value>, b: Option<&Value>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64().partial_cmp(&y.as_f64()).unwrap_or(std::cmp::Ordering::Equal),
        (Some(Value::String(x)), Some(Value::String(y))) => x.cmp(y),
        (Some(Value::Bool(x)), Some(Value::Bool(y))) => x.cmp(y),
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        _ => std::cmp::Ordering::Equal,
    }
}

/// A path relative to the downloads folder: no root, no drive, no `..`, no empty parts, no control characters.
pub fn valid_relative_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with(['/', '\\']) || name.contains(':') || name.contains(['\0', '\r', '\n']) {
        return false;
    }
    !name.split(['/', '\\']).any(|p| p.is_empty() || p == ".." || p == ".")
}

fn is_unsafe_download_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("proxy-")
        || n.starts_with("sec-")
        || matches!(
            n.as_str(),
            "accept-charset" | "accept-encoding" | "access-control-request-headers" | "access-control-request-method" | "connection"
                | "content-length" | "cookie" | "cookie2" | "date" | "dnt" | "expect" | "host" | "keep-alive" | "origin" | "referer"
                | "te" | "trailer" | "transfer-encoding" | "upgrade" | "via"
        )
}

/// `getFileIcon`: a generic document icon of `size` (16 or 32) as a PNG data URL.
pub fn file_icon(size: u32) -> String {
    use base64::Engine as _;
    let mut px = vec![0u8; (size * size * 4) as usize];
    let (l, r, t, b) = (size / 6, size - size / 6, size / 12, size - size / 12);
    let fold = size / 3;
    for y in 0..size {
        for x in 0..size {
            let inside = x >= l && x < r && y >= t && y < b && !(x + fold >= r && y < t + fold && (x + fold - r) > (t + fold - y - 1).min(fold));
            let edge = inside && (x == l || x + 1 == r || y == t || y + 1 == b);
            let i = ((y * size + x) * 4) as usize;
            let c: [u8; 4] = if edge { [0x80, 0x86, 0x8e, 0xff] } else if inside { [0xf4, 0xf5, 0xf7, 0xff] } else { [0, 0, 0, 0] };
            px[i..i + 4].copy_from_slice(&c);
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, size, size);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        if let Ok(mut w) = enc.write_header() {
            let _ = w.write_image_data(&px);
        }
    }
    format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Outbox;

    fn setup() -> (Downloads, Arc<Outbox>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let out = Arc::new(Outbox::new());
        out.set_holders("downloads", vec!["e".into()]);
        (Downloads::new(out.clone(), dir.path().join("d.json")), out, dir)
    }
    const NOW: u64 = 1_700_000_000_000;

    #[test]
    fn iso_time_is_utc() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(NOW), "2023-11-14T22:13:20.000Z");
    }

    #[test]
    fn filenames_must_be_relative_and_clean() {
        for ok in ["a.txt", "dir/a.txt", "a/b/c.bin"] {
            assert!(valid_relative_name(ok), "{ok}");
        }
        for bad in ["", "/a", "..", "a/../b", "C:\\a", "a//b", "\\a", "a\0"] {
            assert!(!valid_relative_name(bad), "{bad}");
        }
    }

    #[test]
    fn download_validates_options() {
        let (mut d, _, _t) = setup();
        let bad = |d: &mut Downloads, v: Value| d.download("e", "E", &v, NOW).unwrap_err().0;
        assert_eq!(bad(&mut d, json!({ "url": "nope" })), ERR_INVALID_URL);
        assert_eq!(bad(&mut d, json!({ "url": "javascript:alert(1)" })), ERR_INVALID_URL);
        assert_eq!(bad(&mut d, json!({ "url": "https://a.test/f", "filename": "../x" })), ERR_INVALID_FILENAME);
        assert_eq!(bad(&mut d, json!({ "url": "https://a.test/f", "headers": [{ "name": "Cookie", "value": "a" }] })), "Unsafe request header name");
        assert_eq!(bad(&mut d, json!({ "url": "https://a.test/f", "headers": [{ "name": "X-A", "value": "a\nb" }] })), "Invalid request header value");
        let (id, a) = d.download("e", "E", &json!({ "url": "https://a.test/f", "filename": "x/f.bin", "saveAs": true }), NOW).unwrap();
        assert_eq!(id, 0);
        assert!(matches!(a, DownloadAction::Start { save_as: true, ref filename, .. } if filename.as_deref() == Some("x/f.bin")));
        assert_eq!(d.get(0).and_then(|i| i.by_ext.clone()), Some(("e".into(), "E".into())));
    }

    #[test]
    fn engine_downloads_raise_created_and_changed() {
        let (mut d, out, _t) = setup();
        let (id, _) = d.created(5, "https://a.test/f.zip", "/dl/f.zip", "application/zip", 100, "", NOW, false);
        let ev = out.drain();
        assert_eq!((ev[0].name.as_str(), ev[0].args[0]["id"].clone(), ev[0].args[0]["state"].clone()), ("downloads.onCreated", json!(id), json!("in_progress")));
        d.progress(5, "in_progress", "/dl/f.zip", 40, 100, false, 10, None, NOW + 1000);
        assert!(out.drain().is_empty(), "byte counts are not part of onChanged");
        d.progress(5, "complete", "/dl/f.zip", 100, 100, false, 0, None, NOW + 2000);
        let ch = out.drain();
        let c = &ch[0].args[0];
        assert_eq!((c["state"]["previous"].clone(), c["state"]["current"].clone(), c["endTime"]["current"].clone()), (json!("in_progress"), json!("complete"), json!(iso(NOW + 2000))));
    }

    #[test]
    fn search_filters_sorts_and_limits() {
        let (mut d, _, _t) = setup();
        for (n, (url, name)) in [("https://a.test/one.zip", "/dl/one.zip"), ("https://b.test/two.pdf", "/dl/two.pdf"), ("https://a.test/three.zip", "/dl/three.zip")].into_iter().enumerate() {
            d.created(n as u32, url, name, "x/y", 10, "", NOW + n as u64 * 1000, false);
        }
        d.progress(1, "complete", "/dl/two.pdf", 10, 10, false, 0, None, NOW + 5000);
        let ids = |q: Value| d.search(&q).unwrap().iter().map(|j| j["id"].as_i64().unwrap_or(-1)).collect::<Vec<_>>();
        assert_eq!(ids(json!({})), vec![0, 1, 2]);
        assert_eq!(ids(json!({ "query": ["zip", "-three"] })), vec![0]);
        assert_eq!(ids(json!({ "state": "complete" })), vec![1]);
        assert_eq!(ids(json!({ "filenameRegex": "t(wo|hree)\\." })), vec![1, 2]);
        assert_eq!(ids(json!({ "orderBy": ["-startTime"], "limit": 2 })), vec![2, 1]);
        assert_eq!(ids(json!({ "startedAfter": iso(NOW + 500) })), vec![1, 2]);
        assert_eq!(ids(json!({ "id": 2 })), vec![2]);
        assert_eq!(d.search(&json!({ "state": "x" })).unwrap_err().0, "Invalid state");
        assert_eq!(d.search(&json!({ "orderBy": ["nope"] })).unwrap_err().0, "Invalid orderBy field");
        assert_eq!(d.search(&json!({ "limit": -1 })).unwrap_err().0, "Invalid query limit");
        assert_eq!(d.search(&json!({ "urlRegex": "(" })).unwrap_err().0, "Invalid query filter");
    }

    #[test]
    fn pause_resume_cancel_erase_follow_chrome_errors() {
        let (mut d, out, _t) = setup();
        d.created(9, "https://a.test/f", "/dl/f", "", 10, "", NOW, false);
        out.drain();
        assert_eq!(d.pause(&json!(77)).unwrap_err().0, ERR_INVALID_ID);
        assert_eq!(d.resume(&json!(0)).unwrap_err().0, ERR_NOT_RESUMABLE);
        assert_eq!(d.pause(&json!(0)).unwrap(), vec![DownloadAction::Pause { engine_id: 9 }]);
        assert_eq!(out.drain()[0].args[0]["paused"]["current"], true);
        assert_eq!(d.resume(&json!(0)).unwrap(), vec![DownloadAction::Resume { engine_id: 9 }]);
        assert_eq!(d.cancel(&json!(0), NOW + 1).unwrap(), vec![DownloadAction::Cancel { engine_id: 9 }]);
        assert_eq!(d.pause(&json!(0)).unwrap_err().0, ERR_NOT_IN_PROGRESS);
        assert!(d.cancel(&json!(0), NOW + 2).unwrap().is_empty());
        assert_eq!(d.get(0).and_then(|i| i.error.clone()), Some("USER_CANCELED".into()));
        out.drain();
        assert_eq!(d.erase(&json!({ "id": 0 })).unwrap(), vec![0]);
        assert_eq!(out.drain()[0].name, "downloads.onErased");
        assert_eq!(d.accept_danger(&json!(0)).unwrap_err().0, ERR_INVALID_ID);
    }

    #[test]
    fn remove_file_needs_a_complete_download_with_a_file() {
        let (mut d, _, t) = setup();
        let file = t.path().join("f.bin");
        std::fs::write(&file, b"x").unwrap();
        let p = file.to_string_lossy().to_string();
        d.created(1, "https://a.test/f", &p, "", 1, "", NOW, false);
        assert_eq!(d.remove_file(&json!(0)).unwrap_err().0, ERR_NOT_COMPLETE);
        d.progress(1, "complete", &p, 1, 1, false, 0, None, NOW + 1);
        d.remove_file(&json!(0)).unwrap();
        assert!(!file.exists() && d.get(0).is_some_and(|i| !i.exists));
        assert_eq!(d.remove_file(&json!(0)).unwrap_err().0, ERR_ALREADY_DELETED);
    }

    #[test]
    fn determining_filename_waits_for_listeners_and_takes_the_best_suggestion() {
        let (mut d, out, _t) = setup();
        out.set_holders("downloads", vec!["e".into(), "f".into()]);
        d.set_determiner("e", "e:c", 1).unwrap();
        d.set_determiner("f", "f:c", 1).unwrap();
        assert_eq!(d.set_determiner("e", "e:c", 2).unwrap_err().0, ERR_TOO_MANY_LISTENERS);
        let (id, who) = d.created(3, "https://a.test/f", "/dl/f", "", 1, "", NOW, false);
        assert_eq!(who.len(), 2);
        assert!(d.is_determining(id));
        assert!(out.drain().iter().any(|e| e.name == "downloads.onDeterminingFilename"));
        assert_eq!(d.suggest("e", 1, id, &json!({ "filename": "../bad" })).unwrap_err().0, ERR_INVALID_FILENAME);
        assert!(d.suggest("e", 1, id, &json!({ "filename": "low.txt" })).unwrap().is_none());
        let done = d.suggest("f", 2, id, &json!({ "filename": "dir/high.txt", "conflictAction": "overwrite" })).unwrap().unwrap();
        assert_eq!(done, FilenameDecision { engine_id: 3, filename: Some("dir/high.txt".into()), conflict: "overwrite".into() });
        assert!(!d.is_determining(id));
    }

    #[test]
    fn silent_listeners_time_out_and_leaving_contexts_release_the_download() {
        let (mut d, _, _t) = setup();
        d.set_determiner("e", "e:c", 1).unwrap();
        let (id, _) = d.created(4, "https://a.test/f", "/dl/f", "", 1, "", NOW, false);
        assert!(d.tick(NOW + 1).is_empty());
        let late = d.tick(NOW + DETERMINING_TIMEOUT_MS);
        assert_eq!(late, vec![FilenameDecision { engine_id: 4, filename: None, conflict: "uniquify".into() }]);
        d.set_determiner("e", "e:c", 1).unwrap();
        let (id2, _) = d.created(5, "https://a.test/g", "/dl/g", "", 1, "", NOW, false);
        assert!(d.is_determining(id2) && id != id2);
        assert_eq!(d.context_gone("e:c").len(), 1);
    }

    #[test]
    fn ids_and_history_persist_and_running_downloads_are_interrupted() {
        let (mut d, _, t) = setup();
        d.created(1, "https://a.test/f", "/dl/f", "", 1, "", NOW, false);
        d.flush();
        let out = Arc::new(Outbox::new());
        let again = Downloads::new(out, t.path().join("d.json"));
        assert_eq!(again.get(0).map(|i| i.state.clone()), Some("interrupted".into()));
        assert_eq!(again.next_id, 1);
    }

    #[test]
    fn icons_are_png_data_urls_and_flags_tell_the_browser() {
        let url = file_icon(16);
        assert!(url.starts_with("data:image/png;base64,iVBOR"));
        let (mut d, _, _t) = setup();
        assert_eq!(d.flag("e", "ui", false), vec![DownloadAction::UiOptions { enabled: false }]);
        assert_eq!(d.flag("e", "ui", true), vec![DownloadAction::UiOptions { enabled: true }]);
        assert!(d.flag("e", "shelf", false).is_empty());
    }
}
