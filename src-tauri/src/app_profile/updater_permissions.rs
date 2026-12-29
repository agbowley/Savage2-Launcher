//! Only the exact managed Linux updater executables need this no-download
//! repair. Do not recursively chmod an installed tree or follow user links.
use super::{inventory, Manifest};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

const UPDATERS: [&str; 2] = ["savage2_update", "savage2_update.bin"];

fn execute_mode(mode: u32) -> u32 {
    // Restore execute for already-readable classes; no new read/write bits.
    mode | ((mode & 0o444) >> 2)
}

pub(super) fn needs_repair(root: &Path, manifest: &Manifest) -> Result<bool, String> {
    for name in UPDATERS {
        if !manifest.files.contains_key(name) {
            continue;
        }
        let path = inventory::file(root, name)?;
        let Ok(m) = fs::symlink_metadata(&path) else {
            return Ok(true);
        };
        if !m.is_file()
            || m.nlink() != 1
            || m.mode() & 0o6000 != 0
            || m.mode() & 0o100 == 0
            || execute_mode(m.mode()) != m.mode()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn repair(root: &Path, manifest: &Manifest, skipped: &[String]) -> Result<(), String> {
    for name in UPDATERS {
        if skipped.iter().any(|p| p == name) {
            continue;
        }
        let Some(expected) = manifest.files.get(name) else {
            continue;
        };
        let path = inventory::file(root, name)?;
        let before =
            fs::symlink_metadata(&path).map_err(|e| format!("Cannot inspect {name}: {e}"))?;
        if !before.is_file() || before.nlink() != 1 || before.mode() & 0o6000 != 0 {
            return Err(format!("Cannot safely repair permissions for {name}. Verify the game in a regular installation folder."));
        }
        if before.mode() & 0o100 != 0 && execute_mode(before.mode()) == before.mode() {
            continue;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|e| format!("Cannot open {name}: {e}"))?;
        let opened = file.metadata().map_err(|e| e.to_string())?;
        let same = |meta: &fs::Metadata| {
            meta.is_file()
                && meta.nlink() == 1
                && meta.dev() == before.dev()
                && meta.ino() == before.ino()
                && meta.len() == before.len()
                && meta.mode() == before.mode()
                && meta.mtime() == before.mtime()
                && meta.mtime_nsec() == before.mtime_nsec()
        };
        if !same(&opened) || opened.len() != expected.size {
            return Err(format!("Updater changed: {name}"));
        }
        let mut h = Sha256::new();
        let mut bytes = [0u8; 64 * 1024];
        loop {
            let n = file
                .read(&mut bytes)
                .map_err(|e| format!("Cannot read {name}: {e}"))?;
            if n == 0 {
                break;
            }
            h.update(&bytes[..n]);
        }
        if format!("{:x}", h.finalize()) != expected.sha256 {
            return Err(format!(
                "Updater {name} failed verification; repair the installation."
            ));
        }
        if !same(&file.metadata().map_err(|e| e.to_string())?)
            || !same(&fs::symlink_metadata(&path).map_err(|e| e.to_string())?)
        {
            return Err(format!("Updater changed during permissions repair: {name}"));
        }
        let mode = execute_mode(opened.mode());
        // Cannot make an owner-unreadable file an executable by changing mode classes.
        if mode & 0o100 == 0 {
            return Err(format!("Updater is not owner-readable: {name}"));
        }
        file.set_permissions(fs::Permissions::from_mode(mode & 0o7777))
            .map_err(|e| format!("Cannot restore executable permission of {name}: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_profile::ManifestFile;
    fn manifest() -> Manifest {
        Manifest {
            version: "test".into(),
            files: UPDATERS
                .into_iter()
                .map(|name| {
                    (
                        name.into(),
                        ManifestFile {
                            sha256: format!("{:x}", Sha256::digest(b"verified updater")),
                            size: 16,
                        },
                    )
                })
                .collect(),
        }
    }
    fn write(root: &Path, name: &str, bytes: &[u8], mode: u32) {
        let path = root.join(name);
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    #[test]
    fn only_verified_updaters_repaired_on_no_download() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let m = manifest();
        write(root, UPDATERS[0], b"verified updater", 0o600);
        write(root, UPDATERS[1], b"verified updater", 0o644);
        write(root, "user-mod.sh", b"user", 0o644);
        assert!(needs_repair(root, &m).unwrap());
        repair(root, &m, &[]).unwrap();
        assert!(!needs_repair(root, &m).unwrap());
        assert_eq!(
            fs::metadata(root.join(UPDATERS[0])).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(root.join(UPDATERS[1])).unwrap().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(root.join("user-mod.sh")).unwrap().mode() & 0o777,
            0o644
        );
    }
    #[test]
    fn rejects_corrupt_symlink_and_hardlink_without_chmod() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let m = manifest();
        write(root, UPDATERS[0], b"invalid updater!", 0o644);
        assert!(repair(root, &m, &[]).is_err());
        assert_eq!(
            fs::metadata(root.join(UPDATERS[0])).unwrap().mode() & 0o777,
            0o644
        );
        fs::remove_file(root.join(UPDATERS[0])).unwrap();
        write(root, "other", b"verified updater", 0o644);
        fs::hard_link(root.join("other"), root.join(UPDATERS[0])).unwrap();
        assert!(repair(root, &m, &[]).is_err());
        assert_eq!(
            fs::metadata(root.join("other")).unwrap().mode() & 0o777,
            0o644
        );
        fs::remove_file(root.join(UPDATERS[0])).unwrap();
        symlink(root.join("other"), root.join(UPDATERS[0])).unwrap();
        assert!(repair(root, &m, &[]).is_err());
        assert_eq!(
            fs::metadata(root.join("other")).unwrap().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn leaves_legacy_unavailable_updater_as_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let m = manifest();
        write(root, UPDATERS[1], b"verified updater", 0o644);
        repair(root, &m, &[UPDATERS[0].to_owned()]).unwrap();
        assert!(!root.join(UPDATERS[0]).exists());
        assert_eq!(
            fs::metadata(root.join(UPDATERS[1])).unwrap().mode() & 0o777,
            0o755
        );
    }
}
