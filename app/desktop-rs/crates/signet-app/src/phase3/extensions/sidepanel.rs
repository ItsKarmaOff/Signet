//! The side panel of an extension: a CEF view docked on the right of the pages. `layout_update` reserves its width
//! (`ext_side_panel_width`) and then places it (`ext_side_panel_place`); `ext_side_panel_sync` follows the host's state.

use signet_core::types::Rect;
use signet_extensions::sidepanel::Visible;
use signet_web::{Bounds, ProfileKind, ViewOptions, WebView};

use super::bridge::tab_number;
use crate::browser::Core;

/// Width of the panel with the gap that separates it from the pages.
pub const WIDTH: f64 = 360.0;
const GAP: f64 = 6.0;
/// Signet shows one window; this is the id `tabhost` gives its tabs.
const WINDOW_ID: i64 = 1;

pub struct Panel {
    pub shown: Visible,
    pub view: WebView,
}

/// Where the panel goes: the strip the pages gave up, same top and height as them.
pub fn place(area: Rect) -> Rect {
    Rect::new(area.x + area.width + GAP, area.y, (WIDTH - GAP).max(0.0), area.height)
}

/// What is left to the pages when a panel takes its strip.
pub fn shrink(area: Rect, panel_width: f64) -> Rect {
    Rect::new(area.x, area.y, (area.width - panel_width).max(0.0), area.height)
}

fn bounds(r: Rect) -> Bounds {
    Bounds::new(r.x as f32, r.y as f32, r.width as f32, r.height as f32)
}

impl Core {
    /// Width the panel takes from the pages (0 without one).
    pub fn ext_side_panel_width(&self) -> f64 {
        if self.phase3.extensions.rt.as_ref().is_some_and(|r| r.side.is_some()) { WIDTH } else { 0.0 }
    }

    /// The pages' area once the open panel (if any) took its strip.
    pub fn ext_shrink_for_side_panel(&self, area: Rect) -> Rect {
        shrink(area, self.ext_side_panel_width())
    }

    /// Opens, swaps or closes the panel view to match the host: what the active tab should show.
    pub fn ext_side_panel_sync(&mut self) -> bool {
        let Some(shared) = self.ext_shared() else { return false };
        let active = self.active_tab_id().as_deref().map(tab_number);
        let (want, fx) = {
            let mut host = shared.host();
            let want = host.side_panel_visible(active);
            let fx = host.side_panel_tick(active, WINDOW_ID);
            (want, fx)
        };
        let have = self.phase3.extensions.rt.as_ref().and_then(|r| r.side.as_ref().map(|p| p.shown.clone()));
        let mut changed = false;
        if have != want {
            changed = true;
            if let Some(p) = self.phase3.extensions.rt.as_mut().and_then(|r| r.side.take()) {
                shared.clear_view_role(p.view.id());
                p.view.close();
            }
            if let Some(v) = want {
                self.ext_side_panel_open(&v);
            }
        }
        if !fx.is_empty() {
            self.ext_apply(fx);
        }
        changed
    }

    fn ext_side_panel_open(&mut self, v: &Visible) {
        let Some(parent) = self.views.parent else { return };
        let url = format!("chrome-extension://{}/{}", v.ext, v.path.trim_start_matches('/'));
        let opts = ViewOptions { profile: ProfileKind::persistent("default"), url, bounds: bounds(place(self.content_area)), visible: true, transparent_background: false };
        match WebView::create(parent, opts) {
            Ok(view) => {
                // The gate and the binder must know this page is a side panel, not a tab.
                if let Some(shared) = self.ext_shared() {
                    shared.set_view_role(view.id(), signet_extensions::context_kind::PageType::SidePanel);
                }
                if let Some(rt) = self.phase3.extensions.rt.as_mut() {
                    rt.side = Some(Panel { shown: v.clone(), view });
                }
            }
            Err(e) => self.log(format!("extensions: cannot open the side panel of {}: {e}", v.ext)),
        }
    }

    /// Puts the view in the strip next to `area` (the pages' area after `shrink`).
    pub fn ext_side_panel_place(&mut self, area: Rect, radius: f32) {
        if let Some(p) = self.phase3.extensions.rt.as_ref().and_then(|r| r.side.as_ref()) {
            p.view.set_corner_radius(radius);
            p.view.set_bounds(bounds(place(area)));
        }
    }

    /// The user toggles the panel of `ext` from a menu.
    pub fn ext_side_panel_toggle(&mut self, ext: &str) {
        let Some(shared) = self.ext_shared() else { return };
        shared.host().side_panel_toggle(ext);
        // The layout syncs the panel first, then reserves its strip.
        self.layout_update();
    }

    /// Closes the panel when its view died.
    pub(super) fn ext_side_panel_tick(&mut self) {
        let dead = self.phase3.extensions.rt.as_ref().and_then(|r| r.side.as_ref()).is_some_and(|p| !p.view.is_alive());
        if dead {
            if let Some(shared) = self.ext_shared() {
                shared.host().side_panel_close_by_user();
            }
        }
        if self.ext_side_panel_sync() {
            self.layout_update();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_takes_a_strip_on_the_right_of_the_pages() {
        let area = Rect::new(200.0, 6.0, 1000.0, 700.0);
        let pages = shrink(area, WIDTH);
        assert_eq!((pages.x, pages.y, pages.width, pages.height), (200.0, 6.0, 640.0, 700.0));
        let p = place(pages);
        assert_eq!((p.x, p.y, p.width, p.height), (846.0, 6.0, 354.0, 700.0));
        assert_eq!(p.x + p.width, area.x + area.width, "the panel ends where the pages used to end");
        assert_eq!(shrink(Rect::new(0.0, 0.0, 100.0, 10.0), WIDTH).width, 0.0);
    }
}
