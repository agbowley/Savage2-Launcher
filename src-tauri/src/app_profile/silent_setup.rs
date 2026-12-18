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

#[cfg(test)]
mod tests {
    use super::*;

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
