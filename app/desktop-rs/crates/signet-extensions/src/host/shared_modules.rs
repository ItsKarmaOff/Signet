//! Shared modules: an extension with `export` in its manifest is a bundle of files other extensions `import`. Chrome
//! serves a missing file of the importer from its modules. Signet copies the module's files into the importer's own
//! folder when the importer is installed or either side is updated (the importer's files win; a marker file lists what
//! was copied so a newer module replaces exactly that). Unpacked importers are left alone: Signet never writes into a
//! developer's folder.

use super::{Effect, ExtensionHost};
use crate::common::Emitter;
use crate::crx::{CrxError, Fetcher};
use crate::registry::{Installed, Source};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// `(module id, minimum_version)` of every `import` entry.
pub fn imports_of(manifest: &Value) -> Vec<(String, Option<String>)> {
    manifest
        .get("import")
        .and_then(|i| i.as_array())
        .map(|a| a.iter().filter_map(|e| Some((e.get("id")?.as_str()?.to_string(), e.get("minimum_version").and_then(|v| v.as_str()).map(String::from)))).collect())
        .unwrap_or_default()
}

pub fn is_module(manifest: &Value) -> bool {
    manifest.get("export").is_some()
}

/// A module may list the extensions allowed to import it (`export.allowlist`); without a list anybody may.
pub fn export_allows(manifest: &Value, importer: &str) -> bool {
    match manifest.get("export").and_then(|e| e.get("allowlist")).and_then(|a| a.as_array()) {
        Some(list) => list.iter().any(|i| i.as_str() == Some(importer)),
        None => true,
    }
}

fn marker_path(importer_dir: &Path, module: &str) -> PathBuf {
    importer_dir.join(format!(".signet-shared-{module}.json"))
}

/// Files of a folder, relative, without the ones a module never lends.
fn lendable(dir: &Path) -> Vec<PathBuf> {
    fn walk(root: &Path, at: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(at) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).map(Path::to_path_buf).unwrap_or_default();
            let top = rel.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
            if top == "manifest.json" || top == "_metadata" || top.starts_with(".signet-shared") {
                continue;
            }
            if p.is_dir() {
                walk(root, &p, out);
            } else if p.is_file() {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Copies the files of `module_dir` that `importer_dir` lacks, after removing what an earlier copy of this module left.
/// Returns how many files were copied.
pub fn link(module_id: &str, module_version: &str, module_dir: &Path, importer_dir: &Path) -> std::io::Result<usize> {
    let marker = marker_path(importer_dir, module_id);
    if let Some(old) = std::fs::read_to_string(&marker).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        for f in old.get("files").and_then(|f| f.as_array()).into_iter().flatten().filter_map(|f| f.as_str()) {
            // Only plain relative paths: the marker is a file in the extension's folder, treat it as untrusted.
            if !f.contains("..") && !Path::new(f).is_absolute() {
                let _ = std::fs::remove_file(importer_dir.join(f));
            }
        }
    }
    let mut copied = Vec::new();
    for rel in lendable(module_dir) {
        let to = importer_dir.join(&rel);
        if to.exists() {
            continue;
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(module_dir.join(&rel), &to)?;
        copied.push(rel.to_string_lossy().replace('\\', "/"));
    }
    let n = copied.len();
    crate::common::write_atomic(&marker, json!({ "version": module_version, "files": copied }).to_string().as_bytes())?;
    Ok(n)
}

impl ExtensionHost {
    pub(crate) fn is_shared_module(i: &Installed) -> bool {
        is_module(&i.manifest.raw)
    }

    /// Before an importer is registered: installs the modules it imports that are missing or too old. Blocking.
    pub(crate) fn install_missing_imports(&mut self, fetcher: &dyn Fetcher, dir: &Path) -> Result<Vec<Effect>, CrxError> {
        let mut fx = Vec::new();
        let Ok(manifest) = crate::registry::read_manifest(dir) else { return Ok(fx) };
        for (id, min) in imports_of(&manifest.raw) {
            let ok = self.registry.get(&id).is_some_and(|m| min.as_deref().is_none_or(|min| crate::manifest::compare_versions(&m.version, min) != std::cmp::Ordering::Less));
            if !ok {
                let installed = crate::crx::install_from_store(fetcher, &id, &self.cfg.prodversion, self.registry.extensions_dir())?;
                fx.extend(self.register_installed(installed.id, installed.dir));
            }
        }
        Ok(fx)
    }

    /// Copies the modules `importer` imports into its folder. Problems come back as log lines.
    pub(crate) fn link_shared_modules(&mut self, importer: &str) -> Vec<String> {
        let mut problems = Vec::new();
        let Some(item) = self.registry.get(importer) else { return problems };
        if item.source == Source::Unpacked {
            return problems;
        }
        let dir = item.dir.clone();
        for (id, _) in imports_of(&item.manifest.raw) {
            match self.registry.get(&id) {
                Some(m) if !export_allows(&m.manifest.raw, importer) => problems.push(format!("[extensions] shared module {id} does not allow {importer}")),
                Some(m) => {
                    if let Err(e) = link(&id, &m.version, &m.dir, &dir) {
                        problems.push(format!("[extensions] cannot use shared module {id} for {importer}: {e}"));
                    }
                }
                None => problems.push(format!("[extensions] {importer} imports shared module {id}, which is not installed")),
            }
        }
        problems
    }

    /// A module was installed or updated: its importers get its files again and `onInstalled` (`shared_module_update`).
    pub(crate) fn shared_module_updated(&mut self, module: &str, previous: Option<&str>) -> Vec<Effect> {
        let importers: Vec<String> = self.registry.list().iter().filter(|i| imports_of(&i.manifest.raw).iter().any(|(id, _)| id == module)).map(|i| i.id.clone()).collect();
        let mut fx = Vec::new();
        for id in importers {
            fx.extend(self.link_shared_modules(&id).into_iter().map(Effect::Log));
            if self.active.contains(&id) {
                let mut details = json!({ "reason": "shared_module_update", "id": module });
                if let Some(p) = previous {
                    details["previousVersion"] = json!(p);
                }
                self.out.emit(&id, "runtime.onInstalled", vec![details], true, true);
            }
        }
        fx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostConfig;
    use crate::manifest::Manifest;

    fn write(dir: &Path, rel: &str, text: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("dirs");
        std::fs::write(p, text).expect("file");
    }

    fn add(h: &mut ExtensionHost, root: &Path, id_char: char, name: &str, source: Source, extra: Value) -> (String, PathBuf) {
        let dir = root.join(name);
        let mut m = json!({ "manifest_version": 3, "name": name, "version": "1.0" });
        for (k, v) in extra.as_object().expect("object") {
            m[k] = v.clone();
        }
        write(&dir, "manifest.json", &m.to_string());
        let manifest = Manifest::from_value(m).expect("manifest");
        let id = id_char.to_string().repeat(32);
        h.registry.add(Installed { id: id.clone(), version: manifest.version.clone(), name: name.into(), dir: dir.clone(), source, enabled: true, installed_at: 0, manifest }, 1);
        (id, dir)
    }

    #[test]
    fn manifest_helpers() {
        let m = json!({ "import": [{ "id": "a", "minimum_version": "2" }, { "id": "b" }, { "nope": 1 }], "export": { "allowlist": ["x"] } });
        assert_eq!(imports_of(&m), vec![("a".into(), Some("2".into())), ("b".into(), None)]);
        assert!(is_module(&m) && !is_module(&json!({})));
        assert!(export_allows(&m, "x") && !export_allows(&m, "y"));
        assert!(export_allows(&json!({ "export": {} }), "anyone"));
    }

    #[test]
    fn importers_get_missing_files_and_keep_their_own() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let (module, mdir) = add(&mut h, d.path(), 'm', "module", Source::Store, json!({ "export": {} }));
        write(&mdir, "lib/util.js", "module util");
        write(&mdir, "shared.css", "module css");
        write(&mdir, "same.txt", "module same");
        let (importer, idir) = add(&mut h, d.path(), 'i', "importer", Source::Store, json!({ "import": [{ "id": module }] }));
        write(&idir, "same.txt", "importer same");
        assert!(h.link_shared_modules(&importer).is_empty());
        assert_eq!(std::fs::read_to_string(idir.join("lib/util.js")).expect("copied"), "module util");
        assert_eq!(std::fs::read_to_string(idir.join("same.txt")).expect("kept"), "importer same");
        assert_eq!(std::fs::read_to_string(idir.join("manifest.json")).expect("manifest").contains("importer"), true, "the manifest is never lent");
    }

    #[test]
    fn a_newer_module_replaces_exactly_what_it_lent() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let (module, mdir) = add(&mut h, d.path(), 'm', "module", Source::Store, json!({ "export": {} }));
        write(&mdir, "old.js", "old");
        write(&mdir, "kept.js", "v1");
        let (importer, idir) = add(&mut h, d.path(), 'i', "importer", Source::Store, json!({ "import": [{ "id": module }] }));
        write(&idir, "own.js", "own");
        h.link_shared_modules(&importer);
        assert!(idir.join("old.js").exists());
        std::fs::remove_file(mdir.join("old.js")).expect("remove");
        write(&mdir, "kept.js", "v2");
        write(&mdir, "new.js", "new");
        h.link_shared_modules(&importer);
        assert!(!idir.join("old.js").exists(), "a file the module dropped goes away");
        assert_eq!(std::fs::read_to_string(idir.join("kept.js")).expect("kept"), "v2");
        assert!(idir.join("new.js").exists() && idir.join("own.js").exists());
    }

    #[test]
    fn the_allowlist_unpacked_importers_and_missing_modules_are_respected() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let (module, mdir) = add(&mut h, d.path(), 'm', "module", Source::Store, json!({ "export": { "allowlist": ["z".repeat(32)] } }));
        write(&mdir, "lib.js", "x");
        let (importer, idir) = add(&mut h, d.path(), 'i', "importer", Source::Store, json!({ "import": [{ "id": module }, { "id": "q".repeat(32) }] }));
        let problems = h.link_shared_modules(&importer);
        assert_eq!(problems.len(), 2);
        assert!(!idir.join("lib.js").exists());
        let (dev, ddir) = add(&mut h, d.path(), 'd', "dev", Source::Unpacked, json!({ "import": [{ "id": module }] }));
        assert!(h.link_shared_modules(&dev).is_empty());
        assert!(!ddir.join("lib.js").exists(), "a developer's folder is never written to");
    }

    #[test]
    fn a_module_update_tells_its_importers() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let (module, mdir) = add(&mut h, d.path(), 'm', "module", Source::Store, json!({ "export": {} }));
        write(&mdir, "lib.js", "x");
        let (importer, _) = add(&mut h, d.path(), 'i', "importer", Source::Store, json!({ "import": [{ "id": module }] }));
        let mut fx = vec![];
        h.activate(&importer, &mut fx);
        h.shared_module_updated(&module, Some("0.9"));
        let mut out = vec![];
        h.pump(&mut out);
        let got = out.iter().find_map(|e| if let Effect::Router(crate::router::RouterAction::DeliverRunning { name, args, .. }) = e { (name == "runtime.onInstalled").then(|| args.clone()) } else { None });
        assert_eq!(got, Some(vec![json!({ "reason": "shared_module_update", "id": module, "previousVersion": "0.9" })]));
    }

    #[test]
    fn modules_are_hidden_from_the_lists() {
        let d = tempfile::tempdir().expect("tempdir");
        let mut h = ExtensionHost::new(HostConfig::new(d.path()));
        let (module, _) = add(&mut h, d.path(), 'm', "module", Source::Store, json!({ "export": {} }));
        let (importer, _) = add(&mut h, d.path(), 'i', "importer", Source::Store, json!({}));
        let ids: Vec<String> = h.infos().into_iter().map(|i| i.id).collect();
        assert!(ids.contains(&importer) && !ids.contains(&module));
        let all = h.management_all();
        assert!(all.iter().all(|i| i["id"] != json!(module)) && all.iter().any(|i| i["id"] == json!(importer)));
    }
}
