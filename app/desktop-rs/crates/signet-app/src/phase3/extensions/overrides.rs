//! What extensions replace or add through their manifest: the history page (`chrome_url_overrides`), search engines
//! (`chrome_settings_overrides.search_provider`) and protocol handlers. See `signet_extensions::manifest_ui`.

use signet_core::searchengines::{CustomEngine, EngineConfig};
use signet_core::types::{PaletteMode, Settings};

use crate::browser::Core;

impl Core {
    /// The engine configuration of the command bar: the user's engines, then the ones extensions provide (keyword
    /// engines only: the default engine stays what the user chose).
    pub fn ext_engine_config(&self, settings: &Settings) -> EngineConfig {
        let mut cfg = EngineConfig::from_settings(settings);
        if let Some(shared) = self.ext_shared() {
            let extra = shared.host().search_engines();
            cfg.search_engines.extend(extra.into_iter().map(|e| CustomEngine { id: e.id, name: e.name, keyword: e.keyword, template: e.template, suggest: e.suggest }));
        }
        cfg
    }

    /// Extensions were loaded, updated or removed: their search engines come or go.
    pub(super) fn ext_refresh_engines(&mut self) {
        let settings = self.state().settings.clone();
        let cfg = self.ext_engine_config(&settings);
        self.search.set_search_engines(&cfg);
    }

    /// The Library's history section was asked for: an extension that overrides `history` shows its page in a tab instead.
    pub fn ext_open_history_override(&mut self) -> bool {
        let Some(url) = self.ext_shared().and_then(|s| s.host().url_override("history")) else { return false };
        self.open_url(&url, PaletteMode::NewTab, false);
        true
    }

    /// The address to open instead of `target` when an extension handles its scheme (`protocol_handlers`).
    pub fn ext_protocol_url(&self, target: &str) -> Option<String> {
        self.ext_shared()?.host().protocol_handler_url(target)
    }
}
