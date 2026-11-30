//! `chrome.omnibox` model: the description markup, suggestion lists and the one keyword session the address bar can have.
//! The address bar drives the session through `ExtensionHost::omnibox_*` (see `surfaces.rs`); this file holds only data.

use serde_json::Value;
use std::collections::HashMap;

/// Style of a piece of a suggestion description. Tags nest, so more than one can apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SpanStyle {
    pub url: bool,
    pub matched: bool,
    pub dim: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: SpanStyle,
}

/// Parses `<url>`, `<match>` and `<dim>` markup. Unknown tags are dropped, text between them is kept; `&lt; &gt; &amp; &quot; &apos;`
/// are decoded. A broken tag (`<` without `>`) is kept as text, like a forgiving parser does.
pub fn parse_description(markup: &str) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    let mut style = SpanStyle::default();
    let mut stack: Vec<&str> = Vec::new();
    let mut buf = String::new();
    let mut rest = markup;
    let flush = |buf: &mut String, style: SpanStyle, spans: &mut Vec<Span>| {
        if !buf.is_empty() {
            let text = decode_entities(buf);
            match spans.last_mut() {
                Some(last) if last.style == style => last.text.push_str(&text),
                _ => spans.push(Span { text, style }),
            }
            buf.clear();
        }
    };
    while let Some(i) = rest.find('<') {
        buf.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find('>') else {
            buf.push('<');
            rest = after;
            continue;
        };
        let tag = after[..j].trim();
        let (closing, name) = match tag.strip_prefix('/') {
            Some(n) => (true, n.trim()),
            None => (false, tag),
        };
        if let Some(known) = ["url", "match", "dim"].into_iter().find(|k| *k == name) {
            flush(&mut buf, style, &mut spans);
            if closing {
                if let Some(pos) = stack.iter().rposition(|s| *s == known) {
                    stack.remove(pos);
                }
            } else {
                stack.push(known);
            }
            style = SpanStyle { url: stack.contains(&"url"), matched: stack.contains(&"match"), dim: stack.contains(&"dim") };
        }
        rest = &after[j + 1..];
    }
    buf.push_str(rest);
    flush(&mut buf, style, &mut spans);
    spans
}

fn decode_entities(s: &str) -> String {
    // `&amp;` last so `&amp;lt;` stays `&lt;`.
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// Description with the markup removed.
pub fn plain_text(markup: &str) -> String {
    parse_description(markup).into_iter().map(|s| s.text).collect()
}

/// One row below the address bar.
#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    /// What `onInputEntered` receives when the row is chosen.
    pub content: String,
    pub description: Vec<Span>,
    pub deletable: bool,
}

/// `suggestResults`: objects with a non empty `content` and a `description`. Invalid entries are dropped. At most 5, like the
/// address bar shows.
pub fn parse_suggestions(list: &Value) -> Vec<Suggestion> {
    let Some(items) = list.as_array() else { return vec![] };
    items
        .iter()
        .filter_map(|r| {
            let content = r.get("content")?.as_str().filter(|c| !c.is_empty())?.to_string();
            let description = parse_description(r.get("description")?.as_str()?);
            Some(Suggestion { content, description, deletable: r.get("deletable").and_then(|d| d.as_bool()).unwrap_or(false) })
        })
        .take(MAX_SUGGESTIONS)
        .collect()
}

pub const MAX_SUGGESTIONS: usize = 5;

/// Prefix of the command bar actions that stand for omnibox rows (`ext-omnibox:<content>`).
pub const ACTION_PREFIX: &str = "ext-omnibox:";

/// How the user chose the row (`omnibox.OnInputEnteredDisposition`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    CurrentTab,
    NewForegroundTab,
    NewBackgroundTab,
}

impl Disposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Disposition::CurrentTab => "currentTab",
            Disposition::NewForegroundTab => "newForegroundTab",
            Disposition::NewBackgroundTab => "newBackgroundTab",
        }
    }
}

/// The address bar is in keyword mode for an extension.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub ext: String,
    pub text: String,
    /// Id of the last `onInputChanged`; older answers are ignored.
    pub request_id: u64,
    pub suggestions: Vec<Suggestion>,
}

#[derive(Default)]
pub struct Omnibox {
    /// `setDefaultSuggestion` descriptions (markup), per extension. Kept in memory like Chrome keeps them per session.
    default: HashMap<String, String>,
    session: Option<Session>,
    next_request: u64,
    changed: bool,
}

impl Omnibox {
    pub fn set_default(&mut self, ext: &str, description: &str) {
        self.default.insert(ext.to_string(), description.to_string());
        self.changed = true;
    }

    pub fn default_description(&self, ext: &str) -> Option<&str> {
        self.default.get(ext).map(String::as_str)
    }

    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    /// True once after the visible state changed.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// Enters keyword mode. A session of another extension ends first (the caller raises its `onInputCancelled`).
    pub fn start(&mut self, ext: &str) -> Option<String> {
        let previous = self.session.take().map(|s| s.ext).filter(|e| e != ext);
        self.session = Some(Session { ext: ext.to_string(), text: String::new(), request_id: 0, suggestions: vec![] });
        self.changed = true;
        previous
    }

    /// New text: returns the id the extension must answer with, None without a session for `ext`.
    pub fn change(&mut self, ext: &str, text: &str) -> Option<u64> {
        self.next_request += 1;
        let id = self.next_request;
        let s = self.session.as_mut().filter(|s| s.ext == ext)?;
        s.text = text.to_string();
        s.request_id = id;
        s.suggestions.clear();
        self.changed = true;
        Some(id)
    }

    /// `sendSuggestions` / the `suggest` callback. Stale answers (an older text) are refused.
    pub fn suggestions(&mut self, ext: &str, request_id: u64, list: Vec<Suggestion>) -> bool {
        match self.session.as_mut().filter(|s| s.ext == ext && s.request_id == request_id) {
            Some(s) => {
                s.suggestions = list;
                self.changed = true;
                true
            }
            None => false,
        }
    }

    pub fn remove_suggestion(&mut self, content: &str) {
        if let Some(s) = self.session.as_mut() {
            s.suggestions.retain(|r| r.content != content);
            self.changed = true;
        }
    }

    /// Leaves keyword mode; returns the extension that had the session.
    pub fn end(&mut self) -> Option<String> {
        let s = self.session.take();
        self.changed |= s.is_some();
        s.map(|s| s.ext)
    }

    pub fn forget_extension(&mut self, ext: &str) {
        self.default.remove(ext);
        if self.session.as_ref().is_some_and(|s| s.ext == ext) {
            self.session = None;
            self.changed = true;
        }
    }
}

/// The keyword typed in the address bar, if `input` starts with one followed by a space: `(keyword, rest)`.
/// `keywords` are the manifest keywords. The match is case sensitive like Chrome's, and needs the separator.
pub fn match_keyword<'a>(input: &'a str, keywords: &[(String, String)]) -> Option<(String, &'a str)> {
    let (first, rest) = input.split_once(' ')?;
    keywords.iter().find(|(k, _)| k == first).map(|(_, ext)| (ext.clone(), rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn st(url: bool, matched: bool, dim: bool) -> SpanStyle {
        SpanStyle { url, matched, dim }
    }

    #[test]
    fn markup_gives_styled_spans_and_decodes_entities() {
        let s = parse_description("Open <match>rust</match> in <url>docs.rs</url> &amp; <dim>more &lt;b&gt;</dim>");
        let got: Vec<(&str, SpanStyle)> = s.iter().map(|p| (p.text.as_str(), p.style)).collect();
        assert_eq!(
            got,
            [("Open ", st(false, false, false)), ("rust", st(false, true, false)), (" in ", st(false, false, false)), ("docs.rs", st(true, false, false)), (" & ", st(false, false, false)), ("more <b>", st(false, false, true))]
        );
        assert_eq!(plain_text("<match>a</match>b"), "ab");
    }

    #[test]
    fn nested_unknown_and_broken_tags_do_not_lose_text() {
        let s = parse_description("<match><dim>x</dim></match><b>y</b> 1 < 2");
        assert_eq!(s[0].style, st(false, true, true));
        assert_eq!(plain_text("<match><dim>x</dim></match><b>y</b> 1 < 2"), "xy 1 < 2");
        assert_eq!(plain_text("&amp;lt;"), "&lt;");
        assert!(parse_description("").is_empty());
    }

    #[test]
    fn suggestions_are_validated_and_capped() {
        let list = json!([
            { "content": "a", "description": "<match>a</match>" }, { "content": "", "description": "x" }, { "description": "x" }, { "content": "b" },
            { "content": "c", "description": "c", "deletable": true }, { "content": "d", "description": "d" }, { "content": "e", "description": "e" },
            { "content": "f", "description": "f" }, { "content": "g", "description": "g" }
        ]);
        let got = parse_suggestions(&list);
        assert_eq!(got.iter().map(|s| s.content.as_str()).collect::<Vec<_>>(), ["a", "c", "d", "e", "f"]);
        assert!(got[1].deletable && !got[0].deletable);
        assert!(parse_suggestions(&json!("x")).is_empty());
    }

    #[test]
    fn a_session_ignores_stale_answers_and_other_extensions() {
        let mut o = Omnibox::default();
        assert_eq!(o.start("a"), None);
        let first = o.change("a", "ru").expect("id");
        let second = o.change("a", "rus").expect("id");
        let row = vec![Suggestion { content: "x".into(), description: vec![], deletable: false }];
        assert!(!o.suggestions("a", first, row.clone()), "an answer for older text is stale");
        assert!(!o.suggestions("b", second, row.clone()));
        assert!(o.suggestions("a", second, row));
        assert_eq!(o.session().map(|s| s.suggestions.len()), Some(1));
        o.remove_suggestion("x");
        assert_eq!(o.session().map(|s| s.suggestions.len()), Some(0));
        // Changing the text drops the old rows; another extension takes over.
        assert_eq!(o.start("b"), Some("a".to_string()));
        assert_eq!(o.change("a", "t"), None);
        assert_eq!(o.end(), Some("b".to_string()));
        assert!(o.session().is_none() && o.end().is_none());
    }

    #[test]
    fn keyword_needs_the_separator_and_an_exact_match() {
        let kws = vec![("gh".to_string(), "ext1".to_string()), ("yt".to_string(), "ext2".to_string())];
        assert_eq!(match_keyword("gh rust", &kws), Some(("ext1".to_string(), "rust")));
        assert_eq!(match_keyword("gh ", &kws), Some(("ext1".to_string(), "")));
        assert_eq!(match_keyword("gh", &kws), None);
        assert_eq!(match_keyword("ghx rust", &kws), None);
        assert_eq!(match_keyword("GH rust", &kws), None);
    }

    #[test]
    fn default_suggestion_and_forget() {
        let mut o = Omnibox::default();
        o.set_default("a", "Search <match>%s</match>");
        assert_eq!(o.default_description("a"), Some("Search <match>%s</match>"));
        assert!(o.take_changed() && !o.take_changed());
        o.start("a");
        o.forget_extension("a");
        assert!(o.default_description("a").is_none() && o.session().is_none());
    }
}
