//! Lower bound, not a substitute for the signed updater's authoritative check.
//! A possibly reusable file is never charged twice. An unknown layout/volume
//! defers to the installer rather than rejecting a resume or other valid install.
use super::Manifest;
use sha2::{Digest, Sha256};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::{collections::HashMap, fs, io::ErrorKind, path::Path};

const RESERVE: u64 = 32 << 20; // The Windows beta updater's journal/staging reserve.
const GIB: u64 = 1 << 30;

#[link(name = "kernel32")]
extern "system" {
    fn GetDiskFreeSpaceExW(
        dir: *const u16,
        available: *mut u64,
        total: *mut u64,
        free: *mut u64,
    ) -> i32;
}
pub(super) fn available(root: &Path) -> Option<u64> {
    let mut dir: Vec<u16> = root.as_os_str().encode_wide().collect();
    if dir.is_empty() || dir.contains(&0) {
        return None;
    }
    dir.push(0);
    let mut free = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            dir.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

fn length(path: &Path) -> Option<Option<u64>> {
    match path.symlink_metadata() {
        Ok(m) if m.file_attributes() & 0x400 != 0 || !m.is_file() => None,
        Ok(m) => Some(Some(m.len())),
        Err(e) if e.kind() == ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}
fn name_ok(n: &str) -> bool {
    !n.is_empty()
        && !n.contains(['\\', ':', '\0'])
        && n.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
}
fn target_files(root: &Path, manifest: &Manifest) -> Option<u64> {
    // No traversal through reparse points. Never open, hash, write, or delete
    // a player's files. Cache the state of the 1000-entry game's shared parents.
    let meta = root.symlink_metadata().ok()?;
    if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
        return None;
    }
    let state = root.join(".s2-update");
    match state.symlink_metadata() {
        Ok(m) if !m.is_dir() || m.file_attributes() & 0x400 != 0 => return None,
        Err(e) if e.kind() != ErrorKind::NotFound => return None,
        _ => (),
    }
    if length(&state.join("pending.json"))?.is_some() {
        return None;
    }
    let mut dirs = HashMap::new();
    let mut need = RESERVE;
    for (n, e) in &manifest.files {
        if !name_ok(n) {
            return None;
        }
        let mut dir = root.to_path_buf();
        let mut parts = n.split('/').peekable();
        let mut missing = false;
        while let Some(p) = parts.next() {
            dir.push(p);
            if parts.peek().is_none() {
                break;
            }
            if !missing {
                if let Some(known) = dirs.get(&dir) {
                    missing = *known;
                } else {
                    missing = match dir.symlink_metadata() {
                        Ok(m) if m.is_dir() && m.file_attributes() & 0x400 == 0 => false,
                        Err(e) if e.kind() == ErrorKind::NotFound => true,
                        _ => return None,
                    };
                    dirs.insert(dir.clone(), missing);
                }
            }
        }
        if !missing && length(&dir)? == Some(e.size) {
            continue;
        }
        let slot = state.join(format!("{}.new", hex::encode(Sha256::digest(n.as_bytes()))));
        let staged = length(&slot)?.unwrap_or(0).min(e.size);
        // Even unverified/sparse bytes get the benefit of the doubt. The
        // updater itself verifies all staged bytes and checks actual space.
        need = need.checked_add(e.size - staged)?;
    }
    Some(need)
}

fn gib(n: u64, up: bool) -> String {
    let value = (u128::from(n) * 100 + if up { u128::from(GIB) - 1 } else { 0 }) / u128::from(GIB);
    format!("{}.{:02}", value / 100, value % 100)
}
pub(super) fn shortfall(root: &Path, m: &Manifest) -> Option<String> {
    let need = target_files(root, m)?;
    let free = available(root)?;
    message(need, free)
}
fn message(need: u64, free: u64) -> Option<String> {
    (free<need).then(||format!(
        "Not enough space for Beta. The selected drive needs at least {} GiB free; {} GiB is available. Free {} GiB more or use Change Install Location to choose another drive. No need to delete this folder.",
        gib(need,true), gib(free,false), gib(need-free,true)))
}

#[cfg(test)]
mod tests {
    use super::super::ManifestFile;
    use super::*;
    fn fixture() -> Manifest {
        Manifest {
            version: "2.2.7.0".into(),
            files: [
                (
                    "game/a".into(),
                    ManifestFile {
                        size: 100,
                        sha256: String::new(),
                    },
                ),
                (
                    "test.exe".into(),
                    ManifestFile {
                        size: 50,
                        sha256: String::new(),
                    },
                ),
            ]
            .into(),
        }
    }
    #[test]
    fn fresh_and_marker_only_are_exact() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(target_files(d.path(), &fixture()), Some(RESERVE + 150));
        fs::write(d.path().join(".s2-launcher-profile"), b"beta").unwrap();
        fs::create_dir(d.path().join(".s2-update")).unwrap();
        fs::write(d.path().join(".s2-update/writer.lock"), b"").unwrap();
        assert_eq!(target_files(d.path(), &fixture()), Some(RESERVE + 150));
        assert!(available(d.path()).is_some());
    }
    #[test]
    fn existing_and_resume_not_counted_twice() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("game")).unwrap();
        fs::write(d.path().join("game/a"), [0; 100]).unwrap();
        let state = d.path().join(".s2-update");
        fs::create_dir(&state).unwrap();
        let slot = state.join(format!("{}.new", hex::encode(Sha256::digest(b"test.exe"))));
        fs::write(&slot, [0; 17]).unwrap();
        assert_eq!(target_files(d.path(), &fixture()), Some(RESERVE + 33));
        fs::write(&slot, [0; 50]).unwrap();
        assert_eq!(target_files(d.path(), &fixture()), Some(RESERVE));
        fs::write(state.join("pending.json"), b"{}").unwrap();
        assert_eq!(target_files(d.path(), &fixture()), None);
    }
    #[test]
    fn estimate_never_overflows_or_reads_escaped_paths() {
        let d = tempfile::tempdir().unwrap();
        let mut m = fixture();
        m.files.insert(
            "../outside".into(),
            ManifestFile {
                size: 1,
                sha256: String::new(),
            },
        );
        assert!(target_files(d.path(), &m).is_none());
        m.files.remove("../outside");
        m.files.get_mut("test.exe").unwrap().size = u64::MAX;
        assert!(target_files(d.path(), &m).is_none());
    }
    #[test]
    fn only_reports_a_proven_shortfall() {
        let n = 5_993_845_227 + RESERVE;
        assert!(message(n, n).is_none());
        let text = message(n, 4006 << 20).unwrap();
        for part in [
            "5.62 GiB",
            "3.91 GiB",
            "1.71 GiB",
            "Change Install Location",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }
    #[test]
    fn clear_conservative_gib_rounding() {
        assert_eq!(gib(5 * GIB + 1, true), "5.01");
        assert_eq!(gib(5 * GIB + 1, false), "5.00");
    }
}
