//! Native messaging host manifests: where Chrome looks for them, and what it checks.
//!
//! Signet reads Chrome's and Chromium's locations (so hosts installed for them keep working) after its own folder.

use super::{FORBIDDEN, INVALID_NAME, NOT_FOUND};
use crate::commands::CommandPlatform;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// A host manifest that passed the checks.
#[derive(Debug, Clone, PartialEq)]
pub struct HostManifest {
    pub name: String,
    pub description: String,
    /// Program to start. Absolute (a relative Windows path is resolved against the manifest's folder).
    pub path: PathBuf,
    /// Folder of the manifest file (the host runs there).
    pub dir: PathBuf,
}

/// Where manifests can be: files `<name>.json` in `dirs`, and registry keys (Windows) whose default value is the file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Locations {
    pub dirs: Vec<PathBuf>,
    pub registry_keys: Vec<String>,
}

/// `[a-z0-9_]` words separated by single dots, as Chrome accepts.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.split('.').all(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
}

/// The origin Chrome passes to the host and matches against `allowed_origins`.
pub fn origin_of(extension_id: &str) -> String {
    format!("chrome-extension://{extension_id}/")
}

/// The locations for a platform. `home` is the user's home (or `%APPDATA%`-independent), `own` Signet's data folder.
pub fn locations(platform: CommandPlatform, home: Option<&Path>, own: &Path) -> Locations {
    let mut l = Locations { dirs: vec![own.join("NativeMessagingHosts")], registry_keys: vec![] };
    let user = |l: &mut Locations, rel: &str| {
        if let Some(h) = home {
            l.dirs.push(h.join(rel));
        }
    };
    match platform {
        CommandPlatform::Darwin => {
            for vendor in ["Google/Chrome", "Chromium"] {
                user(&mut l, &format!("Library/Application Support/{vendor}/NativeMessagingHosts"));
            }
            l.dirs.push("/Library/Google/Chrome/NativeMessagingHosts".into());
            l.dirs.push("/Library/Application Support/Chromium/NativeMessagingHosts".into());
        }
        CommandPlatform::Linux => {
            for vendor in ["google-chrome", "chromium"] {
                user(&mut l, &format!(".config/{vendor}/NativeMessagingHosts"));
            }
            l.dirs.push("/etc/opt/chrome/native-messaging-hosts".into());
            l.dirs.push("/etc/chromium/native-messaging-hosts".into());
        }
        CommandPlatform::Win32 => {
            for hive in ["HKCU", "HKLM"] {
                for vendor in ["Google\\Chrome", "Chromium"] {
                    l.registry_keys.push(format!("{hive}\\Software\\{vendor}\\NativeMessagingHosts"));
                }
            }
        }
    }
    l
}

/// `reg query <key> /ve` prints `    (Default)    REG_SZ    C:\path\host.json`: the data of the default value.
pub fn parse_reg_default(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let t = line.trim();
        let rest = t.strip_prefix("(Default)").or_else(|| t.strip_prefix("<NO NAME>"))?;
        let (_, data) = rest.trim_start().split_once("REG_SZ").or_else(|| rest.trim_start().split_once("REG_EXPAND_SZ"))?;
        let d = data.trim();
        (!d.is_empty()).then(|| d.to_string())
    })
}

#[cfg(windows)]
fn registry_file(key: &str) -> Option<PathBuf> {
    let out = std::process::Command::new("reg").args(["query", key, "/ve"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_reg_default(&String::from_utf8_lossy(&out.stdout)).map(PathBuf::from)
}

#[cfg(not(windows))]
fn registry_file(_key: &str) -> Option<PathBuf> {
    None
}

/// Finds, parses and checks the manifest of `host` for `extension_id`. The error is the text Chrome gives.
pub fn find(host: &str, extension_id: &str, loc: &Locations) -> Result<HostManifest, &'static str> {
    find_with(host, extension_id, loc, &registry_file)
}

/// [`find`] with the registry lookup injected.
pub fn find_with(host: &str, extension_id: &str, loc: &Locations, registry: &dyn Fn(&str) -> Option<PathBuf>) -> Result<HostManifest, &'static str> {
    if !valid_name(host) {
        return Err(INVALID_NAME);
    }
    let mut files: Vec<PathBuf> = loc.dirs.iter().map(|d| d.join(format!("{host}.json"))).collect();
    files.extend(loc.registry_keys.iter().filter_map(|k| registry(&format!("{k}\\{host}"))));
    // The first manifest that exists is the one: a broken one does not fall through to a later location.
    let Some(file) = files.into_iter().find(|f| f.is_file()) else { return Err(NOT_FOUND) };
    let text = std::fs::read_to_string(&file).map_err(|_| NOT_FOUND)?;
    parse(&text, host, extension_id, &file)
}

/// Checks a manifest's content.
pub fn parse(text: &str, host: &str, extension_id: &str, file: &Path) -> Result<HostManifest, &'static str> {
    let v: Value = serde_json::from_str(text).map_err(|_| NOT_FOUND)?;
    let str_of = |k: &str| v.get(k).and_then(|s| s.as_str());
    if str_of("name") != Some(host) || str_of("type") != Some("stdio") {
        return Err(NOT_FOUND);
    }
    let dir = file.parent().map(Path::to_path_buf).unwrap_or_default();
    let path = PathBuf::from(str_of("path").ok_or(NOT_FOUND)?);
    // Chrome wants an absolute path on macOS and Linux; Windows also takes one relative to the manifest.
    let path = if path.is_absolute() {
        path
    } else if cfg!(windows) {
        dir.join(path)
    } else {
        return Err(NOT_FOUND);
    };
    let origin = origin_of(extension_id);
    let allowed = v.get("allowed_origins").and_then(|a| a.as_array()).is_some_and(|a| a.iter().any(|o| o.as_str() == Some(origin.as_str())));
    if !allowed {
        return Err(FORBIDDEN);
    }
    Ok(HostManifest { name: host.to_string(), description: str_of("description").unwrap_or("").to_string(), path, dir })
}

#[cfg(test)]
mod tests {
    use super::*;

    const E: &str = "abcdefghijklmnopabcdefghijklmnop";

    fn write(dir: &Path, name: &str, body: &str) {
        std::fs::write(dir.join(format!("{name}.json")), body).unwrap();
    }

    fn body(name: &str, path: &str, origins: &str) -> String {
        format!(r#"{{ "name": "{name}", "description": "d", "path": {path:?}, "type": "stdio", "allowed_origins": [{origins}] }}"#)
    }

    #[test]
    fn names_follow_chromes_rule() {
        for ok in ["com.example.host", "a", "my_host2"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", ".a", "a.", "a..b", "Com.example", "a-b", "a b", "../x"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn locations_per_platform() {
        let home = Path::new("/home/u");
        let own = Path::new("/data");
        let mac = locations(CommandPlatform::Darwin, Some(home), own);
        assert_eq!(mac.dirs[0], Path::new("/data/NativeMessagingHosts"));
        assert!(mac.dirs.contains(&PathBuf::from("/home/u/Library/Application Support/Google/Chrome/NativeMessagingHosts")));
        assert!(mac.dirs.contains(&PathBuf::from("/Library/Google/Chrome/NativeMessagingHosts")));
        let linux = locations(CommandPlatform::Linux, Some(home), own);
        assert!(linux.dirs.contains(&PathBuf::from("/home/u/.config/google-chrome/NativeMessagingHosts")));
        assert!(linux.dirs.contains(&PathBuf::from("/etc/opt/chrome/native-messaging-hosts")));
        assert!(linux.dirs.contains(&PathBuf::from("/etc/chromium/native-messaging-hosts")));
        let win = locations(CommandPlatform::Win32, None, own);
        assert_eq!(win.registry_keys[0], "HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts");
        assert!(win.registry_keys.iter().any(|k| k.starts_with("HKLM")));
    }

    #[test]
    fn the_registry_default_value_is_parsed() {
        let out = "\r\nHKEY_CURRENT_USER\\Software\\Google\\Chrome\\NativeMessagingHosts\\com.x\r\n    (Default)    REG_SZ    C:\\Program Files\\x\\host.json\r\n\r\n";
        assert_eq!(parse_reg_default(out).as_deref(), Some("C:\\Program Files\\x\\host.json"));
        assert_eq!(parse_reg_default("ERROR: nothing"), None);
    }

    #[test]
    fn the_first_location_with_a_manifest_wins_and_the_origin_is_checked() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let abs = if cfg!(windows) { "C:\\bin\\host.exe" } else { "/bin/host" };
        write(b.path(), "com.x", &body("com.x", abs, &format!("\"{}\"", origin_of(E))));
        let loc = Locations { dirs: vec![a.path().to_path_buf(), b.path().to_path_buf()], registry_keys: vec![] };
        let m = find("com.x", E, &loc).unwrap();
        assert_eq!(m.path, Path::new(abs));
        assert_eq!(m.dir, b.path());
        assert_eq!(find("com.x", "pppppppppppppppppppppppppppppppp", &loc), Err(FORBIDDEN));
        assert_eq!(find("com.y", E, &loc), Err(NOT_FOUND));
        assert_eq!(find("Bad Name", E, &loc), Err(INVALID_NAME));
    }

    #[test]
    fn a_manifest_that_does_not_match_its_file_or_is_not_stdio_is_not_found() {
        let d = tempfile::tempdir().unwrap();
        let origins = format!("\"{}\"", origin_of(E));
        write(d.path(), "com.x", &body("com.other", "/bin/h", &origins));
        write(d.path(), "com.y", &body("com.y", "/bin/h", &origins).replace("stdio", "pipe"));
        write(d.path(), "com.z", "not json");
        write(d.path(), "com.rel", &body("com.rel", "bin/h", &origins));
        let loc = Locations { dirs: vec![d.path().to_path_buf()], registry_keys: vec![] };
        for h in ["com.x", "com.y", "com.z"] {
            assert_eq!(find(h, E, &loc), Err(NOT_FOUND), "{h}");
        }
        if !cfg!(windows) {
            assert_eq!(find("com.rel", E, &loc), Err(NOT_FOUND), "relative paths are refused outside Windows");
        }
    }

    #[test]
    fn the_registry_is_consulted_after_the_folders() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("reg.json");
        let abs = if cfg!(windows) { "C:\\bin\\host.exe" } else { "/bin/host" };
        std::fs::write(&file, body("com.reg", abs, &format!("\"{}\"", origin_of(E)))).unwrap();
        let loc = Locations { dirs: vec![], registry_keys: vec!["HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts".into()] };
        let f = file.clone();
        let reg = move |k: &str| (k == "HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\com.reg").then(|| f.clone());
        assert_eq!(find_with("com.reg", E, &loc, &reg).unwrap().dir, d.path());
    }
}
