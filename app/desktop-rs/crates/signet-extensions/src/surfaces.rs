//! The browser UI surfaces of extensions: toolbar icons set with `setIcon`, `pageAction` visibility, the side panel and the
//! omnibox keyword session. The state lives here (`Surfaces`, one per host); the `impl ExtensionHost` block at the end is
//! what the app reads and drives. The `chrome.*` entry points are in `api/{action,page_action,side_panel,omnibox}.rs`.

use crate::action::png_icons;
use crate::common::{ApiError, ApiResult, Emitter};
use crate::host::{Effect, ExtensionHost};
use crate::manifest_ui::{button_kind, ButtonKind, UiManifest};
use crate::omnibox::{self, Disposition, Omnibox, Suggestion};
use crate::sidepanel::{Scope, SidePanels, Visible};
use crate::urlmatch::extension_file_path;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// One icon image of a button.
#[derive(Debug, Clone, PartialEq)]
pub enum IconRef {
    /// A file of the extension (`setIcon({path})`).
    File(PathBuf),
    /// Encoded PNG (`setIcon({imageData})`).
    Png(Vec<u8>),
}

/// Icons by size in pixels (0: one image for every size).
pub type IconSet = Vec<(u32, IconRef)>;

/// The icon to draw at `want` pixels: the smallest one that is big enough, else the biggest.
pub fn pick_icon(set: &IconSet, want: u32) -> Option<&IconRef> {
    set.iter().filter(|(s, _)| *s == 0 || *s >= want).min_by_key(|(s, _)| *s).or_else(|| set.iter().max_by_key(|(s, _)| *s)).map(|(_, r)| r)
}

/// `setIcon` details to icons: `path` is a string or `{size: path}`, resolved inside the extension and required to exist;
/// `imageData` is turned into PNG. `path` wins when both are given, like in Chrome.
pub fn icons_from_details(dir: &std::path::Path, ext: &str, details: &Value) -> ApiResult<IconSet> {
    let missing = || ApiError::new("Either the path or imageData property must be specified.");
    let file = |size: u32, p: &str| -> ApiResult<(u32, IconRef)> {
        match extension_file_path(dir, ext, p) {
            Some(f) if f.is_file() => Ok((size, IconRef::File(f))),
            _ => Err(ApiError::new(format!("Could not load action icon '{p}'."))),
        }
    };
    let mut set: IconSet = Vec::new();
    match details.get("path").filter(|p| !p.is_null()) {
        Some(Value::String(p)) => set.push(file(0, p)?),
        Some(Value::Object(o)) => {
            for (k, p) in o {
                let p = p.as_str().ok_or_else(|| ApiError::new("Invalid value for argument 1. Property 'path': Expected string."))?;
                set.push(file(k.parse().unwrap_or(0), p)?);
            }
        }
        Some(_) => return Err(ApiError::new("Invalid value for argument 1. Property 'path': Expected string or object.")),
        None => {
            let data = details.get("imageData").filter(|d| !d.is_null()).ok_or_else(missing)?;
            for (size, url) in png_icons(data)? {
                let bytes = url.strip_prefix("data:image/png;base64,").and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok()).ok_or_else(|| ApiError::new("Invalid image data."))?;
                set.push((size.parse().unwrap_or(0), IconRef::Png(bytes)));
            }
        }
    }
    set.sort_by_key(|(s, _)| *s);
    Ok(set)
}

#[derive(Default)]
struct IconSlots {
    global: Option<IconSet>,
    tabs: HashMap<i64, IconSet>,
}

#[derive(Default)]
pub struct Surfaces {
    icons: HashMap<String, IconSlots>,
    page_shown: HashMap<String, HashSet<i64>>,
    pub(crate) omnibox: Omnibox,
    pub(crate) side: SidePanels,
    /// Which side of the window the sidebar area is on (`sidePanel.getLayout`).
    side_of_window: Option<&'static str>,
}

impl Surfaces {
    pub fn set_icons(&mut self, ext: &str, tab: Option<i64>, set: IconSet) {
        let slots = self.icons.entry(ext.to_string()).or_default();
        match tab {
            Some(t) => {
                slots.tabs.insert(t, set);
            }
            None => slots.global = Some(set),
        }
    }

    /// The tab's icons, else the global ones.
    pub fn icons(&self, ext: &str, tab: Option<i64>) -> Option<&IconSet> {
        let s = self.icons.get(ext)?;
        tab.and_then(|t| s.tabs.get(&t)).or(s.global.as_ref())
    }

    pub fn set_page_shown(&mut self, ext: &str, tab: i64, shown: bool) {
        let set = self.page_shown.entry(ext.to_string()).or_default();
        if shown {
            set.insert(tab);
        } else {
            set.remove(&tab);
        }
    }

    pub fn page_shown(&self, ext: &str, tab: i64) -> bool {
        self.page_shown.get(ext).is_some_and(|s| s.contains(&tab))
    }

    /// A tab navigated: a page action is shown for the page, not for the tab.
    pub fn tab_navigated(&mut self, tab: i64) -> bool {
        self.page_shown.values_mut().fold(false, |any, s| s.remove(&tab) | any)
    }

    pub fn tab_gone(&mut self, tab: i64) {
        self.tab_navigated(tab);
        for s in self.icons.values_mut() {
            s.tabs.remove(&tab);
        }
        self.side.forget_tab(tab);
    }

    pub fn forget_extension(&mut self, ext: &str) {
        self.icons.remove(ext);
        self.page_shown.remove(ext);
        self.omnibox.forget_extension(ext);
        self.side.forget_extension(ext);
    }
}

/// What the address bar draws while an extension keyword is active.
#[derive(Debug, Clone, PartialEq)]
pub struct OmniboxView {
    pub ext: String,
    pub ext_name: String,
    pub rows: Vec<OmniboxRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OmniboxRow {
    /// What `onInputEntered` gets (the typed text for the default row).
    pub content: String,
    pub description: Vec<omnibox::Span>,
    pub deletable: bool,
    pub is_default: bool,
}

/// A search engine an extension provides.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionEngine {
    pub id: String,
    pub name: String,
    pub keyword: String,
    /// Address with `%s`.
    pub template: String,
    pub suggest: Option<String>,
}

/// What a click on an extension's button does.
#[derive(Debug, Clone, PartialEq)]
pub enum ButtonClick {
    /// The side panel was toggled.
    Panel,
    Popup(String),
    /// Raise `onClicked`.
    Event,
}

impl ExtensionHost {
    pub fn ui_tab_gone(&mut self, tab: i64) {
        self.ui.tab_gone(tab);
    }

    pub(crate) fn ui_forget_extension(&mut self, ext: &str) {
        self.ui.forget_extension(ext);
    }

    /// The main frame of `tab` committed a navigation.
    pub(crate) fn ui_main_frame_committed(&mut self, tab: i64, fx: &mut Vec<Effect>) {
        if self.ui.tab_navigated(tab) {
            fx.push(Effect::ActionChanged { extension_id: String::new() });
        }
    }

    pub(crate) fn ui_manifest(&self, ext: &str) -> UiManifest {
        self.registry.get(ext).map(|i| UiManifest::parse(&i.manifest.raw)).unwrap_or_default()
    }

    // ---------------------------------------------------------------- manifest overrides

    /// Loaded extensions with their UI manifest keys, in registry order.
    fn ui_manifests(&self) -> Vec<(String, UiManifest)> {
        self.registry.enabled().filter(|i| self.active.contains(&i.id)).map(|i| (i.id.clone(), UiManifest::parse(&i.manifest.raw))).collect()
    }

    /// Page of an extension that replaces a Signet page (`history`, `newtab` or `bookmarks`), as a full URL. The first
    /// loaded extension that declares it wins.
    pub fn url_override(&self, kind: &str) -> Option<String> {
        self.ui_manifests().into_iter().find_map(|(id, m)| {
            let o = &m.overrides;
            let path = match kind {
                "history" => o.history.clone(),
                "newtab" => o.newtab.clone(),
                "bookmarks" => o.bookmarks.clone(),
                _ => None,
            }?;
            Some(format!("chrome-extension://{id}/{path}"))
        })
    }

    /// Where `target` (an address whose scheme an extension registered with `protocol_handlers`) goes instead.
    pub fn protocol_handler_url(&self, target: &str) -> Option<String> {
        let scheme = target.split_once(':').map(|(s, _)| s.to_ascii_lowercase())?;
        self.ui_manifests().into_iter().flat_map(|(_, m)| m.protocol_handlers).find(|h| h.protocol == scheme).map(|h| crate::manifest_ui::handler_url(&h, target))
    }

    /// Search engines the extensions provide (`chrome_settings_overrides.search_provider`), as command bar keyword engines.
    pub fn search_engines(&self) -> Vec<ExtensionEngine> {
        self.ui_manifests()
            .into_iter()
            .filter_map(|(id, m)| {
                let p = m.search_provider?;
                let keyword = p.keyword.trim().to_lowercase();
                (!keyword.is_empty() && !keyword.contains(char::is_whitespace)).then(|| ExtensionEngine {
                    // `custom-` plus the extension id (lowercase letters) is a valid custom engine id.
                    id: format!("custom-{id}"),
                    name: p.name.clone(),
                    keyword,
                    template: p.search_url.replace("{searchTerms}", "%s"),
                    suggest: p.suggest_url.as_ref().map(|u| u.replace("{searchTerms}", "%s")),
                })
            })
            .collect()
    }

    // ---------------------------------------------------------------- toolbar button

    /// Is the extension's button on the toolbar for `tab`? Action buttons always are; a page action only where it was shown.
    pub fn button_visible(&self, ext: &str, tab: Option<i64>) -> bool {
        match self.registry.get(ext).and_then(|i| button_kind(&i.manifest.raw)) {
            Some(ButtonKind::Page) => tab.is_some_and(|t| self.ui.page_shown(ext, t)),
            Some(ButtonKind::Browser) => true,
            None => false,
        }
    }

    /// The icon `setIcon` chose for the button, if any (otherwise the manifest's `default_icon` applies).
    pub fn button_icon(&self, ext: &str, tab: Option<i64>, want_px: u32) -> Option<IconRef> {
        pick_icon(self.ui.icons(ext, tab)?, want_px).cloned()
    }

    /// `action.getUserSettings`.
    pub(crate) fn is_on_toolbar(&self, ext: &str) -> bool {
        self.pinned.iter().any(|p| p == ext)
    }

    /// What a click on the button does for `tab`: the side panel when the extension asked for that, else popup, else event.
    pub fn button_click(&mut self, ext: &str, tab: Option<i64>, fx: &mut Vec<Effect>) -> ButtonClick {
        let has_panel = self.ui.side.resolve(ext, tab, self.side_default(ext).as_deref()).path.is_some();
        if self.ui.side.opens_on_action(ext) && has_panel {
            self.side_panel_toggle(ext);
            fx.push(Effect::ActionChanged { extension_id: ext.to_string() });
            return ButtonClick::Panel;
        }
        match self.popup_url(ext, tab) {
            Some(u) => ButtonClick::Popup(u),
            None => ButtonClick::Event,
        }
    }

    // ---------------------------------------------------------------- side panel

    /// Does `url` (a page of the extension) show one of its side panel pages while its panel is open?
    pub(crate) fn ui_is_side_panel_page(&self, ext: &str, url: &str) -> bool {
        if !self.ui.side.open_state().is_some_and(|o| o.ext == ext) {
            return false;
        }
        let Some(rest) = url.strip_prefix(&format!("chrome-extension://{ext}/")) else { return false };
        let path = rest.split(['?', '#']).next().unwrap_or("");
        self.ui.side.knows_path(ext, path, self.side_default(ext).as_deref())
    }

    fn side_default(&self, ext: &str) -> Option<String> {
        self.ui_manifest(ext).side_panel_default_path
    }

    /// Opens the panel of `ext`, or closes it when it is the one showing.
    pub fn side_panel_toggle(&mut self, ext: &str) {
        if self.ui.side.open_state().is_some_and(|o| o.ext == ext) {
            self.ui.side.close_any();
        } else {
            self.ui.side.open(ext, Scope::Window);
        }
    }

    /// Extension whose panel is open (shown or waiting for its tab).
    pub fn side_panel_open_extension(&self) -> Option<String> {
        self.ui.side.open_state().map(|o| o.ext.clone())
    }

    /// The user closed the panel in the sidebar area.
    pub fn side_panel_close_by_user(&mut self) {
        self.ui.side.close_any();
    }

    /// The panel to show for `active_tab` (the sidebar area draws it).
    pub fn side_panel_visible(&self, active_tab: Option<i64>) -> Option<Visible> {
        self.ui.side.visible(active_tab, &|e| self.side_default(e))
    }

    /// Extensions that have a side panel the user can open: `(id, name)`.
    pub fn side_panel_extensions(&self) -> Vec<(String, String)> {
        self.registry
            .enabled()
            .filter(|i| self.active.contains(&i.id))
            .filter(|i| UiManifest::parse(&i.manifest.raw).side_panel_default_path.is_some() || self.ui.side.resolve(&i.id, None, None).path.is_some())
            .map(|i| (i.id.clone(), i.name.clone()))
            .collect()
    }

    /// Call from the app tick: raises `sidePanel.onClosed` / `onOpened` when the visible panel changed.
    pub fn side_panel_tick(&mut self, active_tab: Option<i64>, window_id: i64) -> Vec<Effect> {
        let now = self.side_panel_visible(active_tab);
        let (closed, opened) = self.ui.side.transition(now);
        let info = |v: &Visible| {
            let mut o = json!({ "path": v.path, "windowId": window_id });
            if let Some(t) = v.tab {
                o["tabId"] = json!(t);
            }
            o
        };
        if let Some(v) = closed {
            self.out.emit(&v.ext, "sidePanel.onClosed", vec![info(&v)], true, false);
        }
        if let Some(v) = opened {
            self.out.emit(&v.ext, "sidePanel.onOpened", vec![info(&v)], true, false);
        }
        let mut fx = Vec::new();
        self.pump(&mut fx);
        fx
    }

    pub fn set_side_panel_side(&mut self, side: &'static str) {
        self.ui.side_of_window = Some(side);
    }

    pub(crate) fn side_panel_side(&self) -> &'static str {
        self.ui.side_of_window.unwrap_or("right")
    }

    // ---------------------------------------------------------------- omnibox

    /// Keywords of the loaded extensions: `(keyword, extension id)`, the first loaded wins a shared keyword.
    pub fn omnibox_keywords(&self) -> Vec<(String, String)> {
        let mut seen = HashSet::new();
        self.registry.enabled().filter(|i| self.active.contains(&i.id)).filter_map(|i| Some((UiManifest::parse(&i.manifest.raw).omnibox_keyword?, i.id.clone()))).filter(|(k, _)| seen.insert(k.clone())).collect()
    }

    /// The user typed a keyword and a space: `onInputStarted`, then `onInputChanged` for the text after it.
    pub fn omnibox_input_started(&mut self, ext: &str, text: &str) -> Vec<Effect> {
        if let Some(prev) = self.ui.omnibox.start(ext) {
            self.out.emit(&prev, "omnibox.onInputCancelled", vec![], true, false);
        }
        self.out.emit(ext, "omnibox.onInputStarted", vec![], true, false);
        self.omnibox_input_changed(ext, text)
    }

    pub fn omnibox_input_changed(&mut self, ext: &str, text: &str) -> Vec<Effect> {
        if let Some(id) = self.ui.omnibox.change(ext, text) {
            self.out.emit(ext, "omnibox.onInputChanged", vec![json!(text), json!(id)], true, false);
        }
        let mut fx = vec![];
        self.pump(&mut fx);
        fx
    }

    pub fn omnibox_input_entered(&mut self, text: &str, disposition: Disposition) -> Vec<Effect> {
        if let Some(ext) = self.ui.omnibox.end() {
            self.out.emit(&ext, "omnibox.onInputEntered", vec![json!(text), json!(disposition.as_str())], true, false);
        }
        let mut fx = vec![];
        self.pump(&mut fx);
        fx
    }

    /// Escape, focus lost, or the keyword was erased.
    pub fn omnibox_input_cancelled(&mut self) -> Vec<Effect> {
        if let Some(ext) = self.ui.omnibox.end() {
            self.out.emit(&ext, "omnibox.onInputCancelled", vec![], true, false);
        }
        let mut fx = vec![];
        self.pump(&mut fx);
        fx
    }

    /// Shift+Delete on a deletable row.
    pub fn omnibox_delete_suggestion(&mut self, content: &str) -> Vec<Effect> {
        if let Some(ext) = self.ui.omnibox.session().map(|s| s.ext.clone()) {
            self.ui.omnibox.remove_suggestion(content);
            self.out.emit(&ext, "omnibox.onDeleteSuggestion", vec![json!(content)], true, false);
        }
        let mut fx = vec![];
        self.pump(&mut fx);
        fx
    }

    /// The rows under the address bar while a keyword is active: the default suggestion (with `%s` replaced by the typed
    /// text), then what the extension suggested.
    pub fn omnibox_view(&self) -> Option<OmniboxView> {
        let s = self.ui.omnibox.session()?;
        let mut rows = Vec::new();
        let default = self.ui.omnibox.default_description(&s.ext).map(|d| d.replace("%s", &escape_markup(&s.text))).unwrap_or_else(|| escape_markup(&s.text));
        rows.push(OmniboxRow { content: s.text.clone(), description: omnibox::parse_description(&default), deletable: false, is_default: true });
        rows.extend(s.suggestions.iter().map(|r: &Suggestion| OmniboxRow { content: r.content.clone(), description: r.description.clone(), deletable: r.deletable, is_default: false }));
        Some(OmniboxView { ext: s.ext.clone(), ext_name: self.registry.get(&s.ext).map(|i| i.name.clone()).unwrap_or_default(), rows })
    }

    /// The extension in keyword mode and the text typed after its keyword.
    pub fn omnibox_session(&self) -> Option<(String, String)> {
        self.ui.omnibox.session().map(|s| (s.ext.clone(), s.text.clone()))
    }

    /// True once after the keyword session, its rows or a default suggestion changed.
    pub fn omnibox_take_changed(&mut self) -> bool {
        self.ui.omnibox.take_changed()
    }
}

fn escape_markup(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_smallest_big_enough_icon_is_picked() {
        let set: IconSet = vec![(16, IconRef::Png(vec![16])), (32, IconRef::Png(vec![32])), (48, IconRef::Png(vec![48]))];
        assert_eq!(pick_icon(&set, 16), Some(&IconRef::Png(vec![16])));
        assert_eq!(pick_icon(&set, 32), Some(&IconRef::Png(vec![32])));
        assert_eq!(pick_icon(&set, 40), Some(&IconRef::Png(vec![48])));
        assert_eq!(pick_icon(&set, 128), Some(&IconRef::Png(vec![48])), "nothing big enough: the biggest");
        assert_eq!(pick_icon(&vec![(0, IconRef::Png(vec![0]))], 64), Some(&IconRef::Png(vec![0])));
        assert_eq!(pick_icon(&vec![], 16), None);
    }

    #[test]
    fn set_icon_paths_resolve_inside_the_extension() {
        let d = tempfile::tempdir().expect("tempdir");
        std::fs::write(d.path().join("a.png"), [1]).expect("write");
        std::fs::write(d.path().join("b.png"), [2]).expect("write");
        let one = icons_from_details(d.path(), "e", &json!({ "path": "a.png" })).expect("one");
        assert_eq!(one, vec![(0, IconRef::File(d.path().join("a.png")))]);
        let two = icons_from_details(d.path(), "e", &json!({ "path": { "32": "/b.png", "16": "a.png" } })).expect("two");
        assert_eq!(two.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [16, 32]);
        assert!(icons_from_details(d.path(), "e", &json!({ "path": "nope.png" })).is_err());
        assert!(icons_from_details(d.path(), "e", &json!({ "path": "../a.png" })).is_err());
        assert!(icons_from_details(d.path(), "e", &json!({})).is_err());
        assert!(icons_from_details(d.path(), "e", &json!({ "path": 3 })).is_err());
    }

    #[test]
    fn image_data_becomes_png() {
        let d = tempfile::tempdir().expect("tempdir");
        let img = json!({ "width": 1, "height": 1, "data": [1, 2, 3, 4] });
        let set = icons_from_details(d.path(), "e", &json!({ "imageData": img })).expect("png");
        match &set[0].1 {
            IconRef::Png(b) => assert_eq!(&b[..4], &[0x89, b'P', b'N', b'G']),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn icons_and_page_state_are_per_tab_with_a_global_fallback() {
        let mut s = Surfaces::default();
        s.set_icons("e", None, vec![(0, IconRef::Png(vec![1]))]);
        s.set_icons("e", Some(4), vec![(0, IconRef::Png(vec![2]))]);
        assert_eq!(s.icons("e", Some(4)), Some(&vec![(0, IconRef::Png(vec![2]))]));
        assert_eq!(s.icons("e", Some(5)), Some(&vec![(0, IconRef::Png(vec![1]))]));
        assert!(s.icons("f", Some(5)).is_none());
        s.set_page_shown("e", 4, true);
        assert!(s.page_shown("e", 4) && !s.page_shown("e", 5));
        assert!(s.tab_navigated(4) && !s.page_shown("e", 4));
        assert!(!s.tab_navigated(4));
        s.set_page_shown("e", 4, true);
        s.tab_gone(4);
        assert!(!s.page_shown("e", 4) && s.icons("e", Some(4)) == s.icons("e", None));
        s.forget_extension("e");
        assert!(s.icons("e", None).is_none());
    }
}
