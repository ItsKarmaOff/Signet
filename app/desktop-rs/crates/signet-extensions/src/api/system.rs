//! `chrome.system.cpu`, `system.memory`, `system.display` and `system.storage`.
//!
//! The numbers come from the [`OsBackend`]. What this module adds is Chrome's shapes: the display layout derived from the
//! monitor rectangles, the JSON of every record, and the change events (`onDisplayChanged`, `onAttached`, `onDetached`)
//! found by comparing what the backend reports on each tick.

use super::os::{CpuInfo, DisplayInfo, OsBackend, Rect, StorageKind, StorageUnit};
use super::{ApiNamespace, CallCx, Reply};
use crate::common::Emitter;
use crate::host::{Effect, ExtensionHost};
use serde_json::{json, Value};

pub const DISPLAY_EVENT: &str = "system.display.onDisplayChanged";
pub const ATTACHED_EVENT: &str = "system.storage.onAttached";
pub const DETACHED_EVENT: &str = "system.storage.onDetached";

/// What desktop Chrome answers to the functions that change the display setup (they are ChromeOS features).
const NOT_IMPLEMENTED: &str = "Not implemented";

pub fn cpu_json(c: &CpuInfo) -> Value {
    let processors: Vec<Value> = c
        .processors
        .iter()
        .map(|p| json!({ "usage": { "kernel": p.kernel, "user": p.user, "idle": p.idle, "total": p.kernel + p.user + p.idle } }))
        .collect();
    json!({
        "numOfProcessors": c.processors.len(),
        "archName": c.arch_name,
        "modelName": c.model_name,
        "features": c.features,
        "processors": processors,
        "temperatures": c.temperatures,
    })
}

fn rect_json(r: &Rect) -> Value {
    json!({ "left": r.left, "top": r.top, "width": r.width, "height": r.height })
}

pub fn display_json(d: &DisplayInfo) -> Value {
    json!({
        "id": d.id,
        "name": d.name,
        "mirroringSourceId": "",
        "isPrimary": d.primary,
        "isInternal": d.internal,
        "isEnabled": true,
        "dpiX": d.dpi_x,
        "dpiY": d.dpi_y,
        "rotation": d.rotation,
        "bounds": rect_json(&d.bounds),
        "overscan": { "left": 0, "top": 0, "right": 0, "bottom": 0 },
        "workArea": rect_json(&d.work_area),
        "modes": [],
        "hasTouchSupport": d.touch,
        "hasAccelerometerSupport": false,
        "availableDisplayZoomFactors": [],
        "displayZoomFactor": 1,
        "mirroringDestinationIds": [],
        "isUnified": false,
        "activeState": "active",
    })
}

pub fn storage_json(u: &StorageUnit) -> Value {
    json!({ "id": u.id, "name": u.name, "type": u.kind.as_str(), "capacity": u.capacity })
}

/// Where `other` sits against `parent` when they touch along an edge: `(position, offset)`.
fn attach(parent: &Rect, other: &Rect) -> Option<(&'static str, i64)> {
    let overlaps_y = other.top < parent.top + parent.height && parent.top < other.top + other.height;
    let overlaps_x = other.left < parent.left + parent.width && parent.left < other.left + other.width;
    if other.left == parent.left + parent.width && overlaps_y {
        Some(("right", other.top - parent.top))
    } else if other.left + other.width == parent.left && overlaps_y {
        Some(("left", other.top - parent.top))
    } else if other.top == parent.top + parent.height && overlaps_x {
        Some(("bottom", other.left - parent.left))
    } else if other.top + other.height == parent.top && overlaps_x {
        Some(("top", other.left - parent.left))
    } else {
        None
    }
}

/// `getDisplayLayout`: the primary display is the root, every other one hangs off a display that touches it. A display
/// that touches none (a gap in the arrangement) is attached to the primary one by the side its center is on.
pub fn layout(displays: &[DisplayInfo]) -> Vec<Value> {
    let Some(root) = displays.iter().find(|d| d.primary).or_else(|| displays.first()) else { return Vec::new() };
    let mut out = vec![json!({ "id": root.id, "parentId": "", "position": "top", "offset": 0 })];
    let mut placed: Vec<&DisplayInfo> = vec![root];
    let mut todo: Vec<&DisplayInfo> = displays.iter().filter(|d| d.id != root.id).collect();
    while !todo.is_empty() {
        let found = todo.iter().enumerate().find_map(|(i, d)| placed.iter().find_map(|p| attach(&p.bounds, &d.bounds).map(|(pos, off)| (i, p.id.clone(), pos, off))));
        let (i, parent, position, offset) = match found {
            Some(f) => f,
            None => {
                let d = todo[0];
                let (dx, dy) = (d.bounds.left + d.bounds.width / 2 - (root.bounds.left + root.bounds.width / 2), d.bounds.top + d.bounds.height / 2 - (root.bounds.top + root.bounds.height / 2));
                let position = if dx.abs() >= dy.abs() { if dx >= 0 { "right" } else { "left" } } else if dy >= 0 { "bottom" } else { "top" };
                let offset = if matches!(position, "left" | "right") { d.bounds.top - root.bounds.top } else { d.bounds.left - root.bounds.left };
                (0, root.id.clone(), position, offset)
            }
        };
        let d = todo.remove(i);
        out.push(json!({ "id": d.id, "parentId": parent, "position": position, "offset": offset }));
        placed.push(d);
    }
    out
}

/// What the last tick saw, to find changes. `None` until a listener makes the first look.
#[derive(Default)]
pub struct SystemWatch {
    displays: Option<Vec<DisplayInfo>>,
    storage: Option<Vec<StorageUnit>>,
}

impl SystemWatch {
    pub fn tick(&mut self, os: &dyn OsBackend, emitter: &dyn Emitter) {
        let display_holders = emitter.extensions_with("system.display");
        if display_holders.is_empty() {
            self.displays = None;
        } else {
            let now = os.displays();
            if self.displays.as_ref().is_some_and(|before| *before != now) {
                for id in &display_holders {
                    emitter.emit(id, DISPLAY_EVENT, vec![], false, false);
                }
            }
            self.displays = Some(now);
        }
        let storage_holders = emitter.extensions_with("system.storage");
        if storage_holders.is_empty() {
            self.storage = None;
            return;
        }
        let now = os.storage_units();
        if let Some(before) = &self.storage {
            // Chrome reports removable media only.
            for u in now.iter().filter(|u| u.kind == StorageKind::Removable && !before.iter().any(|b| b.id == u.id)) {
                for id in &storage_holders {
                    emitter.emit(id, ATTACHED_EVENT, vec![storage_json(u)], false, false);
                }
            }
            for u in before.iter().filter(|u| u.kind == StorageKind::Removable && !now.iter().any(|n| n.id == u.id)) {
                for id in &storage_holders {
                    emitter.emit(id, DETACHED_EVENT, vec![json!(u.id)], false, false);
                }
            }
        }
        self.storage = Some(now);
    }
}

pub struct System;

const DISPLAY_SETTERS: [&str; 11] = [
    "setDisplayProperties",
    "setDisplayLayout",
    "setMirrorMode",
    "enableUnifiedDesktop",
    "overscanCalibrationStart",
    "overscanCalibrationAdjust",
    "overscanCalibrationReset",
    "overscanCalibrationComplete",
    "showNativeTouchCalibration",
    "startCustomTouchCalibration",
    "completeCustomTouchCalibration",
];

impl ApiNamespace for System {
    fn name(&self) -> &'static str {
        "system"
    }

    fn methods(&self, _: &ExtensionHost) -> Vec<String> {
        let mut v: Vec<String> = ["system.cpu.getInfo", "system.memory.getInfo", "system.display.getInfo", "system.display.getDisplayLayout", "system.display.clearTouchCalibration"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        v.extend(DISPLAY_SETTERS.iter().map(|m| format!("system.display.{m}")));
        v.extend(["system.storage.getInfo", "system.storage.ejectDevice"].iter().map(|s| s.to_string()));
        v
    }

    fn call(&self, host: &mut ExtensionHost, _: &CallCx<'_>, method: &str, args: &[Value], _: &mut Vec<Effect>) -> Reply {
        let os = host.os.backend.clone();
        match method {
            "system.cpu.getInfo" => Reply::json(cpu_json(&os.cpu_info())),
            "system.memory.getInfo" => match os.memory_info() {
                Some(m) => Reply::json(json!({ "capacity": m.capacity, "availableCapacity": m.available })),
                None => Reply::err("Memory information is not available."),
            },
            "system.display.getInfo" => Reply::json(Value::Array(os.displays().iter().map(display_json).collect())),
            "system.display.getDisplayLayout" => Reply::json(Value::Array(layout(&os.displays()))),
            "system.storage.getInfo" => Reply::json(Value::Array(os.storage_units().iter().map(storage_json).collect())),
            "system.storage.ejectDevice" => {
                let id = args.first().and_then(|v| v.as_str()).unwrap_or("");
                Reply::json(json!(os.eject(id).as_str()))
            }
            _ => Reply::err(NOT_IMPLEMENTED),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Outbox;
    use std::sync::{Arc, Mutex};

    fn display(id: &str, primary: bool, l: i64, t: i64, w: i64, h: i64) -> DisplayInfo {
        let bounds = Rect { left: l, top: t, width: w, height: h };
        DisplayInfo { id: id.into(), name: id.into(), primary, bounds, work_area: bounds, dpi_x: 96.0, dpi_y: 96.0, ..Default::default() }
    }

    #[test]
    fn the_layout_roots_at_the_primary_display_and_chains_neighbours() {
        let l = layout(&[display("b", false, 1920, 100, 1280, 720), display("a", true, 0, 0, 1920, 700), display("c", false, 1920, 820, 1280, 720)]);
        assert_eq!(l[0], json!({ "id": "a", "parentId": "", "position": "top", "offset": 0 }));
        assert_eq!(l[1], json!({ "id": "b", "parentId": "a", "position": "right", "offset": 100 }));
        assert_eq!(l[2], json!({ "id": "c", "parentId": "b", "position": "bottom", "offset": 0 }));
    }

    #[test]
    fn a_display_above_and_one_left_of_the_primary() {
        let l = layout(&[display("a", true, 0, 0, 1000, 800), display("t", false, 200, -600, 1000, 600), display("l", false, -500, 0, 500, 800)]);
        assert_eq!((l[1]["position"].clone(), l[1]["offset"].clone()), (json!("top"), json!(200)));
        assert_eq!((l[2]["position"].clone(), l[2]["offset"].clone()), (json!("left"), json!(0)));
    }

    #[test]
    fn a_detached_display_still_gets_a_parent() {
        let l = layout(&[display("a", true, 0, 0, 1000, 800), display("far", false, 5000, 0, 1000, 800)]);
        assert_eq!((l[1]["parentId"].clone(), l[1]["position"].clone()), (json!("a"), json!("right")));
        assert!(layout(&[]).is_empty());
    }

    #[derive(Default)]
    struct Fake {
        displays: Mutex<Vec<DisplayInfo>>,
        storage: Mutex<Vec<StorageUnit>>,
    }
    impl OsBackend for Fake {
        fn displays(&self) -> Vec<DisplayInfo> {
            self.displays.lock().map(|d| d.clone()).unwrap_or_default()
        }
        fn storage_units(&self) -> Vec<StorageUnit> {
            self.storage.lock().map(|d| d.clone()).unwrap_or_default()
        }
    }

    #[test]
    fn display_and_storage_changes_become_events_after_the_first_look() {
        let out = Arc::new(Outbox::new());
        out.set_holders("system.display", vec!["e".into()]);
        out.set_holders("system.storage", vec!["e".into()]);
        let (os, mut w) = (Fake::default(), SystemWatch::default());
        let usb = StorageUnit { id: "usb".into(), name: "USB".into(), kind: StorageKind::Removable, capacity: 10.0 };
        w.tick(&os, out.as_ref());
        assert!(out.drain().is_empty());
        if let Ok(mut d) = os.displays.lock() {
            d.push(display("a", true, 0, 0, 10, 10));
        }
        if let Ok(mut s) = os.storage.lock() {
            s.push(usb.clone());
            s.push(StorageUnit { id: "disk".into(), name: "Disk".into(), kind: StorageKind::Fixed, capacity: 1.0 });
        }
        w.tick(&os, out.as_ref());
        let names: Vec<String> = out.drain().into_iter().map(|e| e.name).collect();
        assert_eq!(names, [DISPLAY_EVENT, ATTACHED_EVENT]);
        if let Ok(mut s) = os.storage.lock() {
            s.retain(|u| u.id != "usb");
        }
        w.tick(&os, out.as_ref());
        let ev = out.drain();
        assert_eq!((ev[0].name.as_str(), ev[0].args.clone()), (DETACHED_EVENT, vec![json!("usb")]));
    }

    #[test]
    fn records_have_chromes_shape() {
        let cpu = cpu_json(&CpuInfo { processors: vec![super::super::os::CpuTimes { user: 1.0, kernel: 2.0, idle: 3.0 }], arch_name: "arm64".into(), ..Default::default() });
        assert_eq!((cpu["numOfProcessors"].clone(), cpu["processors"][0]["usage"]["total"].clone()), (json!(1), json!(6.0)));
        assert_eq!(storage_json(&StorageUnit { id: "x".into(), name: "n".into(), kind: StorageKind::Unknown, capacity: 5.0 })["type"], "unknown");
        assert_eq!(display_json(&display("a", true, 0, 0, 1, 1))["isEnabled"], true);
    }
}
