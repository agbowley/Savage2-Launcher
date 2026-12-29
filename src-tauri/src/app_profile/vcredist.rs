//! Windows x64 runtime repair uses only the exact Microsoft-authenticated
//! package shipped in the current stable game release. New redistributable
//! builds require a reviewed pin; a PE version resource alone is not trust.
pub(super) type Version = [u32; 4];
pub(super) const REQUIRED: Version = [14, 42, 34438, 0];
pub(super) const SHA256: &str = "8f9fb1b3cfe6e5092cf1225ecd6659dab7ce50b8bf935cb79bfede1f3c895240";
pub(super) const SIZE: u64 = 25_641_968;
pub(super) const REPAIR:&str="Install the official Microsoft Visual C++ 2015-2022 x64 Redistributable or verify your game installation, then restart the launcher.";
pub(super) const RESTART_REQUIRED:&str="The Visual C++ runtime is installed but Windows needs a restart. Restart Windows before playing.";
pub(super) const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(15 * 60);
pub(super) fn current(has_x64_package: bool, x64: Option<Version>, x86: Option<Version>) -> bool {
    if has_x64_package {
        x64.is_some_and(|v| v >= REQUIRED)
    } else {
        x64.is_some() || x86.is_some()
    }
}
pub(super) fn package_allowed(size: u64, digest: &str) -> bool {
    size == SIZE && digest == SHA256
}
pub(super) fn accepted_exit(code: u32) -> bool {
    matches!(code, 0 | 1638 | 3010)
}
pub(super) fn on_cooldown(elapsed: Option<std::time::Duration>, explicit: bool) -> bool {
    !explicit && elapsed.is_some_and(|t| t < COOLDOWN)
}
/// A 3010 exit requires restart even when registry setup has already updated
/// the version. Keep that warning for subsequent Plays in this launcher process.
pub(super) struct RestartLatch(std::sync::atomic::AtomicBool);
impl RestartLatch {
    pub(super) const fn new() -> Self {
        Self(std::sync::atomic::AtomicBool::new(false))
    }
    pub(super) fn note_exit(&self, code: u32) {
        if code == 3010 {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    pub(super) fn needs_restart(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}
fn registry_version(
    installed: Option<u32>,
    major: Option<u32>,
    minor: Option<u32>,
    build: Option<u32>,
    revision: Option<u32>,
) -> Option<Version> {
    if installed != Some(1) {
        return None;
    }
    Some([major?, minor?, build?, revision?])
}

/// Read exact typed DWORD values in the appropriate registry view, using Win32
/// rather than a PATH-resolved executable.
#[cfg(windows)]
pub(super) fn query(arch: &str) -> Option<Version> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            hkey: isize,
            subkey: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut u32,
            size: *mut u32,
        ) -> i32;
    }
    let view = match arch {
        "x64" => 0x0001_0000,
        "x86" => 0x0002_0000,
        _ => return None,
    };
    let subkey = std::ffi::OsStr::new(&format!(
        r"SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\{arch}"
    ))
    .encode_wide()
    .chain(Some(0))
    .collect::<Vec<_>>();
    let value = |name: &str| {
        let name = std::ffi::OsStr::new(name)
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let mut data = 0u32;
        let mut kind = 0u32;
        let mut size = 4u32;
        // HKLM, DWORD only, selected WOW64 registry view.
        let result = unsafe {
            RegGetValueW(
                0x8000_0002u32 as i32 as isize,
                subkey.as_ptr(),
                name.as_ptr(),
                0x10 | view,
                &mut kind,
                &mut data,
                &mut size,
            )
        };
        (result == 0 && kind == 4 && size == 4).then_some(data)
    };
    registry_version(
        value("Installed"),
        value("Major"),
        value("Minor"),
        value("Bld"),
        value("Rbld"),
    )
}

#[cfg(windows)]
pub(super) struct VerifiedStage {
    path: std::path::PathBuf,
    // Drop the file lease before the staging directory.
    _file: std::fs::File,
    _stage: StageDirectory,
}
#[cfg(windows)]
struct StageDirectory {
    // Drop the directory leases before cleanup, including on prewrite failure.
    _directories: Vec<std::fs::File>,
    temp: tempfile::TempDir,
}
#[cfg(windows)]
impl VerifiedStage {
    pub(super) fn path(&self) -> &std::path::Path {
        &self.path
    }
    pub(super) fn prepare(
        source: &std::path::Path,
        root: &std::path::Path,
    ) -> Result<Self, String> {
        use sha2::{Digest, Sha256};
        use std::{
            fs::{self, OpenOptions},
            io::{Read, Write},
            os::windows::fs::{MetadataExt, OpenOptionsExt},
        };
        const READ_SHARE: u32 = 1;
        const NO_REPARSE: u32 = 0x0020_0000;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const REPARSE: u32 = 0x400;
        if !root.is_absolute()
            || root.components().any(|p| {
                matches!(
                    p,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
        {
            return Err("Invalid launcher runtime staging folder.".into());
        }
        // Secure each ancestor before creating further children. A replaced
        // junction can never redirect a later verified stage into another tree.
        let directory = |dir: &std::path::Path| -> std::io::Result<fs::File> {
            OpenOptions::new()
                .access_mode(0x80)
                .share_mode(3)
                .custom_flags(NO_REPARSE | BACKUP_SEMANTICS)
                .open(dir)
        };
        let validate = |handle: &fs::File| -> Result<(), String> {
            let m = handle.metadata().map_err(|e| e.to_string())?;
            if !m.is_dir() || m.file_attributes() & REPARSE != 0 {
                return Err("Unsafe runtime staging directory.".into());
            }
            Ok(())
        };
        let mut directories = Vec::new();
        let mut paths: Vec<_> = root
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        paths.reverse();
        for dir in paths {
            let handle = match directory(dir) {
                Ok(h) => h,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(dir)
                        .map_err(|e| format!("Cannot create runtime directory: {e}"))?;
                    directory(dir).map_err(|e| format!("Cannot secure runtime directory: {e}"))?
                }
                Err(e) => return Err(format!("Cannot secure runtime directory: {e}")),
            };
            validate(&handle)?;
            directories.push(handle);
        }
        let temp = tempfile::tempdir_in(root)
            .map_err(|e| format!("Cannot create isolated runtime staging: {e}"))?;
        let mut stage = StageDirectory {
            _directories: directories,
            temp,
        };
        let dir = directory(stage.temp.path())
            .map_err(|e| format!("Cannot secure isolated runtime directory: {e}"))?;
        validate(&dir)?;
        stage._directories.push(dir);
        let file = OpenOptions::new()
            .read(true)
            .share_mode(READ_SHARE)
            .custom_flags(NO_REPARSE)
            .open(source)
            .map_err(|e| format!("Cannot read runtime package: {e}"))?;
        let source_meta = file.metadata().map_err(|e| e.to_string())?;
        if !source_meta.is_file()
            || source_meta.file_attributes() & REPARSE != 0
            || source_meta.len() != SIZE
        {
            return Err(format!("Unrecognized runtime package. {REPAIR}"));
        }
        let path = stage.temp.path().join("VC_redist.x64.exe");
        {
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(READ_SHARE)
                .open(&path)
                .map_err(|e| format!("Cannot stage runtime: {e}"))?;
            let copied =
                std::io::copy(&mut file.take(SIZE + 1), &mut out).map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
            out.sync_all().map_err(|e| e.to_string())?;
            if copied != SIZE {
                return Err(format!("Wrong runtime package size. {REPAIR}"));
            }
        }
        // Reopen the exact staged file for read only, deny write/delete sharing,
        // and hash that held file, never trusting a mutable game pathname.
        let mut held = OpenOptions::new()
            .read(true)
            .share_mode(READ_SHARE)
            .custom_flags(NO_REPARSE)
            .open(&path)
            .map_err(|e| format!("Cannot lock runtime package: {e}"))?;
        let m = held.metadata().map_err(|e| e.to_string())?;
        if !m.is_file() || m.file_attributes() & REPARSE != 0 || m.len() != SIZE {
            return Err(format!("Invalid staged runtime. {REPAIR}"));
        }
        let mut h = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = held.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        if !package_allowed(m.len(), &format!("{:x}", h.finalize())) {
            return Err(format!("Runtime package failed trusted SHA-256. {REPAIR}"));
        }
        Ok(Self {
            path,
            _file: held,
            _stage: stage,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checks_x64_version_and_rejects_stale_legacy_registration() {
        assert!(!current(true, None, Some(REQUIRED)));
        assert!(!current(true, Some([14, 28, 29914, 0]), None));
        assert!(!current(true, Some([14, 42, 34437, 9]), None));
        assert!(current(true, Some(REQUIRED), None));
        assert!(current(true, Some([14, 42, 34438, 1]), None));
        assert!(current(true, Some([14, 52, 37025, 0]), None));
        assert!(current(false, None, Some(REQUIRED)));
        assert!(!current(false, None, None));
        assert_eq!(
            registry_version(Some(0), Some(14), Some(42), Some(34438), Some(0)),
            None
        );
        assert_eq!(
            registry_version(Some(1), Some(14), Some(42), Some(34438), None),
            None
        );
        assert_eq!(
            registry_version(Some(1), Some(14), Some(42), Some(34438), Some(0)),
            Some(REQUIRED)
        );
    }
    #[test]
    fn exact_package_and_vc_specific_exit_codes() {
        assert!(package_allowed(SIZE, SHA256));
        assert!(!package_allowed(SIZE + 1, SHA256));
        assert!(!package_allowed(SIZE, &"0".repeat(64)));
        for n in [0, 1638, 3010] {
            assert!(accepted_exit(n));
        }
        for n in [1, 1223, 1603, 1641] {
            assert!(!accepted_exit(n));
        }
    }
    #[test]
    fn reboot_warning_remains_latched_for_this_process() {
        let latch = RestartLatch::new();
        assert!(!latch.needs_restart());
        latch.note_exit(1638);
        assert!(!latch.needs_restart());
        latch.note_exit(3010);
        assert!(latch.needs_restart());
        latch.note_exit(0);
        assert!(latch.needs_restart());
    }
    #[test]
    fn attempts_only_cool_down_until_retry_or_explicit_install() {
        assert!(!on_cooldown(None, false));
        assert!(on_cooldown(Some(std::time::Duration::ZERO), false));
        assert!(!on_cooldown(Some(COOLDOWN), false));
        assert!(!on_cooldown(Some(std::time::Duration::ZERO), true));
    }
    #[cfg(windows)]
    #[test]
    fn untrusted_and_reparse_payload_never_produce_a_verified_stage() {
        use std::io::{Seek, SeekFrom, Write};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("VC_redist.x64.exe");
        let mut f = std::fs::File::create(&source).unwrap();
        f.write_all(b"MZ").unwrap();
        assert!(VerifiedStage::prepare(&source, root.path()).is_err());
        f.set_len(SIZE).unwrap();
        f.seek(SeekFrom::Start(2)).unwrap();
        f.write_all(b"spoof").unwrap();
        drop(f);
        assert!(VerifiedStage::prepare(&source, root.path()).is_err());
    }
    #[cfg(windows)]
    #[test]
    fn rejects_reparse_staging_root_before_creating_children() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = root.path().join("link");
        if let Err(e) = std::os::windows::fs::symlink_dir(&target, &link) {
            if e.raw_os_error() == Some(1314) {
                eprintln!("Symlink test requires Windows developer mode");
                return;
            }
            panic!("Cannot create test symlink: {e}");
        }
        let source = root.path().join("VC_redist.x64.exe");
        assert!(VerifiedStage::prepare(&source, &link).is_err());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "read-only actual Windows registry"]
    fn actual_x64_runtime_is_read_from_typed_64bit_key() {
        assert!(query("x64").is_some());
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "read-only actual retained Microsoft installer; never launches it"]
    fn exact_real_package_is_staged_and_locked() {
        use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt};
        let source = std::path::PathBuf::from(std::env::var_os("S2_QA_VCREDIST").unwrap());
        let root = tempfile::tempdir().unwrap();
        let staged = VerifiedStage::prepare(&source, root.path()).unwrap();
        assert!(OpenOptions::new()
            .write(true)
            .share_mode(7)
            .open(staged.path())
            .is_err());
        assert!(std::fs::rename(staged.path(), root.path().join("other.exe")).is_err());
        assert!(std::fs::remove_file(staged.path()).is_err());
    }
}
