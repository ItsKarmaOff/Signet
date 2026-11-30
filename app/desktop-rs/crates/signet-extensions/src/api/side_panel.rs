//! `chrome.sidePanel`. The state is in `sidepanel.rs`; the app shows the visible panel in the sidebar area and the events
//! are raised from `ExtensionHost::side_panel_tick` when what is visible changes.

use super::{ApiNamespace, CallCx, Reply};
use crate::host::{Effect, ExtensionHost};
use crate::sidepanel::Scope;
use serde_json::{json, Value};

pub struct SidePanel;

const NO_PANEL: &str = "No side panel is enabled for this tab.";

impl ApiNamespace for SidePanel {
    fn name(&self) -> &'static str {
        "sidePanel"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        ["setOptions", "getOptions", "setPanelBehavior", "getPanelBehavior", "open", "close", "getLayout"].iter().map(|m| format!("sidePanel.{m}")).collect()
    }

    fn call(&self, host: &mut ExtensionHost, cx: &CallCx<'_>, method: &str, args: &[Value], fx: &mut Vec<Effect>) -> Reply {
        let ext = cx.ext;
        let opts = args.first().unwrap_or(&Value::Null);
        let tab = opts.get("tabId").and_then(|t| t.as_i64());
        if let Some(t) = tab.filter(|t| cx.tabs.tab(*t).is_none()) {
            return Reply::err(format!("No tab with id: {t}."));
        }
        let default = host.ui_manifest(ext).side_panel_default_path;
        let changed = |fx: &mut Vec<Effect>| fx.push(Effect::ActionChanged { extension_id: ext.to_string() });
        match method {
            "sidePanel.setOptions" => match host.ui.side.set_options(ext, tab, opts) {
                Ok(()) => {
                    changed(fx);
                    Reply::ok()
                }
                Err(_) => Reply::err("Invalid value for argument 1. Property 'path': the path must be a file of the extension."),
            },
            "sidePanel.getOptions" => Reply::json(host.ui.side.resolve(ext, tab, default.as_deref()).to_json()),
            "sidePanel.setPanelBehavior" => {
                host.ui.side.set_behavior(ext, opts.get("openPanelOnActionClick").and_then(|b| b.as_bool()).unwrap_or(false));
                Reply::ok()
            }
            "sidePanel.getPanelBehavior" => Reply::json(json!({ "openPanelOnActionClick": host.ui.side.opens_on_action(ext) })),
            "sidePanel.getLayout" => Reply::json(json!({ "side": host.side_panel_side() })),
            "sidePanel.open" => {
                let window = opts.get("windowId").and_then(|w| w.as_i64());
                let active = cx.tabs.active_tab(None);
                let current = active.as_ref().map(|t| t.window_id).unwrap_or(1);
                if tab.is_none() && window.is_none() {
                    return Reply::err("At least one of tabId and windowId must be specified.");
                }
                if let Some(w) = window.filter(|w| *w != current) {
                    return Reply::err(format!("No window with id: {w}."));
                }
                // The panel shows the options of the tab it opens for, or of the active tab for a window.
                let r = host.ui.side.resolve(ext, tab.or(active.map(|t| t.id)), default.as_deref());
                if !r.enabled || r.path.is_none() {
                    return Reply::err(NO_PANEL);
                }
                host.ui.side.open(ext, tab.map(Scope::Tab).unwrap_or(Scope::Window));
                changed(fx);
                Reply::ok()
            }
            _ => {
                if host.ui.side.close(ext, tab) {
                    changed(fx);
                }
                Reply::ok()
            }
        }
    }
}
