//! Confine inventory operations to regular files below the game directory.
use super::Manifest;
use std::{
    collections::BTreeSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

pub fn file(root: &Path, name: &str) -> Result<PathBuf, String> {
    let mut path = root.to_owned();
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        let stem = part
            .split('.')
            .next()
            .unwrap()
            .trim_end()
            .to_ascii_uppercase();
        let device = matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(*prefix).is_some_and(|suffix| {
                suffix.chars().count() == 1 && "0123456789¹²³".contains(suffix)
            })
        });
        if part.is_empty()
            || part.ends_with(['.', ' '])
            || part.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
            || part.chars().any(char::is_control)
            || device
        {
            return Err(format!("Invalid game file path: {name}"));
        }
        path.push(part);
        match path.symlink_metadata() {
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        return Err(format!(
                            "Cannot manage a Windows reparse point: {}",
                            path.display()
                        ));
                    }
                }
                let expected = if parts.peek().is_some() {
                    meta.is_dir()
                } else {
                    meta.is_file()
                };
                if !expected || meta.is_symlink() {
                    return Err(format!(
                        "Unexpected game file or directory: {}",
                        path.display()
                    ));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Cannot inspect {}: {e}", path.display())),
        }
    }
    Ok(path)
}

/// Parallel updates may not have multiple logical owners of one path, including
/// shared case-folded prefixes on Windows/macOS, or a file used as a directory.
pub(super) fn validate_update_paths(manifest:&Manifest)->Result<(),String>{
    validate_paths(manifest, cfg!(any(windows,target_os="macos")))
}
/// Volumes mounted on Linux may themselves be case-insensitive. Preserve
/// their prior sequential semantics rather than race ambiguous destinations.
pub(super) fn parallel_safe(manifest:&Manifest)->bool{
    validate_paths(manifest,true).is_ok()
}
fn validate_paths(manifest:&Manifest, fold:bool)->Result<(),String>{
    use std::collections::BTreeMap;
    let mut paths:BTreeMap<String,(String,bool)>=BTreeMap::new();
    for name in manifest.files.keys(){
        if name.to_ascii_lowercase().starts_with(".s2-launcher-") {
            return Err(format!("Reserved launcher recovery path: {name}"));
        }
        let components:Vec<_>=name.split('/').collect();
        let mut exact=String::new();
        for (i,part) in components.iter().enumerate(){
            if i!=0{exact.push('/');}
            exact.push_str(part);
            let key=if fold{exact.to_lowercase()}else{exact.clone()};
            let file=i+1==components.len();
            if let Some((previous,was_file))=paths.get(&key){
                if previous!=&exact || file || *was_file{
                    return Err(format!("Conflicting manifest destinations: {previous} and {exact}"));
                }
            }else{paths.insert(key,(exact.clone(),file));}
        }
    }
    Ok(())
}

pub fn remove(root: &Path, manifest: &Manifest, beta: bool, autoexec: &str) -> Result<(), String> {
    let mut names: Vec<&str> = Vec::new();
    for name in manifest.files.keys() {
        let lower = name.to_ascii_lowercase();
        if matches!(lower.as_str(), "game/autoexec.cfg" | "manifest.json") {
            continue;
        }
        if lower.starts_with(".s2-")
            || matches!(lower.as_str(), "startup.cfg" | "game/startup.cfg")
            || (lower.starts_with("game/replays/") && !lower.starts_with("game/replays/tutorial/"))
        {
            return Err(format!("Reserved game file: {name}"));
        }
        names.push(name);
    }
    let cfg = file(root, "game/autoexec.cfg")?;
    match fs::read(&cfg) {
        Ok(bytes) if bytes == autoexec.as_bytes() => names.push("game/autoexec.cfg"),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Cannot inspect {}: {e}", cfg.display())),
    }
    names.push("manifest.json");
    if beta {
        names.extend([
            ".s2-update/installed-backup.json",
            ".s2-update/installed.json",
        ]);
    }
    // Preflight before deleting anything. Keep the receipt until game files are gone.
    for name in &names {
        file(root, name)?;
    }
    let mut parents = BTreeSet::new();
    for name in names {
        let path = file(root, name)?;
        match fs::remove_file(&path) {
            Ok(()) => {
                for dir in path.ancestors().skip(1).take_while(|dir| *dir != root) {
                    parents.insert(dir.to_owned());
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Cannot remove {}: {e}", path.display())),
        }
    }
    // Prune only parents of removed files. Never walk mods or unrelated directories.
    for dir in parents.into_iter().rev() {
        let _ = fs::remove_dir(dir);
    }
    let _ = fs::remove_dir(root);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_profile::ManifestFile;

    fn inventory(names: &[&str]) -> Manifest {
        Manifest {
            version: "test".into(),
            files: names
                .iter()
                .map(|name| {
                    (
                        name.to_string(),
                        ManifestFile {
                            size: 0,
                            sha256: String::new(),
                        },
                    )
                })
                .collect(),
        }
    }

    // Optional compatibility check against locally cached release manifests.
    // Only probe paths in fresh temporary folders, never an actual installation.
    #[test]
    fn rejects_parallel_path_aliases_and_file_directory_conflicts(){
        for names in [["game/a","game/A"],["Game/a","game/b"],["game/a","game/a/b"]]{
            assert!(validate_paths(&inventory(&names),true).is_err());
        }
        assert!(validate_paths(&inventory(&["game/a","game/b"]),true).is_ok());
        assert!(!parallel_safe(&inventory(&["Game/a","game/b"])));
        assert!(parallel_safe(&inventory(&["game/a","game/b"])));
    }

    #[test]
    #[ignore = "requires S2_QA_MANIFEST_DIR with latest, beta and legacy JSON files"]
    fn published_windows_inventories() {
        let source = PathBuf::from(std::env::var_os("S2_QA_MANIFEST_DIR").unwrap());
        for profile in ["latest", "beta", "legacy"] {
            let data = fs::read(source.join(format!("{profile}.json"))).unwrap();
            let manifest: Manifest = serde_json::from_slice(&data).unwrap();
            assert!(manifest.files.contains_key("savage2.exe"));
            let dir = tempfile::tempdir().unwrap();
            let game = dir.path().join("Games é").join(profile);
            fs::create_dir_all(&game).unwrap();
            fs::write(game.join("manifest.json"), &data).unwrap();
            fs::write(game.join("savage2.exe"), b"placeholder").unwrap();
            fs::write(game.join("user.txt"), b"unrelated").unwrap();
            assert!(crate::destination::local_manifest(&game).is_some());
            remove(&game, &manifest, profile == "beta", "").unwrap();
            assert!(!game.join("savage2.exe").exists());
            assert!(game.join("user.txt").exists());
            println!("{profile}: {} paths checked", manifest.files.len());
        }
    }

    #[test]
    fn invalid_inventory_is_rejected_before_removal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("game.bin"), b"original").unwrap();
        for bad in [
            "",
            "../other",
            "/absolute",
            "game/C:/other",
            "a\\b",
            "aux.txt",
            "file:stream",
            "game/./x",
            "game//x",
            ".s2-update/installed.json",
            "game.bin/nested",
            "x. /file",
            "game/replays/user.demo",
        ] {
            assert!(
                remove(root, &inventory(&["game.bin", bad]), true, "").is_err(),
                "{bad}"
            );
            assert!(root.join("game.bin").is_file());
        }
    }

    #[test]
    fn only_owned_files_and_parents_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("game/mods/empty")).unwrap();
        fs::create_dir_all(root.join("game/maps")).unwrap();
        fs::create_dir_all(root.join(".s2-update")).unwrap();
        for name in [
            "game/maps/map",
            "game/mods/custom",
            "game/autoexec.cfg",
            "manifest.json",
            ".s2-update/installed.json",
            ".s2-update/installed-backup.json",
        ] {
            fs::write(root.join(name), b"custom").unwrap();
        }
        remove(
            root,
            &inventory(&["game/maps/map", "missing", "game/autoexec.cfg"]),
            true,
            "ours",
        )
        .unwrap();
        for name in ["game/maps", "manifest.json", ".s2-update"] {
            assert!(!root.join(name).exists());
        }
        assert!(root.join("game/mods/empty").is_dir());
        assert!(root.join("game/mods/custom").is_file());
        assert!(root.join("game/autoexec.cfg").is_file());
        remove(root, &inventory(&["missing"]), false, "custom").unwrap();
        assert!(!root.join("game/autoexec.cfg").exists());
    }

    #[cfg(windows)]
    #[test]
    fn locked_file_keeps_inventory_for_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join(".s2-update")).unwrap();
        for name in ["game.bin", ".s2-update/installed.json", "manifest.json"] {
            fs::write(root.join(name), b"original").unwrap();
        }
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(root.join("game.bin"))
            .unwrap();
        assert!(remove(root, &inventory(&["game.bin"]), true, "").is_err());
        assert!(root.join(".s2-update/installed.json").is_file());
        assert!(root.join("manifest.json").is_file());
        drop(lock);
        remove(root, &inventory(&["game.bin"]), true, "").unwrap();
        assert!(!root.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_links_to_unowned_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("game")).unwrap();
        assert!(file(&root, "game/unowned").is_err());
    }
}
