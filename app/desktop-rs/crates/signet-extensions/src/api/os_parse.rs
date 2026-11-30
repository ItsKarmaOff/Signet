//! Parsers for what the platform tools and files print (`/proc/stat`, `vm_stat`, `xrandr`, `lsblk`, `say -v ?`...).
//!
//! The app runs the commands; the text-to-value step lives here so it is tested on any machine. Every parser takes the text
//! as it is and returns what it can read: a line it does not understand is skipped, never a panic.

use super::os::{CpuTimes, DisplayInfo, FontEntry, MemoryInfo, Rect, StorageKind, StorageUnit, Voice};
use std::collections::HashMap;

/// Events a process-driven engine can report (`say`, `spd-say`, PowerShell): no word or sentence boundaries.
pub fn basic_voice_events() -> Vec<String> {
    ["start", "end", "error", "interrupted", "cancelled", "pause", "resume"].iter().map(|s| s.to_string()).collect()
}

/// `/proc/stat` per-CPU lines (jiffies of 10 ms) as milliseconds.
pub fn proc_stat(text: &str) -> Vec<CpuTimes> {
    text.lines()
        .filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(|b| b.is_ascii_digit()))
        .filter_map(|l| {
            let n: Vec<f64> = l.split_whitespace().skip(1).filter_map(|v| v.parse().ok()).collect();
            // user nice system idle iowait irq softirq steal
            (n.len() >= 4).then(|| CpuTimes { user: (n[0] + n[1]) * 10.0, kernel: (n[2] + n.get(5).copied().unwrap_or(0.0) + n.get(6).copied().unwrap_or(0.0)) * 10.0, idle: (n[3] + n.get(4).copied().unwrap_or(0.0)) * 10.0 })
        })
        .collect()
}

/// Model name and feature flags from `/proc/cpuinfo` (first processor).
pub fn cpuinfo(text: &str) -> (String, Vec<String>) {
    let mut model = String::new();
    let mut features = Vec::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        match k.trim() {
            "model name" | "Model" | "Hardware" if model.is_empty() => model = v.trim().to_string(),
            "flags" | "Features" if features.is_empty() => features = v.split_whitespace().map(String::from).collect(),
            _ => {}
        }
    }
    (model, features)
}

/// `/proc/meminfo`.
pub fn meminfo(text: &str) -> Option<MemoryInfo> {
    let kb = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.trim_start_matches(':').split_whitespace().next()?.parse::<f64>().ok());
    let capacity = kb("MemTotal")? * 1024.0;
    let available = kb("MemAvailable").or_else(|| Some(kb("MemFree")? + kb("Cached").unwrap_or(0.0)))? * 1024.0;
    Some(MemoryInfo { capacity, available })
}

/// macOS `vm_stat`: free, inactive and speculative pages count as available.
pub fn vm_stat_available(text: &str) -> Option<f64> {
    let page = text.lines().next()?.split("page size of ").nth(1)?.split_whitespace().next()?.parse::<f64>().ok()?;
    let pages = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.trim_start_matches(':').trim().trim_end_matches('.').parse::<f64>().ok());
    Some((pages("Pages free")? + pages("Pages inactive").unwrap_or(0.0) + pages("Pages speculative").unwrap_or(0.0)) * page)
}

/// `ioreg -c IOHIDSystem`: `"HIDIdleTime" = 123456789` nanoseconds, as seconds.
pub fn ioreg_idle_seconds(text: &str) -> Option<u64> {
    let rest = text.split("\"HIDIdleTime\"").nth(1)?;
    let n: u64 = rest.trim_start().trim_start_matches('=').trim_start().split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?;
    Some(n / 1_000_000_000)
}

/// GNOME's IdleMonitor answer `(uint64 1234,)` (milliseconds) as seconds.
pub fn mutter_idle_seconds(text: &str) -> Option<u64> {
    let n: u64 = text.split("uint64").nth(1)?.trim().split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?;
    Some(n / 1000)
}

/// `xprintidle`: milliseconds.
pub fn xprintidle_seconds(text: &str) -> Option<u64> {
    text.trim().parse::<u64>().ok().map(|ms| ms / 1000)
}

/// macOS `say -v ?`: `Alex                en_US    # Most people recognize me by my voice.`
pub fn say_voices(text: &str) -> Vec<Voice> {
    text.lines()
        .filter_map(|l| {
            let before = l.split('#').next()?.trim_end();
            let (name, lang) = before.rsplit_once(char::is_whitespace)?;
            let (name, lang) = (name.trim(), lang.trim());
            (!name.is_empty() && (lang.contains('_') || lang.contains('-'))).then(|| Voice { name: name.to_string(), lang: lang.replace('_', "-"), event_types: basic_voice_events() })
        })
        .collect()
}

/// The voice to speak with: the one named (when it exists), else the first of the language (`fr` matches `fr-CA`).
pub fn pick_voice(voices: &[Voice], name: Option<&str>, lang: Option<&str>) -> Option<String> {
    if let Some(n) = name {
        if let Some(v) = voices.iter().find(|v| v.name == n) {
            return Some(v.name.clone());
        }
    }
    let want = lang?.to_lowercase().replace('_', "-");
    let base = want.split('-').next().unwrap_or("");
    voices.iter().find(|v| v.lang.to_lowercase() == want).or_else(|| voices.iter().find(|v| v.lang.to_lowercase().split('-').next() == Some(base))).map(|v| v.name.clone())
}

/// `spd-say -L` (`NAME LANGUAGE VARIANT` columns after a header).
pub fn spd_voices(text: &str) -> Vec<Voice> {
    text.lines()
        .skip_while(|l| !l.trim_start().to_uppercase().starts_with("NAME"))
        .skip(1)
        .filter_map(|l| {
            let mut c = l.split_whitespace();
            let (name, lang) = (c.next()?, c.next()?);
            Some(Voice { name: name.to_string(), lang: lang.to_string(), event_types: basic_voice_events() })
        })
        .collect()
}

/// PowerShell voice listing: one `Name|culture` per line.
pub fn windows_voices(text: &str) -> Vec<Voice> {
    text.lines()
        .filter_map(|l| {
            let (name, lang) = l.trim().split_once('|')?;
            (!name.is_empty()).then(|| Voice { name: name.to_string(), lang: lang.to_string(), event_types: basic_voice_events() })
        })
        .collect()
}

/// `xrandr --query`: connected outputs with a geometry (`eDP-1 connected primary 1920x1080+0+0 ... 344mm x 193mm`).
pub fn xrandr(text: &str) -> Vec<DisplayInfo> {
    let mut out = Vec::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if words.len() < 3 || words[1] != "connected" {
            continue;
        }
        let Some(geo) = words.iter().skip(2).find(|w| w.contains('x') && w.contains('+') && w.chars().next().is_some_and(|c| c.is_ascii_digit())) else { continue };
        let Some((size, pos)) = geo.split_once('+') else { continue };
        let (Some((w, h)), Some((x, y))) = (size.split_once('x'), pos.split_once('+')) else { continue };
        let (Ok(width), Ok(height), Ok(left), Ok(top)) = (w.parse::<i64>(), h.parse::<i64>(), x.parse::<i64>(), y.parse::<i64>()) else { continue };
        let bounds = Rect { left, top, width, height };
        // Physical size `344mm x 193mm` gives the density.
        let mm: Vec<f64> = words.iter().filter_map(|w| w.strip_suffix("mm")?.parse().ok()).collect();
        let dpi = |px: i64, mm: f64| if mm > 0.0 { px as f64 / (mm / 25.4) } else { 96.0 };
        let (dpi_x, dpi_y) = if mm.len() == 2 { (dpi(width, mm[0]), dpi(height, mm[1])) } else { (96.0, 96.0) };
        let name = words[0];
        let internal = ["eDP", "LVDS", "DSI"].iter().any(|p| name.starts_with(p));
        out.push(DisplayInfo { id: name.to_string(), name: name.to_string(), primary: words.contains(&"primary"), internal, bounds, work_area: bounds, dpi_x, dpi_y, rotation: 0, touch: false });
    }
    if !out.iter().any(|d| d.primary) {
        if let Some(first) = out.first_mut() {
            first.primary = true;
        }
    }
    out
}

/// `lsblk -P -b -o NAME,RM,SIZE,MOUNTPOINT,LABEL,TYPE`: mounted partitions and disks as storage units.
pub fn lsblk(text: &str) -> Vec<StorageUnit> {
    text.lines()
        .filter_map(|l| {
            let f = key_values(l);
            let mount = f.get("MOUNTPOINT").filter(|m| !m.is_empty() && !m.starts_with("[SWAP"))?;
            let name = f.get("NAME")?;
            let label = f.get("LABEL").filter(|l| !l.is_empty()).cloned().unwrap_or_else(|| mount.rsplit('/').find(|s| !s.is_empty()).unwrap_or("root").to_string());
            let removable = f.get("RM").is_some_and(|r| r == "1");
            Some(StorageUnit { id: format!("dev:{name}"), name: label, kind: if removable { StorageKind::Removable } else { StorageKind::Fixed }, capacity: f.get("SIZE").and_then(|s| s.parse().ok()).unwrap_or(0.0) })
        })
        .collect()
}

/// `KEY="value" KEY2="value two"` pairs of `lsblk -P`.
fn key_values(line: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut rest = line.trim();
    while let Some((key, after)) = rest.split_once("=\"") {
        let Some((value, next)) = after.split_once('"') else { break };
        map.insert(key.trim().to_string(), value.to_string());
        rest = next.trim_start();
    }
    map
}

/// One mounted volume of `df -kP`: `(device, mount point, size in bytes)`.
pub fn df_posix(text: &str) -> Vec<(String, String, f64)> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let t: Vec<&str> = l.split_whitespace().collect();
            // Filesystem 1024-blocks Used Available Capacity Mounted-on (the mount point may hold spaces).
            let cap = t.iter().position(|w| w.ends_with('%'))?;
            let size: f64 = t.get(cap.checked_sub(3)?)?.parse().ok()?;
            Some((t[..cap - 3].join(" "), t.get(cap + 1..)?.join(" "), size * 1024.0))
        })
        .collect()
}

/// macOS `diskutil info` text: an external or removable volume.
pub fn diskutil_removable(text: &str) -> bool {
    let value = |key: &str| -> Option<String> { text.lines().find_map(|l| Some(l.trim().strip_prefix(key)?.trim_start_matches(':').trim().to_string())) };
    value("Removable Media").is_some_and(|v| v.starts_with("Removable")) || value("Device Location").is_some_and(|v| v == "External") || value("Protocol").is_some_and(|v| v == "USB")
}

/// `fc-list : family`: one line per font file, `Family,Alias` with the first name the family.
pub fn fc_list(text: &str) -> Vec<FontEntry> {
    fonts_from(text.lines().filter_map(|l| l.split(',').next().map(|f| f.trim().to_string())))
}

/// `reg query ...\Fonts` lines `Arial Bold (TrueType)    REG_SZ    arialbd.ttf`: the family of each entry.
pub fn windows_font_registry(text: &str) -> Vec<FontEntry> {
    const STYLES: [&str; 8] = [" Bold Italic", " Bold", " Italic", " Regular", " Light", " Semibold", " Black", " Oblique"];
    fonts_from(text.lines().filter_map(|l| {
        let name = l.trim().split("    REG_").next()?.trim();
        let name = name.rsplit_once(" (").map(|(n, _)| n).unwrap_or(name);
        // `Segoe UI & Segoe UI Emoji` style combined entries are skipped.
        if name.is_empty() || name.contains('&') || l.trim().starts_with("HKEY") {
            return None;
        }
        let mut family = name.to_string();
        for s in STYLES {
            if let Some(stripped) = family.strip_suffix(s) {
                family = stripped.to_string();
            }
        }
        Some(family)
    }))
}

/// Sorted, unique families as font entries.
pub fn fonts_from(names: impl Iterator<Item = String>) -> Vec<FontEntry> {
    let mut v: Vec<String> = names.filter(|n| !n.is_empty() && !n.starts_with('.')).collect();
    v.sort_by_key(|n| n.to_lowercase());
    v.dedup();
    v.into_iter().map(|n| FontEntry { id: n.clone(), display_name: n }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat_gives_per_cpu_milliseconds() {
        let t = "cpu  10 0 5 100 0 0 0 0\ncpu0 4 1 2 50 6 0 1 0\ncpu1 5 0 3 50 0 0 0 0\nintr 1";
        let c = proc_stat(t);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0], CpuTimes { user: 50.0, kernel: 30.0, idle: 560.0 });
    }

    #[test]
    fn cpuinfo_and_meminfo() {
        let (m, f) = cpuinfo("processor : 0\nmodel name\t: Fancy CPU @ 3GHz\nflags\t\t: fpu sse2 avx\n");
        assert_eq!((m.as_str(), f), ("Fancy CPU @ 3GHz", vec!["fpu".to_string(), "sse2".into(), "avx".into()]));
        assert_eq!(meminfo("MemTotal:  1000 kB\nMemFree: 100 kB\nMemAvailable:  400 kB\n"), Some(MemoryInfo { capacity: 1024000.0, available: 409600.0 }));
        assert_eq!(meminfo("nothing"), None);
    }

    #[test]
    fn vm_stat_counts_free_inactive_and_speculative_pages() {
        let t = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free:                               10.\nPages active:                             99.\nPages inactive:                           20.\nPages speculative:                         5.\n";
        assert_eq!(vm_stat_available(t), Some(35.0 * 16384.0));
    }

    #[test]
    fn idle_readers() {
        assert_eq!(ioreg_idle_seconds("    | |   \"HIDIdleTime\" = 5000000000\n"), Some(5));
        assert_eq!(ioreg_idle_seconds("nothing"), None);
        assert_eq!(mutter_idle_seconds("(uint64 61500,)"), Some(61));
        assert_eq!(xprintidle_seconds("12345\n"), Some(12));
    }

    #[test]
    fn voices_from_each_engine() {
        let say = "Alex                en_US    # Most people recognize me by my voice.\nAmelie              fr_CA    # Bonjour\nGood News           en_US    # Fun\n";
        let v = say_voices(say);
        assert_eq!((v[0].name.as_str(), v[0].lang.as_str(), v.len()), ("Alex", "en-US", 3));
        assert_eq!(v[2].name, "Good News");
        let spd = "NAME                 LANGUAGE   VARIANT\nafrikaans            af         none\nenglish              en         none\n";
        assert_eq!(spd_voices(spd).iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["afrikaans", "english"]);
        assert_eq!(windows_voices("Microsoft David Desktop|en-US\n\nbad line\n")[0].lang, "en-US");
    }

    #[test]
    fn a_voice_is_picked_by_name_then_by_language() {
        let v = [
            Voice { name: "Alex".into(), lang: "en-US".into(), event_types: vec![] },
            Voice { name: "Amelie".into(), lang: "fr-CA".into(), event_types: vec![] },
            Voice { name: "Thomas".into(), lang: "fr-FR".into(), event_types: vec![] },
        ];
        assert_eq!(pick_voice(&v, Some("Alex"), Some("fr")).as_deref(), Some("Alex"));
        assert_eq!(pick_voice(&v, Some("Nobody"), Some("fr-FR")).as_deref(), Some("Thomas"));
        assert_eq!(pick_voice(&v, None, Some("fr")).as_deref(), Some("Amelie"));
        assert_eq!(pick_voice(&v, None, Some("de")), None);
        assert_eq!(pick_voice(&v, None, None), None);
    }

    #[test]
    fn xrandr_outputs_with_a_geometry() {
        let t = "Screen 0: minimum 320 x 200\neDP-1 connected primary 1920x1080+0+0 (normal left) 344mm x 193mm\n   1920x1080 60.00*+\nHDMI-1 connected 2560x1440+1920+0 (normal) 597mm x 336mm\nDP-1 disconnected (normal)\n";
        let d = xrandr(t);
        assert_eq!(d.len(), 2);
        assert!(d[0].primary && d[0].internal && !d[1].primary);
        assert_eq!(d[1].bounds, Rect { left: 1920, top: 0, width: 2560, height: 1440 });
        assert!((d[0].dpi_x - 141.7).abs() < 1.0);
        // No primary flag: the first output becomes it.
        assert!(xrandr("DP-1 connected 800x600+0+0 (normal) 300mm x 200mm\n")[0].primary);
    }

    #[test]
    fn lsblk_lists_mounted_units_and_marks_removable_ones() {
        let t = "NAME=\"sda1\" RM=\"0\" SIZE=\"500107862016\" MOUNTPOINT=\"/\" LABEL=\"\" TYPE=\"part\"\nNAME=\"sdb1\" RM=\"1\" SIZE=\"8000000000\" MOUNTPOINT=\"/media/me/MY DISK\" LABEL=\"MY DISK\" TYPE=\"part\"\nNAME=\"sda2\" RM=\"0\" SIZE=\"1\" MOUNTPOINT=\"[SWAP]\" LABEL=\"\" TYPE=\"part\"\nNAME=\"sdc\" RM=\"1\" SIZE=\"1\" MOUNTPOINT=\"\" LABEL=\"\" TYPE=\"disk\"\n";
        let u = lsblk(t);
        assert_eq!(u.len(), 2);
        assert_eq!((u[0].kind, u[0].name.as_str()), (StorageKind::Fixed, "root"));
        assert_eq!((u[1].kind, u[1].name.as_str(), u[1].capacity), (StorageKind::Removable, "MY DISK", 8e9));
    }

    #[test]
    fn df_and_diskutil() {
        let t = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n/dev/disk3s1s1   488245288  10000   400000     3% /\n/dev/disk5s1        7800000   1000  7799000     1% /Volumes/My Stick\n";
        let v = df_posix(t);
        assert_eq!((v[1].0.as_str(), v[1].1.as_str(), v[1].2), ("/dev/disk5s1", "/Volumes/My Stick", 7800000.0 * 1024.0));
        assert!(diskutil_removable("   Device Location:          External\n   Removable Media:          Fixed\n"));
        assert!(diskutil_removable("   Removable Media:          Removable\n"));
        assert!(!diskutil_removable("   Device Location:          Internal\n   Removable Media:          Fixed\n"));
    }

    #[test]
    fn font_lists_are_sorted_unique_families() {
        let f = fc_list("DejaVu Sans,DejaVu Sans Book\nArial\nDejaVu Sans\n.hidden\n");
        assert_eq!(f.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["Arial", "DejaVu Sans"]);
        let reg = "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Fonts\n    Arial (TrueType)    REG_SZ    arial.ttf\n    Arial Bold Italic (TrueType)    REG_SZ    arialbi.ttf\n    Segoe UI & Segoe UI Emoji (TrueType)    REG_SZ    x.ttc\n";
        assert_eq!(windows_font_registry(reg).iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["Arial"]);
    }
}
