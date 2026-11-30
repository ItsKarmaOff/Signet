//! `chrome.omnibox` in the command bar: typing an extension's keyword and a space starts a keyword session. The
//! default suggestion is the first row, what the extension suggests comes through the bar's suggestion channel
//! (`UiEvent::PaletteSuggestions`). Rows are plain `PaletteResult::Action`s whose action starts with `ext-omnibox:`.

use signet_core::api::UiEvent;
use signet_core::types::{PaletteMode, PaletteResult};
use signet_extensions::omnibox::{match_keyword, Disposition, ACTION_PREFIX};
use signet_extensions::surfaces::OmniboxRow;

use crate::browser::Core;

/// How the bar's mode maps to where the extension should show its result.
pub fn disposition(mode: PaletteMode) -> Disposition {
    match mode {
        // Address edit of the current page.
        PaletteMode::EditUrl => Disposition::CurrentTab,
        PaletteMode::NewTab | PaletteMode::Split => Disposition::NewForegroundTab,
    }
}

fn row(r: &OmniboxRow, index: usize, ext_name: &str) -> PaletteResult {
    PaletteResult::Action {
        id: format!("{ACTION_PREFIX}row:{index}"),
        title: r.description.iter().map(|s| s.text.as_str()).collect::<String>(),
        subtitle: r.is_default.then(|| ext_name.to_string()),
        action: format!("{ACTION_PREFIX}{}", r.content),
        shortcut: None,
        image: None,
    }
}

impl Core {
    /// The command bar's rows when `query` starts with an extension keyword; `None` for any other query (which also
    /// ends a keyword session that was running).
    pub fn ext_omnibox_query(&mut self, query: &str) -> Option<Vec<PaletteResult>> {
        let shared = self.ext_shared()?;
        let (fx, rows) = {
            let mut host = shared.host();
            let keywords = host.omnibox_keywords();
            let Some((ext, rest)) = match_keyword(query.trim_start(), &keywords) else {
                let fx = host.omnibox_input_cancelled();
                drop(host);
                self.ext_apply(fx);
                return None;
            };
            let fx = match host.omnibox_session() {
                Some((e, text)) if e == ext && text == rest => vec![],
                Some((e, _)) if e == ext => host.omnibox_input_changed(&ext, rest),
                _ => host.omnibox_input_started(&ext, rest),
            };
            let view = host.omnibox_view()?;
            (fx, view.rows.first().map(|r| row(r, 0, &view.ext_name)).into_iter().collect::<Vec<_>>())
        };
        if let Some(rt) = self.phase3.extensions.rt.as_mut() {
            rt.omnibox_query = Some(query.to_string());
        }
        self.ext_apply(fx);
        Some(rows)
    }

    /// What the extension suggested for `query` (the rows after the default one).
    pub fn ext_omnibox_suggest(&mut self, query: &str) -> Option<Vec<PaletteResult>> {
        let shared = self.ext_shared()?;
        let host = shared.host();
        let keywords = host.omnibox_keywords();
        match_keyword(query.trim_start(), &keywords)?;
        let view = host.omnibox_view()?;
        Some(view.rows.iter().enumerate().skip(1).map(|(i, r)| row(r, i, &view.ext_name)).collect())
    }

    /// Tick: a suggestion arrived, send it to the bar.
    pub fn ext_omnibox_flush(&mut self) {
        let Some(shared) = self.ext_shared() else { return };
        if !shared.host().omnibox_take_changed() {
            return;
        }
        let Some(query) = self.phase3.extensions.rt.as_ref().and_then(|r| r.omnibox_query.clone()) else { return };
        if let Some(results) = self.ext_omnibox_suggest(&query) {
            self.emit(UiEvent::PaletteSuggestions { query, results });
        }
    }

    /// A row was chosen: `onInputEntered` with its content.
    pub fn ext_omnibox_enter(&mut self, content: &str, mode: PaletteMode) {
        let Some(shared) = self.ext_shared() else { return };
        let fx = shared.host().omnibox_input_entered(content, disposition(mode));
        self.ext_apply(fx);
    }

    /// The bar closed or the keyword was erased: `onInputCancelled`.
    pub fn ext_omnibox_cancel(&mut self) {
        let Some(shared) = self.ext_shared() else { return };
        let fx = shared.host().omnibox_input_cancelled();
        if !fx.is_empty() {
            self.ext_apply(fx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_edits_answer_in_the_current_tab_and_the_rest_in_a_new_one() {
        assert_eq!(disposition(PaletteMode::EditUrl), Disposition::CurrentTab);
        assert_eq!(disposition(PaletteMode::NewTab), Disposition::NewForegroundTab);
    }

    #[test]
    fn rows_carry_what_the_extension_receives() {
        let r = OmniboxRow { content: "rust".into(), description: signet_extensions::omnibox::parse_description("Search <match>rust</match>"), deletable: false, is_default: true };
        match row(&r, 0, "Ext") {
            PaletteResult::Action { title, subtitle, action, .. } => {
                assert_eq!((title.as_str(), subtitle.as_deref(), action.as_str()), ("Search rust", Some("Ext"), "ext-omnibox:rust"));
            }
            other => panic!("{other:?}"),
        }
    }
}
