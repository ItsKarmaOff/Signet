//! `chrome.declarativeContent`: rules that react to the state of a page without a content script of the extension running
//! all the time. `onPageChanged` takes rules (`addRules`, `removeRules`, `getRules`) whose conditions are
//! `PageStateMatcher`s (a `pageUrl` filter, CSS selectors, `isBookmarked`) and whose actions are `ShowAction`, `SetIcon`
//! and `RequestContentScript`.
//!
//! How it works here:
//! - The host knows the URL of every tab (tab events) and whether it is bookmarked (the app tells it).
//! - CSS selectors are watched by a small observer that runs in the extension's isolated world of each page (the host adds
//!   it to the injections of an extension that has such rules, see `ExtensionHost::declarative_injection`). It reports the
//!   selectors that match a displayed element with `declarativeContent.__css`; selectors of frames of the main frame's
//!   origin count together, like Chrome.
//! - Every change of state re-evaluates the rules of the tab and produces [`DcChange`]s the host carries out.
//! - Rules persist per extension version and are dropped when the extension is updated, like Chrome. Rules of the manifest
//!   (`event_rules`) are re-read at every load and are not listed by `getRules`.

use super::{ApiNamespace, CallCx, Reply};
use crate::action::png_icons;
use crate::common::JsonStore;
use crate::host::{Effect, ExtensionHost};
use crate::urlmatch::Access;
use crate::webnavigation::UrlFilter;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const CONDITION: &str = "declarativeContent.PageStateMatcher";
const DEFAULT_PRIORITY: i64 = 100;
/// Chrome's cap on the rules of one extension.
const MAX_RULES: usize = 1000;
/// The observer the host injects into pages (a function that takes the list of selectors).
const OBSERVER: &str = include_str!("../../assets/declarative-content-observer.js");

#[derive(Debug, Clone)]
struct Cond {
    page_url: Option<UrlFilter>,
    css: Vec<String>,
    bookmarked: Option<bool>,
}

#[derive(Debug, Clone)]
enum Act {
    Show,
    SetIcon { image_data: Value },
    Script { js: Vec<String>, css: Vec<String>, all_frames: bool },
}

#[derive(Debug, Clone)]
struct Rule {
    id: String,
    priority: i64,
    conds: Vec<Cond>,
    acts: Vec<Act>,
    /// The rule as it is returned by `getRules` (with its id and priority).
    raw: Value,
}

#[derive(Default)]
struct ExtRules {
    version: String,
    added: Vec<Rule>,
    from_manifest: Vec<Rule>,
    next_id: u64,
}

/// What is known about the page of a tab.
#[derive(Default)]
struct PageState {
    url: String,
    bookmarked: Option<bool>,
    /// Frame to (origin, selectors that match there).
    css: HashMap<i64, (String, HashSet<String>)>,
}

/// What applies to a tab for an extension.
#[derive(Default, Clone, PartialEq)]
struct Applied {
    show: bool,
    icon: Option<Value>,
    /// (rule id, action index) of the scripts already requested for this document.
    scripts: Vec<(String, usize)>,
}

/// Something the host has to do after a change.
#[derive(Debug, Clone, PartialEq)]
pub enum DcChange {
    Show { ext: String, tab: i64, on: bool },
    /// `image_data` None: back to the default icon.
    Icon { ext: String, tab: i64, image_data: Option<Value> },
    Inject { ext: String, tab: i64, js: Vec<String>, css: Vec<String>, all_frames: bool, key: String },
    /// The selectors the pages must watch changed.
    Watch { ext: String, selectors: Vec<String> },
}

pub struct DeclarativeContent {
    store: JsonStore,
    exts: HashMap<String, ExtRules>,
    tabs: HashMap<i64, PageState>,
    applied: HashMap<(String, i64), Applied>,
    watching: HashMap<String, Vec<String>>,
    /// Uninstalled extensions whose stored rules the next write drops.
    gone: Vec<String>,
    /// Effects the host sends on its next pump (icons, injections).
    pub(crate) fx: Vec<Effect>,
    /// Jobs started so far (call ids of the injections).
    pub(crate) jobs: u64,
}

fn without_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

fn origin_of(url: &str) -> String {
    url::Url::parse(url).map(|u| u.origin().ascii_serialization()).unwrap_or_default()
}

/// A compound selector: no list (`,`) and no combinator (space, `>`, `+`, `~`) outside brackets, quotes and parentheses.
fn is_compound_selector(s: &str) -> bool {
    if s.trim().is_empty() || s != s.trim() {
        return false;
    }
    let (mut depth, mut quote) = (0i32, None::<char>);
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match (c, quote) {
            ('\\', _) => escaped = true,
            (q, Some(open)) if q == open => quote = None,
            (_, Some(_)) => {}
            ('"' | '\'', None) => quote = Some(c),
            ('[' | '(', None) => depth += 1,
            (']' | ')', None) => depth -= 1,
            (',' | ' ' | '>' | '+' | '~' | '\t' | '\n', None) if depth == 0 => return false,
            _ => {}
        }
    }
    depth == 0 && quote.is_none()
}

fn bad(path: &str, why: &str) -> String {
    format!("Invalid value for argument 1. Property '{path}': {why}")
}

fn strings(v: Option<&Value>, path: &str) -> Result<Vec<String>, String> {
    match v {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(a)) => a.iter().map(|s| s.as_str().map(String::from).ok_or_else(|| bad(path, "Expected an array of strings."))).collect(),
        Some(_) => Err(bad(path, "Expected an array of strings.")),
    }
}

fn parse_cond(c: &Value, path: &str) -> Result<Cond, String> {
    let Some(o) = c.as_object() else { return Err(bad(path, "Expected an object.")) };
    let kind = o.get("instanceType").or_else(|| o.get("type")).and_then(|t| t.as_str());
    if kind != Some(CONDITION) {
        return Err(bad(&format!("{path}.instanceType"), &format!("Value must be \"{CONDITION}\".")));
    }
    let mut cond = Cond { page_url: None, css: vec![], bookmarked: None };
    for (k, v) in o {
        match k.as_str() {
            "instanceType" | "type" => {}
            "pageUrl" => cond.page_url = Some(UrlFilter::parse(v).map_err(|_| bad(&format!("{path}.pageUrl"), "Invalid URL filter."))?),
            "css" => {
                cond.css = strings(Some(v), &format!("{path}.css"))?;
                if let Some(s) = cond.css.iter().find(|s| !is_compound_selector(s)) {
                    return Err(bad(&format!("{path}.css"), &format!("\"{s}\" is not a compound selector.")));
                }
            }
            "isBookmarked" => cond.bookmarked = Some(v.as_bool().ok_or_else(|| bad(&format!("{path}.isBookmarked"), "Expected a boolean."))?),
            other => return Err(bad(path, &format!("Unexpected property: '{other}'."))),
        }
    }
    Ok(cond)
}

fn parse_act(a: &Value, path: &str, manifest_version: u64) -> Result<Act, String> {
    let Some(o) = a.as_object() else { return Err(bad(path, "Expected an object.")) };
    let kind = o.get("instanceType").or_else(|| o.get("type")).and_then(|t| t.as_str()).unwrap_or("");
    match kind {
        "declarativeContent.ShowAction" => Ok(Act::Show),
        // The old name, for MV2 `page_action`.
        "declarativeContent.ShowPageAction" if manifest_version < 3 => Ok(Act::Show),
        "declarativeContent.SetIcon" => {
            let image = o.get("imageData").filter(|i| !i.is_null()).ok_or_else(|| bad(&format!("{path}.imageData"), "Missing required property."))?;
            png_icons(image).map_err(|e| bad(&format!("{path}.imageData"), &e.0))?;
            Ok(Act::SetIcon { image_data: image.clone() })
        }
        "declarativeContent.RequestContentScript" => {
            let js = strings(o.get("js"), &format!("{path}.js"))?;
            let css = strings(o.get("css"), &format!("{path}.css"))?;
            if js.is_empty() && css.is_empty() {
                return Err(bad(path, "A content script needs at least one js or css file."));
            }
            Ok(Act::Script { js, css, all_frames: o.get("allFrames").and_then(|b| b.as_bool()).unwrap_or(false) })
        }
        _ => Err(bad(&format!("{path}.instanceType"), "Value must be one of the declarativeContent actions.")),
    }
}

/// Validates one rule. `bookmarks`: does the extension hold the `bookmarks` permission (needed for `isBookmarked`).
fn parse_rule(v: &Value, idx: usize, id: String, manifest_version: u64, bookmarks: bool) -> Result<Rule, String> {
    let path = format!("rules.{idx}");
    let Some(o) = v.as_object() else { return Err(bad(&path, "Expected an object.")) };
    let conds = o.get("conditions").and_then(|c| c.as_array()).ok_or_else(|| bad(&format!("{path}.conditions"), "Missing required property."))?;
    let acts = o.get("actions").and_then(|c| c.as_array()).ok_or_else(|| bad(&format!("{path}.actions"), "Missing required property."))?;
    let conds: Vec<Cond> = conds.iter().enumerate().map(|(i, c)| parse_cond(c, &format!("{path}.conditions.{i}"))).collect::<Result<_, _>>()?;
    if !bookmarks && conds.iter().any(|c| c.bookmarked.is_some()) {
        return Err("The \"bookmarks\" permission is required for isBookmarked conditions.".into());
    }
    let acts: Vec<Act> = acts.iter().enumerate().map(|(i, a)| parse_act(a, &format!("{path}.actions.{i}"), manifest_version)).collect::<Result<_, _>>()?;
    let priority = o.get("priority").and_then(|p| p.as_i64()).unwrap_or(DEFAULT_PRIORITY);
    let mut raw: Map<String, Value> = o.clone();
    raw.insert("id".into(), json!(id));
    raw.insert("priority".into(), json!(priority));
    Ok(Rule { id, priority, conds, acts, raw: Value::Object(raw) })
}

impl DeclarativeContent {
    pub fn new(file: impl AsRef<Path>) -> Self {
        DeclarativeContent { store: JsonStore::new(file.as_ref()), exts: HashMap::new(), tabs: HashMap::new(), applied: HashMap::new(), watching: HashMap::new(), gone: vec![], fx: vec![], jobs: 0 }
    }

    // ---- rules ----

    /// The extension loads: its stored rules come back when the version is the same, the rules of its manifest are read.
    pub fn load_extension(&mut self, ext: &str, version: &str, manifest: &Value, bookmarks: bool) -> Vec<DcChange> {
        let mv = manifest.get("manifest_version").and_then(|m| m.as_u64()).unwrap_or(2);
        let mut rules = ExtRules { version: version.to_string(), ..Default::default() };
        let stored = self.store.read().and_then(|d| d.get(ext).cloned());
        if let Some(s) = stored.filter(|s| s.get("version").and_then(|v| v.as_str()) == Some(version)) {
            for (i, raw) in s.get("rules").and_then(|r| r.as_array()).into_iter().flatten().enumerate() {
                let id = raw.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
                if let Ok(r) = parse_rule(raw, i, id, mv, bookmarks) {
                    rules.next_id = rules.next_id.max(r.id.strip_prefix('_').and_then(|n| n.trim_end_matches('_').parse::<u64>().ok()).map_or(0, |n| n + 1));
                    rules.added.push(r);
                }
            }
        }
        // (Another version than the stored one: the rules are not read back, the write below drops them: an update clears them.)
        for (i, raw) in manifest.get("event_rules").and_then(|r| r.as_array()).into_iter().flatten().enumerate() {
            if raw.get("event").and_then(|e| e.as_str()) != Some("declarativeContent.onPageChanged") {
                continue;
            }
            if let Ok(r) = parse_rule(raw, i, format!("_manifest_{i}_"), mv, bookmarks) {
                rules.from_manifest.push(r);
            }
        }
        self.exts.insert(ext.to_string(), rules);
        self.persist();
        self.refresh_ext(ext)
    }

    /// The extension unloads (disabled, updating): what applied to its tabs stops, its rules are kept on disk.
    pub fn unload_extension(&mut self, ext: &str) {
        self.exts.remove(ext);
        self.applied.retain(|(e, _), _| e != ext);
        self.watching.remove(ext);
    }

    /// The extension is uninstalled: its rules go.
    pub fn forget_extension(&mut self, ext: &str) {
        self.unload_extension(ext);
        if self.store.read().is_some_and(|d| d.get(ext).is_some()) {
            self.gone.push(ext.to_string());
            self.persist();
        }
    }

    fn snapshot(&self) -> Value {
        let mut out: Map<String, Value> = self.store.read().and_then(|d| d.as_object().cloned()).unwrap_or_default();
        for (id, r) in &self.exts {
            out.insert(id.clone(), json!({ "version": r.version, "rules": r.added.iter().map(|r| r.raw.clone()).collect::<Vec<_>>() }));
        }
        for gone in &self.gone {
            if !self.exts.contains_key(gone) {
                out.remove(gone);
            }
        }
        Value::Object(out)
    }

    fn persist(&mut self) {
        self.store.request();
        let v = self.snapshot();
        self.store.flush(&v);
        self.gone.clear();
    }

    pub fn flush(&mut self) -> bool {
        let v = self.snapshot();
        self.store.flush(&v)
    }

    /// Ids with rules on disk.
    pub fn known_ids(&self) -> Vec<String> {
        self.store.read().and_then(|d| d.as_object().map(|o| o.keys().cloned().collect())).unwrap_or_default()
    }

    /// `onPageChanged.addRules`: all or nothing. Returns the rules as stored (with ids and priorities).
    pub fn add_rules(&mut self, ext: &str, manifest: &Value, access: &Access, raw: &Value) -> Result<(Value, Vec<DcChange>), String> {
        let list = raw.as_array().ok_or_else(|| "Invalid value for argument 1. Expected an array of rules.".to_string())?;
        let mv = manifest.get("manifest_version").and_then(|m| m.as_u64()).unwrap_or(2);
        let bookmarks = access.permissions.iter().any(|p| p == "bookmarks");
        let state = self.exts.entry(ext.to_string()).or_default();
        let mut next = state.next_id;
        let mut added: Vec<Rule> = Vec::new();
        for (i, r) in list.iter().enumerate() {
            let given = r.get("id").and_then(|i| i.as_str()).map(String::from);
            let id = match given {
                Some(id) => id,
                None => loop {
                    let id = format!("_{next}_");
                    next += 1;
                    if !state.added.iter().chain(added.iter()).any(|x| x.id == id) {
                        break id;
                    }
                },
            };
            if state.added.iter().chain(added.iter()).any(|x| x.id == id) {
                return Err(format!("Duplicate rule ID: {id}"));
            }
            added.push(parse_rule(r, i, id, mv, bookmarks)?);
        }
        if state.added.len() + added.len() > MAX_RULES {
            return Err("Too many rules.".into());
        }
        state.next_id = next;
        let out = Value::Array(added.iter().map(|r| r.raw.clone()).collect());
        state.added.extend(added);
        self.persist();
        Ok((out, self.refresh_ext(ext)))
    }

    /// `removeRules(ids?)`: no ids removes all of them. Ids that are not there are ignored.
    pub fn remove_rules(&mut self, ext: &str, ids: Option<Vec<String>>) -> Vec<DcChange> {
        let Some(state) = self.exts.get_mut(ext) else { return vec![] };
        match ids {
            None => state.added.clear(),
            Some(ids) => state.added.retain(|r| !ids.contains(&r.id)),
        }
        self.persist();
        self.refresh_ext(ext)
    }

    /// `getRules(ids?)`.
    pub fn get_rules(&self, ext: &str, ids: Option<Vec<String>>) -> Value {
        let list = self.exts.get(ext).map(|s| s.added.as_slice()).unwrap_or(&[]);
        Value::Array(list.iter().filter(|r| ids.as_ref().is_none_or(|i| i.contains(&r.id))).map(|r| r.raw.clone()).collect())
    }

    fn rules_of<'a>(&'a self, ext: &str) -> impl Iterator<Item = &'a Rule> {
        self.exts.get(ext).into_iter().flat_map(|s| s.from_manifest.iter().chain(s.added.iter()))
    }

    /// The selectors the pages of an extension must watch.
    pub fn watched(&self, ext: &str) -> Vec<String> {
        let mut v: Vec<String> = self.rules_of(ext).flat_map(|r| r.conds.iter().flat_map(|c| c.css.iter().cloned())).collect();
        v.sort();
        v.dedup();
        v
    }

    /// The program that watches `selectors` in a page.
    pub fn observer_js(selectors: &[String]) -> String {
        format!("({OBSERVER})({})", Value::from(selectors.to_vec()))
    }

    // ---- page state ----

    /// A tab shows `url` now (created, navigated).
    pub fn tab_url(&mut self, tab: i64, url: &str) -> Vec<DcChange> {
        let st = self.tabs.entry(tab).or_default();
        if st.url == url {
            return vec![];
        }
        let new_document = without_fragment(&st.url) != without_fragment(url);
        st.url = url.to_string();
        if new_document {
            // The selectors are reported again by the new document's observers.
            st.css.clear();
            st.bookmarked = None;
            for ((_, t), a) in self.applied.iter_mut() {
                if *t == tab {
                    a.scripts.clear();
                }
            }
        }
        self.refresh_tab(tab)
    }

    /// The URL of the page of a tab, when known.
    pub fn url_of(&self, tab: i64) -> Option<String> {
        self.tabs.get(&tab).map(|t| t.url.clone()).filter(|u| !u.is_empty())
    }

    pub fn tab_gone(&mut self, tab: i64) {
        self.tabs.remove(&tab);
        self.applied.retain(|(_, t), _| *t != tab);
    }

    /// The app says whether the page of a tab is bookmarked.
    pub fn set_bookmarked(&mut self, tab: i64, on: bool) -> Vec<DcChange> {
        let st = self.tabs.entry(tab).or_default();
        if st.bookmarked == Some(on) {
            return vec![];
        }
        st.bookmarked = Some(on);
        self.refresh_tab(tab)
    }

    /// Does any rule of any extension look at the bookmark state?
    pub fn wants_bookmarks(&self) -> bool {
        self.exts.keys().any(|e| self.rules_of(e).any(|r| r.conds.iter().any(|c| c.bookmarked.is_some())))
    }

    /// An observer reported the selectors that match in a frame (`first`: the first report of a new document).
    pub fn css_report(&mut self, tab: i64, frame: i64, origin: &str, first: bool, matching: Vec<String>) -> Vec<DcChange> {
        let st = self.tabs.entry(tab).or_default();
        if first && frame == 0 {
            st.css.clear();
        }
        st.css.insert(frame, (origin.to_string(), matching.into_iter().collect()));
        self.refresh_tab(tab)
    }

    // ---- evaluation ----

    fn effective_css(st: &PageState) -> HashSet<&str> {
        let main = origin_of(&st.url);
        st.css.values().filter(|(o, _)| *o == main).flat_map(|(_, s)| s.iter().map(|x| x.as_str())).collect()
    }

    fn cond_matches(c: &Cond, st: &PageState, css: &HashSet<&str>) -> bool {
        c.page_url.as_ref().is_none_or(|f| f.matches(&st.url)) && c.css.iter().all(|s| css.contains(s.as_str())) && c.bookmarked.is_none_or(|b| st.bookmarked.unwrap_or(false) == b)
    }

    fn compute(&self, ext: &str, st: &PageState) -> Applied {
        let css = Self::effective_css(st);
        let mut matched: Vec<&Rule> = self.rules_of(ext).filter(|r| !st.url.is_empty() && r.conds.iter().any(|c| Self::cond_matches(c, st, &css))).collect();
        matched.sort_by_key(|r| r.priority);
        let mut a = Applied::default();
        for r in matched {
            for (i, act) in r.acts.iter().enumerate() {
                match act {
                    Act::Show => a.show = true,
                    Act::SetIcon { image_data } => a.icon = Some(image_data.clone()),
                    Act::Script { .. } => a.scripts.push((r.id.clone(), i)),
                }
            }
        }
        a
    }

    fn refresh_tab(&mut self, tab: i64) -> Vec<DcChange> {
        let ids: Vec<String> = self.exts.keys().cloned().collect();
        let mut out = Vec::new();
        for ext in ids {
            out.extend(self.refresh_one(&ext, tab));
        }
        out
    }

    fn refresh_ext(&mut self, ext: &str) -> Vec<DcChange> {
        let tabs: Vec<i64> = self.tabs.keys().copied().collect();
        let mut out = Vec::new();
        for t in tabs {
            out.extend(self.refresh_one(ext, t));
        }
        let selectors = self.watched(ext);
        if self.watching.get(ext).map_or(!selectors.is_empty(), |w| *w != selectors) {
            self.watching.insert(ext.to_string(), selectors.clone());
            out.push(DcChange::Watch { ext: ext.to_string(), selectors });
        }
        out
    }

    fn refresh_one(&mut self, ext: &str, tab: i64) -> Vec<DcChange> {
        let Some(st) = self.tabs.get(&tab) else { return vec![] };
        let now = self.compute(ext, st);
        let url = st.url.clone();
        let before = self.applied.get(&(ext.to_string(), tab)).cloned().unwrap_or_default();
        let mut out = Vec::new();
        if now.show != before.show {
            out.push(DcChange::Show { ext: ext.to_string(), tab, on: now.show });
        }
        if now.icon != before.icon {
            out.push(DcChange::Icon { ext: ext.to_string(), tab, image_data: now.icon.clone() });
        }
        let mut kept = before.scripts.clone();
        for (rule, i) in now.scripts.iter().filter(|s| !before.scripts.contains(s)) {
            if let Some(Act::Script { js, css, all_frames }) = self.rules_of(ext).find(|r| r.id == *rule).and_then(|r| r.acts.get(*i)) {
                out.push(DcChange::Inject { ext: ext.to_string(), tab, js: js.clone(), css: css.clone(), all_frames: *all_frames, key: format!("dc-{rule}-{i}-{}", url.len()) });
            }
            kept.push((rule.clone(), *i));
        }
        // A script is not asked for again while its rule keeps matching this document.
        let next = Applied { scripts: kept.into_iter().filter(|s| now.scripts.contains(s)).collect(), ..now };
        if next == Applied::default() {
            self.applied.remove(&(ext.to_string(), tab));
        } else {
            self.applied.insert((ext.to_string(), tab), next);
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------------------------------

pub struct DeclarativeContentApi;

const ADD: &str = "declarativeContent.onPageChanged.addRules";
const REMOVE: &str = "declarativeContent.onPageChanged.removeRules";
const GET: &str = "declarativeContent.onPageChanged.getRules";
const REPORT: &str = "declarativeContent.__css";

impl ApiNamespace for DeclarativeContentApi {
    fn name(&self) -> &'static str {
        "declarativeContent"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        [ADD, REMOVE, GET, REPORT].iter().map(|m| m.to_string()).collect()
    }

    fn internal(&self, method: &str) -> Option<&'static [&'static str]> {
        (method == REPORT).then_some(&["declarativeContent"][..])
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        let a = args.first().unwrap_or(&Value::Null);
        let ids = |v: &Value| v.as_array().map(|l| l.iter().filter_map(|s| s.as_str().map(String::from)).collect::<Vec<_>>());
        match method {
            ADD => match host.declarative.add_rules(cx.ext, cx.manifest, cx.access, a) {
                Ok((rules, changes)) => {
                    host.apply_declarative(changes);
                    Reply::json(rules)
                }
                Err(e) => Reply::err(e),
            },
            REMOVE => {
                let changes = host.declarative.remove_rules(cx.ext, ids(a));
                host.apply_declarative(changes);
                Reply::ok()
            }
            GET => Reply::json(host.declarative.get_rules(cx.ext, ids(a))),
            _ => {
                // From the observer of a page: `[selectors, origin, first]`.
                let Some((tab, frame)) = host.messaging.context(&cx.ctx.id).and_then(|c| Some((c.tab_id?, c.frame_id))) else { return Reply::ok() };
                let selectors = args.first().and_then(|s| s.as_array()).map(|l| l.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default();
                let origin = args.get(1).and_then(|o| o.as_str()).unwrap_or("");
                let first = args.get(2).and_then(|f| f.as_bool()).unwrap_or(false);
                let changes = host.declarative.css_report(tab, frame, origin, first, selectors);
                host.apply_declarative(changes);
                Reply::ok()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const E: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn dc(dir: &Path) -> DeclarativeContent {
        DeclarativeContent::new(dir.join("dc.json"))
    }

    fn manifest() -> Value {
        json!({ "manifest_version": 3, "permissions": ["declarativeContent"] })
    }

    fn access(perms: &[&str]) -> Access {
        Access { permissions: perms.iter().map(|p| p.to_string()).collect(), origins: vec![] }
    }

    fn show_rule(cond: Value) -> Value {
        json!({ "conditions": [cond], "actions": [{ "instanceType": "declarativeContent.ShowAction" }] })
    }

    fn matcher(extra: Value) -> Value {
        let mut m = json!({ "instanceType": CONDITION });
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        m
    }

    #[test]
    fn rules_get_ids_and_a_default_priority_and_come_back_from_get_rules() {
        let d = tempfile::tempdir().unwrap();
        let mut c = dc(d.path());
        let (added, _) = c.add_rules(E, &manifest(), &access(&[]), &json!([show_rule(matcher(json!({}))), { "id": "mine", "priority": 5, "conditions": [matcher(json!({}))], "actions": [{ "instanceType": "declarativeContent.ShowAction" }] }])).unwrap();
        assert_eq!(added[0]["id"], "_0_");
        assert_eq!(added[0]["priority"], 100);
        assert_eq!(added[1]["id"], "mine");
        assert_eq!(c.get_rules(E, None).as_array().unwrap().len(), 2);
        assert_eq!(c.get_rules(E, Some(vec!["mine".into()])).as_array().unwrap().len(), 1);
        c.remove_rules(E, Some(vec!["mine".into(), "nope".into()]));
        assert_eq!(c.get_rules(E, None).as_array().unwrap().len(), 1);
        c.remove_rules(E, None);
        assert_eq!(c.get_rules(E, None), json!([]));
    }

    #[test]
    fn invalid_and_duplicate_rules_are_refused_as_a_whole() {
        let d = tempfile::tempdir().unwrap();
        let mut c = dc(d.path());
        let ok = show_rule(matcher(json!({})));
        let err = c.add_rules(E, &manifest(), &access(&[]), &json!([ok.clone(), { "conditions": [{ "instanceType": "nope" }], "actions": [] }])).unwrap_err();
        assert!(err.contains("rules.1.conditions.0.instanceType"), "{err}");
        assert_eq!(c.get_rules(E, None), json!([]));
        c.add_rules(E, &manifest(), &access(&[]), &json!([{ "id": "x", "conditions": [matcher(json!({}))], "actions": [{ "instanceType": "declarativeContent.ShowAction" }] }])).unwrap();
        let dup = c.add_rules(E, &manifest(), &access(&[]), &json!([{ "id": "x", "conditions": [matcher(json!({}))], "actions": [{ "instanceType": "declarativeContent.ShowAction" }] }])).unwrap_err();
        assert_eq!(dup, "Duplicate rule ID: x");
        // Selectors must be compound, `isBookmarked` needs the permission, actions must be known.
        for bad_css in ["a b", "a, b", "a > b", ""] {
            assert!(c.add_rules(E, &manifest(), &access(&[]), &json!([show_rule(matcher(json!({ "css": [bad_css] })))])).is_err(), "{bad_css}");
        }
        assert!(c.add_rules(E, &manifest(), &access(&[]), &json!([show_rule(matcher(json!({ "css": ["input[type=\"pass word\"]"] })))])).is_ok());
        assert!(c.add_rules(E, &manifest(), &access(&[]), &json!([show_rule(matcher(json!({ "isBookmarked": true })))])).is_err());
        assert!(c.add_rules(E, &manifest(), &access(&["bookmarks"]), &json!([show_rule(matcher(json!({ "isBookmarked": true })))])).is_ok());
        assert!(c.add_rules(E, &manifest(), &access(&[]), &json!([{ "conditions": [], "actions": [{ "instanceType": "declarativeContent.Nope" }] }])).is_err());
        assert!(c.add_rules(E, &manifest(), &access(&[]), &json!([{ "conditions": [], "actions": [{ "instanceType": "declarativeContent.SetIcon" }] }])).is_err());
        assert!(c.add_rules(E, &manifest(), &access(&[]), &json!([{ "conditions": [], "actions": [{ "instanceType": "declarativeContent.RequestContentScript" }] }])).is_err());
        // ShowPageAction is the MV2 name.
        let old = json!([{ "conditions": [matcher(json!({}))], "actions": [{ "instanceType": "declarativeContent.ShowPageAction" }] }]);
        assert!(c.add_rules(E, &manifest(), &access(&[]), &old).is_err());
        assert!(c.add_rules(E, &json!({ "manifest_version": 2 }), &access(&[]), &old).is_ok());
    }

    #[test]
    fn show_action_follows_the_url_of_the_page() {
        let d = tempfile::tempdir().unwrap();
        let mut c = dc(d.path());
        c.tab_url(1, "https://a.test/x");
        c.tab_url(2, "https://b.test/");
        let (_, ch) = c.add_rules(E, &manifest(), &access(&[]), &json!([show_rule(matcher(json!({ "pageUrl": { "hostEquals": "a.test", "schemes": ["https"] } })))])).unwrap();
        assert_eq!(ch, vec![DcChange::Show { ext: E.into(), tab: 1, on: true }]);
        let ch = c.tab_url(1, "https://b.test/");
        assert_eq!(ch, vec![DcChange::Show { ext: E.into(), tab: 1, on: false }]);
        assert_eq!(c.tab_url(2, "https://a.test/"), vec![DcChange::Show { ext: E.into(), tab: 2, on: true }]);
        // Closing the tab forgets it; removing the rules turns the action off where it was shown.
        c.tab_gone(2);
        let (_, _) = c.add_rules(E, &manifest(), &access(&[]), &json!([])).unwrap();
        c.tab_url(1, "https://a.test/");
        let ch = c.remove_rules(E, None);
        assert_eq!(ch, vec![DcChange::Show { ext: E.into(), tab: 1, on: false }]);
    }

    #[test]
    fn css_conditions_use_what_the_observers_report_for_frames_of_the_page_origin() {
        let d = tempfile::tempdir().unwrap();
        let mut c = dc(d.path());
        c.tab_url(1, "https://a.test/login");
        let (_, ch) = c.add_rules(E, &manifest(), &access(&[]), &json!([show_rule(matcher(json!({ "css": ["input[type=password]", "form"] })))])).unwrap();
        assert_eq!(ch, vec![DcChange::Watch { ext: E.into(), selectors: vec!["form".into(), "input[type=password]".into()] }]);
        let origin = "https://a.test";
        assert!(c.css_report(1, 0, origin, true, vec!["form".into()]).is_empty(), "all selectors must match");
        // The other selector comes from a same origin sub frame; a cross origin frame does not count.
        assert!(c.css_report(1, 5, "https://evil.test", false, vec!["input[type=password]".into()]).is_empty());
        assert_eq!(c.css_report(1, 6, origin, false, vec!["input[type=password]".into()]), vec![DcChange::Show { ext: E.into(), tab: 1, on: true }]);
        // The element goes away.
        assert_eq!(c.css_report(1, 6, origin, false, vec![]), vec![DcChange::Show { ext: E.into(), tab: 1, on: false }]);
        // A new document starts again from nothing.
        c.css_report(1, 0, origin, false, vec!["form".into()]);
        c.css_report(1, 6, origin, false, vec!["input[type=password]".into()]);
        assert_eq!(c.tab_url(1, "https://a.test/other"), vec![DcChange::Show { ext: E.into(), tab: 1, on: false }]);
        // Removing the rules stops the watching.
        assert_eq!(c.remove_rules(E, None).last(), Some(&DcChange::Watch { ext: E.into(), selectors: vec![] }));
    }

    #[test]
    fn bookmarked_pages_and_set_icon_priorities() {
        let d = tempfile::tempdir().unwrap();
        let mut c = dc(d.path());
        c.tab_url(1, "https://a.test/");
        let icon = |w: u32| json!({ "width": w, "height": w, "data": vec![255u8; (w * w * 4) as usize] });
        let rules = json!([
            { "conditions": [matcher(json!({ "isBookmarked": true }))], "actions": [{ "instanceType": "declarativeContent.SetIcon", "imageData": icon(2) }], "priority": 1 },
            { "conditions": [matcher(json!({}))], "actions": [{ "instanceType": "declarativeContent.SetIcon", "imageData": icon(4) }], "priority": 50 },
        ]);
        let (_, ch) = c.add_rules(E, &manifest(), &access(&["bookmarks"]), &rules).unwrap();
        assert_eq!(ch, vec![DcChange::Icon { ext: E.into(), tab: 1, image_data: Some(icon(4)) }]);
        assert!(c.wants_bookmarks());
        // Both match now: the higher priority wins, so nothing changes.
        assert!(c.set_bookmarked(1, true).is_empty());
        assert!(c.set_bookmarked(1, true).is_empty());
    }

    #[test]
    fn request_content_script_is_asked_once_per_document() {
        let d = tempfile::tempdir().unwrap();
        let mut c = dc(d.path());
        c.tab_url(1, "https://a.test/");
        let rule = json!([{ "conditions": [matcher(json!({ "pageUrl": { "hostEquals": "a.test" } }))], "actions": [{ "instanceType": "declarativeContent.RequestContentScript", "js": ["a.js"], "css": ["a.css"], "allFrames": true }] }]);
        let (_, ch) = c.add_rules(E, &manifest(), &access(&[]), &rule).unwrap();
        assert!(matches!(&ch[0], DcChange::Inject { js, css, all_frames: true, tab: 1, .. } if js == &["a.js"] && css == &["a.css"]));
        // Same document (a fragment): nothing more. A new document: again.
        assert!(c.tab_url(1, "https://a.test/#x").is_empty());
        assert_eq!(c.tab_url(1, "https://a.test/page").len(), 1);
    }

    #[test]
    fn rules_persist_per_version_and_an_update_clears_them() {
        let d = tempfile::tempdir().unwrap();
        {
            let mut c = dc(d.path());
            c.load_extension(E, "1.0", &manifest(), false);
            c.add_rules(E, &manifest(), &access(&[]), &json!([show_rule(matcher(json!({})))])).unwrap();
        }
        let mut again = dc(d.path());
        again.load_extension(E, "1.0", &manifest(), false);
        assert_eq!(again.get_rules(E, None).as_array().unwrap().len(), 1);
        // The next generated id does not clash with the stored one.
        let (added, _) = again.add_rules(E, &manifest(), &access(&[]), &json!([show_rule(matcher(json!({})))])).unwrap();
        assert_eq!(added[0]["id"], "_1_");
        let mut updated = dc(d.path());
        updated.load_extension(E, "2.0", &manifest(), false);
        assert_eq!(updated.get_rules(E, None), json!([]));
        updated.flush();
        let mut after = dc(d.path());
        after.load_extension(E, "2.0", &manifest(), false);
        assert_eq!(after.get_rules(E, None), json!([]));
        // Uninstalling forgets everything.
        after.add_rules(E, &manifest(), &access(&[]), &json!([show_rule(matcher(json!({})))])).unwrap();
        after.forget_extension(E);
        assert!(after.known_ids().is_empty());
    }

    #[test]
    fn manifest_event_rules_apply_but_are_not_listed() {
        let d = tempfile::tempdir().unwrap();
        let mut c = dc(d.path());
        c.tab_url(1, "https://a.test/");
        let mut m = manifest();
        m["event_rules"] = json!([
            { "event": "declarativeContent.onPageChanged", "conditions": [{ "type": CONDITION, "pageUrl": { "hostEquals": "a.test" } }], "actions": [{ "type": "declarativeContent.ShowAction" }] },
            { "event": "somethingElse", "conditions": [], "actions": [] }
        ]);
        let ch = c.load_extension(E, "1.0", &m, false);
        assert_eq!(ch, vec![DcChange::Show { ext: E.into(), tab: 1, on: true }]);
        assert_eq!(c.get_rules(E, None), json!([]));
        c.unload_extension(E);
        assert!(c.watched(E).is_empty());
    }

    #[test]
    fn the_observer_program_embeds_the_selectors() {
        let js = DeclarativeContent::observer_js(&["a[href=\"x\"]".to_string()]);
        assert!(js.ends_with("([\"a[href=\\\"x\\\"]\"])") && js.contains("declarativeContent.__css"));
    }
}
