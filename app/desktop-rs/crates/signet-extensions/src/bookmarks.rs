//! `chrome.bookmarks`: a Chrome shaped tree over the bookmarks of the active space.
//!
//! Chrome has a root `0` with `1` (Bookmarks bar) and `2` (Other bookmarks). Signet keeps one list per space, shown as the
//! bar: it is exposed as `1`. `2` exists, is empty and cannot receive bookmarks. Items keep their Signet ids. Signet stores no
//! dates, so `dateAdded` is absent and `getRecent` ranks by position (last added last in the bar means most recent).
//!
//! The app converts the space's list with [`Tree::from_signet`], runs a call ([`Tree::call`]), stores [`Tree::to_signet`]
//! back when [`Outcome::changed`] and raises the events.

use crate::common::{ApiError, ApiResult};
use crate::datacommon::{invocation_error, object_arg, opt_f64, opt_str};
use serde_json::{json, Map, Value};

pub const ROOT: &str = "0";
pub const BAR: &str = "1";
pub const OTHER: &str = "2";

const NO_ID: &str = "Can't find bookmark for id.";
const NO_PARENT: &str = "Can't find parent bookmark for id.";
const ROOT_LOCKED: &str = "Can't modify the root bookmark folders.";
const OUT_OF_BOUNDS: &str = "Index out of bounds.";

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Link { id: String, title: String, url: String, favicon: Option<String> },
    Folder { id: String, title: String, items: Vec<Item> },
}

impl Item {
    fn id(&self) -> &str {
        match self {
            Item::Link { id, .. } | Item::Folder { id, .. } => id,
        }
    }
    fn title(&self) -> &str {
        match self {
            Item::Link { title, .. } | Item::Folder { title, .. } => title,
        }
    }
    fn children(&self) -> &[Item] {
        match self {
            Item::Folder { items, .. } => items,
            _ => &[],
        }
    }
}

/// Result of a call.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Outcome {
    pub result: Value,
    /// Events to raise, in order (`bookmarks.onCreated`, args).
    pub events: Vec<(String, Vec<Value>)>,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tree {
    pub bar: Vec<Item>,
}

fn find<'a>(list: &'a [Item], id: &str) -> Option<&'a Item> {
    for it in list {
        if it.id() == id {
            return Some(it);
        }
        if let Some(f) = find(it.children(), id) {
            return Some(f);
        }
    }
    None
}

/// Location of an item: the folder id (BAR for the top) and the index.
fn locate(list: &[Item], parent: &str, id: &str) -> Option<(String, usize)> {
    for (i, it) in list.iter().enumerate() {
        if it.id() == id {
            return Some((parent.to_string(), i));
        }
        if let Some(r) = locate(it.children(), it.id(), id) {
            return Some(r);
        }
    }
    None
}

fn list_of<'a>(bar: &'a mut Vec<Item>, folder: &str) -> Option<&'a mut Vec<Item>> {
    if folder == BAR {
        return Some(bar);
    }
    fn walk<'a>(list: &'a mut Vec<Item>, id: &str) -> Option<&'a mut Vec<Item>> {
        for it in list.iter_mut() {
            if let Item::Folder { id: fid, items, .. } = it {
                if fid == id {
                    return Some(items);
                }
                if let Some(r) = walk(items, id) {
                    return Some(r);
                }
            }
        }
        None
    }
    walk(bar, folder)
}

fn is_descendant(list: &[Item], ancestor: &str, id: &str) -> bool {
    find(list, ancestor).is_some_and(|a| find(a.children(), id).is_some())
}

fn node_json(it: &Item, parent: &str, index: usize, deep: bool) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(it.id()));
    m.insert("parentId".into(), json!(parent));
    m.insert("index".into(), json!(index));
    m.insert("title".into(), json!(it.title()));
    m.insert("syncing".into(), json!(false));
    match it {
        Item::Link { url, .. } => {
            m.insert("url".into(), json!(url));
        }
        Item::Folder { id, items, .. } => {
            if deep {
                m.insert("children".into(), Value::Array(items.iter().enumerate().map(|(i, c)| node_json(c, id, i, true)).collect()));
            }
        }
    }
    Value::Object(m)
}

fn root_json(id: &str, title: &str, index: Option<usize>, folder_type: Option<&str>, children: Option<Vec<Value>>) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(id));
    if id != ROOT {
        m.insert("parentId".into(), json!(ROOT));
    }
    if let Some(i) = index {
        m.insert("index".into(), json!(i));
    }
    m.insert("title".into(), json!(title));
    m.insert("syncing".into(), json!(false));
    if let Some(t) = folder_type {
        m.insert("folderType".into(), json!(t));
    }
    if let Some(c) = children {
        m.insert("children".into(), Value::Array(c));
    }
    Value::Object(m)
}

fn invalid_url(u: &str) -> ApiError {
    ApiError::new(format!("Invalid URL: \"{u}\"."))
}

fn norm_url(u: &str) -> Option<String> {
    url::Url::parse(u).ok().map(|p| p.to_string())
}

impl Tree {
    /// Bookmarks of a Signet space (`[{kind:"link"|"folder", id, title|name, url, items}]`).
    pub fn from_signet(list: &Value) -> Tree {
        fn conv(v: &Value) -> Option<Item> {
            let id = v.get("id")?.as_str()?.to_string();
            match v.get("kind")?.as_str()? {
                "link" => Some(Item::Link { id, title: v.get("title").and_then(|t| t.as_str()).unwrap_or("").into(), url: v.get("url")?.as_str()?.into(), favicon: v.get("favicon").and_then(|f| f.as_str()).map(String::from) }),
                "folder" => Some(Item::Folder { id, title: v.get("name").and_then(|t| t.as_str()).unwrap_or("").into(), items: v.get("items").and_then(|i| i.as_array()).map(|a| a.iter().filter_map(conv).collect()).unwrap_or_default() }),
                _ => None,
            }
        }
        Tree { bar: list.as_array().map(|a| a.iter().filter_map(conv).collect()).unwrap_or_default() }
    }

    pub fn to_signet(&self) -> Value {
        fn conv(it: &Item) -> Value {
            match it {
                Item::Link { id, title, url, favicon } => {
                    let mut v = json!({ "kind": "link", "id": id, "title": title, "url": url });
                    if let Some(f) = favicon {
                        v["favicon"] = json!(f);
                    }
                    v
                }
                Item::Folder { id, title, items } => json!({ "kind": "folder", "id": id, "name": title, "items": items.iter().map(conv).collect::<Vec<_>>() }),
            }
        }
        Value::Array(self.bar.iter().map(conv).collect())
    }

    fn node(&self, id: &str, deep: bool) -> Option<Value> {
        match id {
            ROOT => Some(root_json(ROOT, "", None, None, deep.then(|| self.top_nodes(true)))),
            BAR => Some(root_json(BAR, "Bookmarks bar", Some(0), Some("bookmarks-bar"), deep.then(|| self.bar.iter().enumerate().map(|(i, c)| node_json(c, BAR, i, true)).collect()))),
            OTHER => Some(root_json(OTHER, "Other bookmarks", Some(1), Some("other"), deep.then(Vec::new))),
            _ => {
                let (parent, index) = locate(&self.bar, BAR, id)?;
                find(&self.bar, id).map(|it| node_json(it, &parent, index, deep))
            }
        }
    }

    fn top_nodes(&self, deep: bool) -> Vec<Value> {
        vec![self.node(BAR, deep).unwrap_or_default(), self.node(OTHER, deep).unwrap_or_default()]
    }

    fn exists_folder(&self, id: &str) -> bool {
        id == BAR || find(&self.bar, id).is_some_and(|i| matches!(i, Item::Folder { .. }))
    }

    /// Runs `bookmarks.<name>`; `new_id` makes ids for created items.
    pub fn call(&mut self, method: &str, args: &[Value], new_id: &mut dyn FnMut() -> String) -> ApiResult<Outcome> {
        let name = method.strip_prefix("bookmarks.").unwrap_or(method);
        let one = |result: Value| Outcome { result, ..Default::default() };
        match name {
            "getTree" => Ok(one(json!([self.node(ROOT, true).unwrap_or_default()]))),
            "getSubTree" => {
                let id = id_arg(method, args)?;
                Ok(one(json!([self.node(&id, true).ok_or_else(|| ApiError::new(NO_ID))?])))
            }
            "get" => {
                let ids: Vec<String> = match args.first() {
                    Some(Value::String(s)) => vec![s.clone()],
                    Some(Value::Array(a)) if !a.is_empty() && a.iter().all(|v| v.is_string()) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
                    _ => return Err(invocation_error(method, "string or array idOrIdList, function callback", "idOrIdList", "Value did not match any choice.")),
                };
                let mut out = Vec::new();
                for id in ids {
                    out.push(self.node(&id, false).ok_or_else(|| ApiError::new(NO_ID))?);
                }
                Ok(one(Value::Array(out)))
            }
            "getChildren" => {
                let id = id_arg(method, args)?;
                match id.as_str() {
                    ROOT => Ok(one(Value::Array(self.top_nodes(false)))),
                    OTHER => Ok(one(json!([]))),
                    _ => {
                        let list: &[Item] = if id == BAR { &self.bar } else { find(&self.bar, &id).ok_or_else(|| ApiError::new(NO_ID))?.children() };
                        Ok(one(Value::Array(list.iter().enumerate().map(|(i, c)| node_json(c, &id, i, false)).collect())))
                    }
                }
            }
            "getRecent" => {
                let n = match args.first().and_then(|v| v.as_f64()) {
                    Some(n) if n >= 1.0 => n as usize,
                    Some(_) => return Err(invocation_error(method, "integer numberOfItems, function callback", "numberOfItems", "Value must be at least 1.")),
                    None => return Err(invocation_error(method, "integer numberOfItems, function callback", "numberOfItems", "Invalid type: expected integer.")),
                };
                let mut links = Vec::new();
                collect_links(&self.bar, BAR, &mut links);
                links.reverse();
                Ok(one(Value::Array(links.into_iter().take(n).map(|(it, p, i)| node_json(it, &p, i, false)).collect())))
            }
            "search" => self.search(method, args).map(one),
            "create" => self.create(method, args, new_id),
            "move" => self.move_item(method, args),
            "update" => self.update(method, args),
            "remove" | "removeTree" => self.remove(method, args, name == "removeTree"),
            _ => Err(ApiError::new(format!("Unknown Extension API - {method}"))),
        }
    }

    fn search(&self, method: &str, args: &[Value]) -> ApiResult<Value> {
        let sig = "string or object query, function callback";
        let (query, url, title) = match args.first() {
            Some(Value::String(q)) => (Some(q.clone()), None, None),
            Some(Value::Object(o)) => (opt_str(o, "query", method, sig, "query")?, opt_str(o, "url", method, sig, "query")?, opt_str(o, "title", method, sig, "query")?),
            _ => return Err(invocation_error(method, sig, "query", "Value did not match any choice.")),
        };
        let words: Vec<String> = query.unwrap_or_default().split_whitespace().map(|w| w.to_lowercase()).collect();
        let want_url = url.as_deref().and_then(norm_url).or(url.clone());
        let mut hits = Vec::new();
        fn walk(list: &[Item], parent: &str, f: &mut dyn FnMut(&Item, &str, usize)) {
            for (i, it) in list.iter().enumerate() {
                f(it, parent, i);
                walk(it.children(), it.id(), f);
            }
        }
        walk(&self.bar, BAR, &mut |it, p, i| {
            let u = match it {
                Item::Link { url, .. } => Some(url.as_str()),
                _ => None,
            };
            let hay = format!("{} {}", it.title().to_lowercase(), u.unwrap_or("").to_lowercase());
            let ok_words = words.iter().all(|w| hay.contains(w));
            let ok_url = want_url.as_ref().is_none_or(|w| u.is_some_and(|x| x == w || norm_url(x).as_deref() == Some(w.as_str())));
            let ok_title = title.as_ref().is_none_or(|t| it.title() == t);
            if ok_words && ok_url && ok_title {
                hits.push(node_json(it, p, i, false));
            }
        });
        Ok(Value::Array(hits))
    }

    fn create(&mut self, method: &str, args: &[Value], new_id: &mut dyn FnMut() -> String) -> ApiResult<Outcome> {
        let sig = "object bookmark, function callback";
        let o = object_arg(args, 0, method, sig, "bookmark")?;
        let parent = opt_str(o, "parentId", method, sig, "bookmark")?.unwrap_or_else(|| BAR.into());
        let title = opt_str(o, "title", method, sig, "bookmark")?.unwrap_or_default();
        let url = opt_str(o, "url", method, sig, "bookmark")?;
        let index = opt_f64(o, "index", method, sig, "bookmark")?;
        if parent == ROOT || parent == OTHER {
            return Err(ApiError::new(if parent == ROOT { ROOT_LOCKED } else { "Other bookmarks cannot hold bookmarks in Signet." }));
        }
        if !self.exists_folder(&parent) {
            return Err(ApiError::new(if find(&self.bar, &parent).is_some() { "Parent is not a folder." } else { NO_PARENT }));
        }
        let url = match url {
            Some(u) => Some(norm_url(&u).ok_or_else(|| invalid_url(&u))?),
            None => None,
        };
        let id = new_id();
        let item = match url {
            Some(url) => Item::Link { id: id.clone(), title, url, favicon: None },
            None => Item::Folder { id: id.clone(), title, items: vec![] },
        };
        let list = list_of(&mut self.bar, &parent).ok_or_else(|| ApiError::new(NO_PARENT))?;
        let at = match index {
            Some(i) if i < 0.0 || i as usize > list.len() => return Err(ApiError::new(OUT_OF_BOUNDS)),
            Some(i) => i as usize,
            None => list.len(),
        };
        let node = node_json(&item, &parent, at, false);
        list.insert(at, item);
        Ok(Outcome { result: node.clone(), events: vec![("bookmarks.onCreated".into(), vec![json!(id), node])], changed: true })
    }

    fn move_item(&mut self, method: &str, args: &[Value]) -> ApiResult<Outcome> {
        let id = id_arg(method, args)?;
        let sig = "string id, object destination, function callback";
        let dest = object_arg(args, 1, method, sig, "destination")?;
        let parent_arg = opt_str(dest, "parentId", method, sig, "destination")?;
        let index = opt_f64(dest, "index", method, sig, "destination")?;
        if [ROOT, BAR, OTHER].contains(&id.as_str()) {
            return Err(ApiError::new(ROOT_LOCKED));
        }
        let (old_parent, old_index) = locate(&self.bar, BAR, &id).ok_or_else(|| ApiError::new(NO_ID))?;
        let parent = parent_arg.unwrap_or_else(|| old_parent.clone());
        if parent == ROOT || parent == OTHER {
            return Err(ApiError::new(if parent == ROOT { ROOT_LOCKED } else { "Other bookmarks cannot hold bookmarks in Signet." }));
        }
        if !self.exists_folder(&parent) {
            return Err(ApiError::new(NO_PARENT));
        }
        if parent == id || is_descendant(&self.bar, &id, &parent) {
            return Err(ApiError::new("Can't move a folder to be a child of itself or its descendants."));
        }
        let target_len = list_of(&mut self.bar, &parent).map(|l| l.len()).unwrap_or(0);
        let mut at = match index {
            Some(i) if i < 0.0 || i as usize > target_len => return Err(ApiError::new(OUT_OF_BOUNDS)),
            Some(i) => i as usize,
            None => target_len,
        };
        let same = parent == old_parent;
        // Chrome counts the index before the item leaves its old place.
        if same && (at == old_index || at == old_index + 1) {
            let node = self.node(&id, false).unwrap_or_default();
            return Ok(Outcome { result: node, ..Default::default() });
        }
        if same && at > old_index {
            at -= 1;
        }
        let item = list_of(&mut self.bar, &old_parent).map(|l| l.remove(old_index)).ok_or_else(|| ApiError::new(NO_ID))?;
        let list = list_of(&mut self.bar, &parent).ok_or_else(|| ApiError::new(NO_PARENT))?;
        let at = at.min(list.len());
        list.insert(at, item);
        let node = self.node(&id, false).unwrap_or_default();
        let info = json!({ "parentId": parent, "index": at, "oldParentId": old_parent, "oldIndex": old_index });
        Ok(Outcome { result: node, events: vec![("bookmarks.onMoved".into(), vec![json!(id), info])], changed: true })
    }

    fn update(&mut self, method: &str, args: &[Value]) -> ApiResult<Outcome> {
        let id = id_arg(method, args)?;
        let sig = "string id, object changes, function callback";
        let ch = object_arg(args, 1, method, sig, "changes")?;
        let title = opt_str(ch, "title", method, sig, "changes")?;
        let url = opt_str(ch, "url", method, sig, "changes")?;
        if [ROOT, BAR, OTHER].contains(&id.as_str()) {
            return Err(ApiError::new(ROOT_LOCKED));
        }
        let (parent, _) = locate(&self.bar, BAR, &id).ok_or_else(|| ApiError::new(NO_ID))?;
        let url = match url {
            Some(u) => Some(norm_url(&u).ok_or_else(|| invalid_url(&u))?),
            None => None,
        };
        let list = list_of(&mut self.bar, &parent).ok_or_else(|| ApiError::new(NO_ID))?;
        let item = list.iter_mut().find(|i| i.id() == id).ok_or_else(|| ApiError::new(NO_ID))?;
        let mut info = Map::new();
        match item {
            Item::Link { title: t, url: u, favicon, .. } => {
                if let Some(nt) = title {
                    *t = nt;
                }
                if let Some(nu) = url {
                    if *u != nu {
                        *favicon = None;
                    }
                    *u = nu;
                }
                info.insert("title".into(), json!(t));
                info.insert("url".into(), json!(u));
            }
            Item::Folder { title: t, .. } => {
                if url.is_some() {
                    return Err(ApiError::new("Can't set the URL of a folder."));
                }
                if let Some(nt) = title {
                    *t = nt;
                }
                info.insert("title".into(), json!(t));
            }
        }
        let node = self.node(&id, false).unwrap_or_default();
        Ok(Outcome { result: node, events: vec![("bookmarks.onChanged".into(), vec![json!(id), Value::Object(info)])], changed: true })
    }

    fn remove(&mut self, method: &str, args: &[Value], recursive: bool) -> ApiResult<Outcome> {
        let id = id_arg(method, args)?;
        if [ROOT, BAR, OTHER].contains(&id.as_str()) {
            return Err(ApiError::new(ROOT_LOCKED));
        }
        let (parent, index) = locate(&self.bar, BAR, &id).ok_or_else(|| ApiError::new(NO_ID))?;
        if !recursive && !find(&self.bar, &id).map(|i| i.children().is_empty()).unwrap_or(true) {
            return Err(ApiError::new("Can't remove non-empty folder (use recursive removal instead)."));
        }
        let node = self.node(&id, true).unwrap_or_default();
        list_of(&mut self.bar, &parent).map(|l| l.remove(index));
        let info = json!({ "parentId": parent, "index": index, "node": node });
        Ok(Outcome { result: Value::Null, events: vec![("bookmarks.onRemoved".into(), vec![json!(id), info])], changed: true })
    }
}

/// Events for the changes between two states of the tree (edits made outside the extension API): created, removed, changed
/// and moved items, in that order.
pub fn diff(old: &Tree, new: &Tree) -> Vec<(String, Vec<Value>)> {
    fn flat<'a>(list: &'a [Item], parent: &str, out: &mut Vec<(&'a Item, String, usize)>) {
        for (i, it) in list.iter().enumerate() {
            out.push((it, parent.to_string(), i));
            flat(it.children(), it.id(), out);
        }
    }
    let (mut a, mut b) = (Vec::new(), Vec::new());
    flat(&old.bar, BAR, &mut a);
    flat(&new.bar, BAR, &mut b);
    let mut ev = Vec::new();
    for (it, p, i) in &b {
        if !a.iter().any(|(o, _, _)| o.id() == it.id()) {
            ev.push(("bookmarks.onCreated".to_string(), vec![json!(it.id()), node_json(it, p, *i, false)]));
        }
    }
    for (it, p, i) in &a {
        if !b.iter().any(|(n, _, _)| n.id() == it.id()) {
            ev.push(("bookmarks.onRemoved".to_string(), vec![json!(it.id()), json!({ "parentId": p, "index": i, "node": node_json(it, p, *i, false) })]));
        }
    }
    for (n, np, ni) in &b {
        let Some((o, op, oi)) = a.iter().find(|(o, _, _)| o.id() == n.id()) else { continue };
        let url = |x: &Item| if let Item::Link { url, .. } = x { Some(url.clone()) } else { None };
        if o.title() != n.title() || url(o) != url(n) {
            let mut info = serde_json::Map::new();
            info.insert("title".into(), json!(n.title()));
            if let Some(u) = url(n) {
                info.insert("url".into(), json!(u));
            }
            ev.push(("bookmarks.onChanged".to_string(), vec![json!(n.id()), Value::Object(info)]));
        }
        if np != op || ni != oi {
            ev.push(("bookmarks.onMoved".to_string(), vec![json!(n.id()), json!({ "parentId": np, "index": ni, "oldParentId": op, "oldIndex": oi })]));
        }
    }
    ev
}

fn id_arg(method: &str, args: &[Value]) -> ApiResult<String> {
    match args.first() {
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err(invocation_error(method, "string id, function callback", "id", "Invalid type: expected string.")),
    }
}

fn collect_links<'a>(list: &'a [Item], parent: &str, out: &mut Vec<(&'a Item, String, usize)>) {
    for (i, it) in list.iter().enumerate() {
        match it {
            Item::Link { .. } => out.push((it, parent.to_string(), i)),
            Item::Folder { id, items, .. } => collect_links(items, id, out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> impl FnMut() -> String {
        let mut n = 0;
        move || {
            n += 1;
            format!("n{n}")
        }
    }

    fn sample() -> Tree {
        Tree::from_signet(&json!([
            { "kind": "link", "id": "a", "title": "Alpha", "url": "https://a.com/" },
            { "kind": "folder", "id": "f", "name": "Folder", "items": [ { "kind": "link", "id": "b", "title": "Beta", "url": "https://b.com/", "favicon": "x" } ] },
            { "kind": "link", "id": "c", "title": "Gamma", "url": "https://c.com/" }
        ]))
    }

    fn run(t: &mut Tree, m: &str, a: Value) -> ApiResult<Outcome> {
        t.call(m, a.as_array().map(|v| v.as_slice()).unwrap_or(&[]), &mut ids())
    }

    #[test]
    fn signet_round_trip_keeps_favicons() {
        let t = sample();
        assert_eq!(Tree::from_signet(&t.to_signet()), t);
        assert_eq!(t.to_signet()[1]["items"][0]["favicon"], json!("x"));
    }

    #[test]
    fn get_tree_has_the_chrome_roots() {
        let mut t = sample();
        let r = run(&mut t, "bookmarks.getTree", json!([])).unwrap().result;
        let root = &r[0];
        assert_eq!(root["id"], json!("0"));
        assert_eq!(root["children"][0]["folderType"], json!("bookmarks-bar"));
        assert_eq!(root["children"][1]["id"], json!("2"));
        assert_eq!(root["children"][0]["children"][1]["children"][0]["parentId"], json!("f"));
    }

    #[test]
    fn get_children_and_errors() {
        let mut t = sample();
        let r = run(&mut t, "bookmarks.getChildren", json!(["f"])).unwrap().result;
        assert_eq!(r[0]["url"], json!("https://b.com/"));
        assert!(r[0].get("children").is_none());
        assert_eq!(run(&mut t, "bookmarks.get", json!(["zz"])).unwrap_err().0, "Can't find bookmark for id.");
    }

    #[test]
    fn create_checks_parent_index_and_url() {
        let mut t = sample();
        let o = run(&mut t, "bookmarks.create", json!([{ "parentId": "f", "title": "N", "url": "https://n.com", "index": 0 }])).unwrap();
        assert_eq!(o.result["index"], json!(0));
        assert_eq!(o.result["url"], json!("https://n.com/"));
        assert_eq!(o.events[0].0, "bookmarks.onCreated");
        assert_eq!(run(&mut t, "bookmarks.create", json!([{ "parentId": "f", "index": 9 }])).unwrap_err().0, "Index out of bounds.");
        assert_eq!(run(&mut t, "bookmarks.create", json!([{ "parentId": "nope" }])).unwrap_err().0, "Can't find parent bookmark for id.");
        assert_eq!(run(&mut t, "bookmarks.create", json!([{ "parentId": "a" }])).unwrap_err().0, "Parent is not a folder.");
        assert!(run(&mut t, "bookmarks.create", json!([{ "url": "not a url" }])).unwrap_err().0.starts_with("Invalid URL"));
        let f = run(&mut t, "bookmarks.create", json!([{ "title": "Dir" }])).unwrap().result;
        assert!(f.get("url").is_none());
    }

    #[test]
    fn move_follows_chrome_index_rules_and_blocks_cycles() {
        let mut t = sample();
        let o = run(&mut t, "bookmarks.move", json!(["a", { "index": 3 }])).unwrap();
        assert_eq!(o.result["index"], json!(2));
        assert_eq!(o.events[0].1[1]["oldIndex"], json!(0));
        assert_eq!(run(&mut t, "bookmarks.move", json!(["f", { "parentId": "f" }])).unwrap_err().0, "Can't move a folder to be a child of itself or its descendants.");
        assert_eq!(run(&mut t, "bookmarks.move", json!(["1", { "index": 0 }])).unwrap_err().0, "Can't modify the root bookmark folders.");
    }

    #[test]
    fn update_and_remove() {
        let mut t = sample();
        let o = run(&mut t, "bookmarks.update", json!(["a", { "title": "New" }])).unwrap();
        assert_eq!(o.events[0].1[1]["title"], json!("New"));
        assert!(run(&mut t, "bookmarks.update", json!(["f", { "url": "https://x.com" }])).is_err());
        assert_eq!(run(&mut t, "bookmarks.remove", json!(["f"])).unwrap_err().0, "Can't remove non-empty folder (use recursive removal instead).");
        let o = run(&mut t, "bookmarks.removeTree", json!(["f"])).unwrap();
        assert_eq!(o.events[0].1[1]["node"]["children"][0]["id"], json!("b"));
        assert_eq!(t.bar.len(), 2);
        assert!(run(&mut t, "bookmarks.remove", json!(["c"])).is_ok());
    }

    #[test]
    fn search_and_recent() {
        let mut t = sample();
        assert_eq!(run(&mut t, "bookmarks.search", json!(["alp"])).unwrap().result.as_array().map(|a| a.len()), Some(1));
        assert_eq!(run(&mut t, "bookmarks.search", json!([{ "url": "https://b.com" }])).unwrap().result[0]["id"], json!("b"));
        assert_eq!(run(&mut t, "bookmarks.search", json!([{ "title": "Folder" }])).unwrap().result[0]["id"], json!("f"));
        let r = run(&mut t, "bookmarks.getRecent", json!([2])).unwrap().result;
        assert_eq!(r[0]["id"], json!("c"));
        assert_eq!(r.as_array().map(|a| a.len()), Some(2));
        assert!(run(&mut t, "bookmarks.getRecent", json!([0])).is_err());
    }

    #[test]
    fn diff_reports_outside_edits() {
        let old = sample();
        let mut new = sample();
        run(&mut new, "bookmarks.update", json!(["a", { "title": "Renamed" }])).unwrap();
        run(&mut new, "bookmarks.remove", json!(["c"])).unwrap();
        run(&mut new, "bookmarks.create", json!([{ "title": "N", "url": "https://n.com" }])).unwrap();
        let names: Vec<_> = diff(&old, &new).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["bookmarks.onCreated", "bookmarks.onRemoved", "bookmarks.onChanged"]);
        assert!(diff(&old, &old).is_empty());
        let mut moved = sample();
        run(&mut moved, "bookmarks.move", json!(["c", { "index": 0 }])).unwrap();
        assert!(diff(&old, &moved).iter().any(|(n, _)| n == "bookmarks.onMoved"));
    }

    #[test]
    fn sub_tree() {
        let mut t = sample();
        let r = run(&mut t, "bookmarks.getSubTree", json!(["f"])).unwrap().result;
        assert_eq!(r[0]["children"][0]["id"], json!("b"));
    }
}
