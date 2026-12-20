//! Display-only IPC from the silent Windows Beta installer. This is not a
//! trust boundary: completion comes from the process handle and disk checks.
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};

const MAGIC: u32 = 0x53325031;
const VERSION: u32 = 1;
const MAX_SAFE_JS_INTEGER: u64 = (1u64 << 53) - 1;

#[repr(C)]
struct Record {
    magic: AtomicU32,
    version: AtomicU32,
    seq: AtomicU32,
    phase: AtomicU32,
    current: AtomicU64,
    total: AtomicU64,
    can_cancel: AtomicU32,
    subphase: AtomicU32,
    reserved: [u32; 6],
}
const _: () = assert!(std::mem::size_of::<Record>() == 64);

#[derive(PartialEq, Eq, Debug)]
pub struct Progress {
    pub state: &'static str,
    pub step: &'static str,
    pub current: u64,
    pub total: u64,
}

fn snapshot(record: &Record) -> Option<Progress> {
    let before = record.seq.load(SeqCst);
    let (magic, version, phase) = (record.magic.load(SeqCst), record.version.load(SeqCst), record.phase.load(SeqCst));
    let (current, total, step) = (record.current.load(SeqCst), record.total.load(SeqCst), record.subphase.load(SeqCst));

    if before & 1 != 0 || before != record.seq.load(SeqCst) || magic != MAGIC || version != VERSION {
        return None;
    }
    match phase {
        1 => Some(Progress { state: "pending", step: "files", current: 0, total: 0 }),
        2 if current <= MAX_SAFE_JS_INTEGER && total <= MAX_SAFE_JS_INTEGER && (total == 0 || current <= total) => {
            Some(Progress { state: "downloading", step: "files", current, total })
        }
        3 => Some(Progress { state: "installing", step: "files", current: 0, total: 0 }),
        4 => Some(Progress { state: "installing", step: match step {
            1 => "runtime", 2 | 3 => "directx", 4 => "shortcuts", _ => "windows",
        }, current: 0, total: 0 }),
        // Do not expose success until the owning process and disk agree.
        5 => Some(Progress { state: "installing", step: "finishing", current: 0, total: 0 }),
        6 => Some(Progress { state: "setup", step: "final_status", current: 0, total: 0 }),
        _ => None,
    }
}

/// Unique product mapping, scoped to the current interactive Windows session.
pub struct Mapping {
    handle: isize,
    view: *mut Record,
    nonce: String,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileMappingW(file: isize, attrs: *const std::ffi::c_void, protect: u32,
        size_hi: u32, size_lo: u32, name: *const u16) -> isize;
    fn MapViewOfFile(mapping: isize, access: u32, offset_hi: u32, offset_lo: u32, bytes: usize) -> *mut std::ffi::c_void;
    fn UnmapViewOfFile(view: *const std::ffi::c_void) -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn GetLastError() -> u32;
    fn SetLastError(code: u32);
}

impl Mapping {
    pub fn create() -> std::io::Result<Self> {
        let mut bytes = [0u8; 16];
        rand::RngCore::try_fill_bytes(&mut rand::rngs::OsRng, &mut bytes).map_err(std::io::Error::other)?;
        let nonce = hex::encode(bytes);
        let name: Vec<u16> = format!("Local\\Savage2.Setup.{nonce}").encode_utf16().chain(Some(0)).collect();
        // PAGE_READWRITE, no inheritance, non-filesystem backing. Publish the
        // random name only after this process owns and initialized the object.
        unsafe {
            SetLastError(0);
            let handle = CreateFileMappingW(-1, std::ptr::null(), 4, 0, 64, name.as_ptr());
            if handle == 0 { return Err(std::io::Error::last_os_error()); }
            if GetLastError() == 183 {
                CloseHandle(handle);
                return Err(std::io::Error::from_raw_os_error(183));
            }
            let view = MapViewOfFile(handle, 2 | 4, 0, 0, 64).cast::<Record>();
            if view.is_null() {
                let error = std::io::Error::last_os_error();
                CloseHandle(handle);
                return Err(error);
            }
            // Windows zero-fills new pagefile-backed pages; no child has the token yet.
            (*view).magic.store(MAGIC, SeqCst);
            (*view).version.store(VERSION, SeqCst);
            Ok(Self { handle, view, nonce })
        }
    }

    pub fn nonce(&self) -> &str { &self.nonce }

    pub fn read(&self) -> Option<Progress> {
        // Owns the view and mapping for the entire wait, and only atomic fields are read.
        snapshot(unsafe { &*self.view })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(self.view.cast());
            CloseHandle(self.handle);
        }
    }
}

/// /D= must be last and unquoted (including spaces), per NSIS.
pub fn arguments(destination: &str, mapping: Option<&Mapping>) -> String {
    if let Some(mapping) = mapping {
        return format!("/S /S2Progress={} /D={destination}", mapping.nonce());
    }
    format!("/S /D={destination}")
}

/// Pre-bridge installers (including 2.2.6.24) stage game data here.
/// This is a gauge of bytes currently on disk, never proof of completion.
fn staged_bytes(root: &std::path::Path) -> Option<u64> {
    use std::os::windows::fs::MetadataExt;
    let state = root.join(".s2-update");
    const REPARSE: u32 = 0x400;
    match state.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(0),
        Ok(m) if m.is_dir() && m.file_attributes() & REPARSE == 0 => {}
        _ => return None,
    }
    let mut total = 0u64;
    for entry in std::fs::read_dir(state).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let Some(key) = name.to_str().and_then(|s| s.strip_suffix(".new")) else { continue };
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
        let meta = entry.path().symlink_metadata().ok()?;
        if meta.is_file() && meta.file_attributes() & REPARSE == 0 {
            total = total.checked_add(meta.len())?;
        }
    }
    (total <= MAX_SAFE_JS_INTEGER).then_some(total)
}

pub struct Monitor<'a> {
    root: &'a std::path::Path,
    mapping: Option<&'a Mapping>,
    last_scan: std::time::Instant,
    staged: Option<u64>,
    bridged: bool,
}

impl<'a> Monitor<'a> {
    pub fn new(root: &'a std::path::Path, mapping: Option<&'a Mapping>) -> Self {
        Self { root, mapping, last_scan: std::time::Instant::now(),
            staged: staged_bytes(root), bridged: false }
    }

    pub fn poll(&mut self, now: std::time::Instant) -> Option<Progress> {
        if let Some(frame) = self.mapping.and_then(Mapping::read) {
            self.bridged = true;
            return Some(frame);
        }
        if self.bridged || now.duration_since(self.last_scan).as_secs() < 1 { return None; }
        self.last_scan = now;
        let bytes = staged_bytes(self.root)?;
        let previous = self.staged.replace(bytes)?;
        if previous == bytes { return None; }
        Some(Progress { state: "setup", step: if bytes == 0 { "running" } else { "staged" },
            current: bytes, total: 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_progress_is_local_throttled_and_yields_to_the_bridge() {
        use std::{fs, time::{Instant, Duration}};
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(".s2-update");
        fs::create_dir(&state).unwrap();
        let slot = state.join(format!("{}.new", "a".repeat(64)));
        fs::write(&slot, b"old").unwrap();
        let mapping = Mapping::create().unwrap();
        let mut monitor = Monitor::new(root.path(), Some(&mapping));
        let start = Instant::now();
        let tick = |n| start + Duration::from_secs(n);
        fs::write(state.join("unrelated.new"), b"ignored").unwrap();
        fs::write(state.join(format!("{}.resume", "a".repeat(64))), b"ignored").unwrap();
        assert_eq!(monitor.poll(tick(1)), None);
        fs::write(&slot, b"resumed").unwrap();
        assert_eq!(monitor.poll(tick(1)), None);
        assert_eq!(monitor.poll(tick(2)), Some(Progress { state: "setup", step: "staged", current: 7, total: 0 }));
        fs::remove_file(&slot).unwrap();
        assert_eq!(monitor.poll(tick(3)).unwrap().step, "running");
        let mut no_mapping = Monitor::new(root.path(), None);
        fs::write(&slot, b"new").unwrap();
        assert_eq!(no_mapping.poll(tick(4)).unwrap().current, 3);
        let record = unsafe { &*mapping.view };
        record.phase.store(3, SeqCst);
        assert_eq!(monitor.poll(tick(4)).unwrap().state, "installing");
        record.seq.store(1, SeqCst);
        assert_eq!(monitor.poll(tick(5)), None);
    }

    #[test]
    fn silent_switch_is_always_used_and_nonce_isolated() {
        let mapping = Mapping::create().unwrap();
        let second = Mapping::create().unwrap();
        assert_ne!(mapping.nonce(), second.nonce());
        assert_eq!(mapping.nonce().len(), 32);
        assert!(mapping.nonce().bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(arguments("C:\\Test folder", Some(&mapping)),
            format!("/S /S2Progress={} /D=C:\\Test folder", mapping.nonce()));
        assert_eq!(arguments("C:\\Test folder", None), "/S /D=C:\\Test folder");
    }

    #[test]
    fn unmodified_older_setup_stays_waiting_and_v1_is_bounded() {
        let mapping = Mapping::create().unwrap();
        assert_eq!(mapping.read(), None, "old installer has no publisher");
        let r = unsafe { &*mapping.view };
        assert_eq!(r.magic.load(SeqCst), MAGIC);
        r.seq.store(1, SeqCst);
        r.phase.store(2, SeqCst);
        r.current.store(25, SeqCst);
        r.total.store(100, SeqCst);
        assert_eq!(mapping.read(), None, "partial write is not accepted");
        r.seq.store(2, SeqCst);
        assert_eq!(mapping.read(), Some(Progress { state:"downloading", step:"files", current:25, total:100 }));
        r.total.store(MAX_SAFE_JS_INTEGER + 1, SeqCst);
        assert_eq!(mapping.read(), None);
        r.phase.store(3, SeqCst);
        assert_eq!(mapping.read().unwrap().state, "installing");
        r.phase.store(4, SeqCst);
        assert_eq!(mapping.read().unwrap().step, "windows");
        r.phase.store(5, SeqCst);
        assert_eq!(mapping.read().unwrap().step, "finishing");
        r.version.store(42, SeqCst);
        assert_eq!(mapping.read(), None);
    }
}
