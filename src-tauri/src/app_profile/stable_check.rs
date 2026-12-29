//! Bounded parallel inspection of an already validated stable inventory.
//!
//! We still read every equal-size file and compare its complete SHA-256. The
//! workers only inspect files: all exit/join before the caller can stage or
//! download anything. No saved metadata is treated as proof of file contents.
use super::{inventory, Manifest, ManifestFile};
use crate::utils::{enrich_io_error, CancelToken};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    collections::BTreeMap,
    fs::{self, File},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const MAX_READERS: usize = 2;
const READ_BUFFER: usize = 64 * 1024;
const INTERVAL: Duration = Duration::from_millis(150);

pub(super) fn readers(root: &Path) -> usize {
    if thread::available_parallelism().map_or(1, |n| n.get()) < MAX_READERS {
        return 1;
    }
    // Network paths and known rotational Linux drives benefit from the
    // original sequential access. Do not add a dependency or a privileged
    // disk inquiry for unknown volumes; the normal bound is just two readers.
    #[cfg(windows)]
    if matches!(root.components().next(), Some(std::path::Component::Prefix(p))
        if matches!(p.kind(), std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..)))
    {
        return 1;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = fs::metadata(root) {
            let dev = meta.dev();
            let device = format!("/sys/dev/block/{}:{}", libc::major(dev), libc::minor(dev));
            if let Ok(path) = fs::canonicalize(device) {
                // A partition's queue normally belongs to the parent disk.
                for ancestor in path.ancestors() {
                    if let Ok(value) = fs::read_to_string(ancestor.join("queue/rotational")) {
                        if value.trim() == "1" {
                            return 1;
                        }
                        break;
                    }
                }
            }
        }
    }
    let _ = root;
    MAX_READERS
}

// A launcher-local acceleration receipt, NOT an authenticity root. An
// explicit Verify always ignores it. Local corruption or tampering that
// preserves every observed identity/timestamp can require a full Verify.
const RECEIPT: &str = ".s2-verified-stable-v1.json";
const CACHE_LIMIT: u64 = 8 << 20;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    size: u64,
    volume: u64,
    id: [u8; 16],
    modified: i64,
    modified_sub: i64,
    changed: i64,
    changed_sub: i64,
}

fn stamp(file: &File) -> Option<Stamp> {
    let meta = file.metadata().ok()?;
    if !meta.is_file() { return None; }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let mut id = [0;16];
        id[..8].copy_from_slice(&meta.ino().to_le_bytes());
        if meta.ino() == 0 || meta.ctime() <= 0 { return None; }
        Some(Stamp { size: meta.len(), volume: meta.dev(), id,
            modified: meta.mtime(), modified_sub: meta.mtime_nsec(),
            changed: meta.ctime(), changed_sub: meta.ctime_nsec() })
    }
    #[cfg(windows)]
    {
        use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
        if meta.file_attributes() & 0x400 != 0 { return None; }
        #[repr(C)]
        #[derive(Default)]
        struct Basic { created: i64, accessed: i64, modified: i64, changed: i64, attributes: u32 }
        #[repr(C)]
        #[derive(Default)]
        struct Id { volume: u64, id: [u8;16] }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetFileInformationByHandleEx(handle: *mut std::ffi::c_void, class: i32,
                info: *mut std::ffi::c_void, size: u32) -> i32;
        }
        let mut basic = Basic::default();
        let mut id = Id::default();
        let handle = file.as_raw_handle();
        // SAFETY: both buffers have the matching Win32 layout; the borrowed
        // File owns the handle for the whole query. No privileged operation.
        let valid = unsafe {
            GetFileInformationByHandleEx(handle, 0, (&mut basic as *mut Basic).cast(), std::mem::size_of::<Basic>() as u32) != 0
                && GetFileInformationByHandleEx(handle, 18, (&mut id as *mut Id).cast(), std::mem::size_of::<Id>() as u32) != 0
        };
        if !valid || id.id == [0;16] || basic.changed <= 0 || basic.modified <= 0 || basic.attributes & 0x400 != 0 { return None; }
        Some(Stamp { size: meta.len(), volume: id.volume, id: id.id, modified: basic.modified,
            modified_sub: 0, changed: basic.changed, changed_sub: 0 })
    }
    #[cfg(not(any(windows,target_os="linux")))]
    { None }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VerifiedRow { size: u64, sha256: String, stamp: Stamp }

pub(super) type VerifiedRows = BTreeMap<String, VerifiedRow>;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Cache {
    schema: u32, channel: String, platform: String, root: String, prior_manifest_sha256: String,
    #[serde(deserialize_with = "unique_map")]
    rows: VerifiedRows,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope { payload: String, sha256: String }

// serde_json's usual map deserializer accepts duplicate keys. A receipt
// must never convert ambiguous JSON into permission to omit a content hash.
fn unique_map<'de, D, V>(deserializer: D) -> Result<BTreeMap<String,V>,D::Error>
where D: serde::Deserializer<'de>, V: serde::Deserialize<'de> {
    struct Visitor<V>(std::marker::PhantomData<V>);
    impl<'de,V:serde::Deserialize<'de>> serde::de::Visitor<'de> for Visitor<V> {
        type Value = BTreeMap<String,V>;
        fn expecting(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result { f.write_str("an object with unique keys") }
        fn visit_map<A:serde::de::MapAccess<'de>>(self, mut map:A)->Result<Self::Value,A::Error> {
            let mut values = BTreeMap::new();
            while let Some((name,value))=map.next_entry::<String,V>()? {
                if values.insert(name,value).is_some() {
                    return Err(serde::de::Error::custom("duplicate cache or manifest entry"));
                }
            }
            Ok(values)
        }
    }
    deserializer.deserialize_map(Visitor(std::marker::PhantomData))
}

pub(super) fn strict_manifest(bytes:&[u8])->Option<Manifest> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictRow { sha256:String, size:u64 }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Strict {
        version:String,
        #[serde(deserialize_with = "unique_map")]
        files:BTreeMap<String,StrictRow>,
    }
    let parsed:Strict=serde_json::from_slice(bytes).ok()?;
    let parts:Vec<_>=parsed.version.split('.').collect();
    if parts.len()!=4 || parts.iter().any(|s| s.is_empty() || !s.bytes().all(|b|b.is_ascii_digit()) || s.parse::<u32>().is_err()) {
        return None;
    }
    if parsed.files.values().any(|r| r.sha256.len()!=64 ||
        !r.sha256.bytes().all(|b| b.is_ascii_digit() || matches!(b,b'a'..=b'f'))) { return None; }
    let manifest=Manifest { version:parsed.version, files:parsed.files.into_iter().map(|(name,row)|
        (name,ManifestFile { sha256:row.sha256,size:row.size })).collect() };
    inventory::validate_update_paths(&manifest).ok()?;
    Some(manifest)
}

fn digest(bytes: &[u8]) -> String { format!("{:x}", Sha256::digest(bytes)) }
fn root_id(root: &Path) -> Option<String> {
    // An alias or mounted reparse ancestry does not get cache authority.
    // The ordinary updater still works there with a complete SHA check.
    for parent in root.ancestors() {
        let meta=fs::symlink_metadata(parent).ok()?;
        if !meta.is_dir() || meta.is_symlink() { return None; }
        #[cfg(windows)]
        { use std::os::windows::fs::MetadataExt; if meta.file_attributes() & 0x400 != 0 { return None; } }
    }
    root.canonicalize().ok()?.into_os_string().into_string().ok()
}
fn cache_allowed(manifest: &Manifest) -> bool {
    !manifest.files.keys().any(|name| name.split('/').next().is_some_and(|part|
        part.eq_ignore_ascii_case(RECEIPT)))
}
// Only recognized large game data/media can opt into incremental verification.
// Executables, DLLs, scripts, shaders and unknown file types always hash,
// even if all local metadata matches. Archives dominate the check workload.
fn cacheable(name: &str) -> bool {
    Path::new(name).extension().and_then(|ext| ext.to_str()).is_some_and(|ext|
        matches!(ext.to_ascii_lowercase().as_str(), "s2z" | "ivf" | "ogg" | "wav" |
            "mp3" | "dds" | "png" | "jpg" | "jpeg" | "tga" | "bmp" |
            "webm" | "mp4" | "avi" | "ttf" | "otf"))
}

fn bounded_file(root: &Path, name: &str) -> Option<Vec<u8>> {
    let path = inventory::file(root, name).ok()?;
    let file = open_regular(&path).ok()?;
    if file.metadata().ok()?.len() > CACHE_LIMIT { return None; }
    let mut bytes = Vec::new();
    file.take(CACHE_LIMIT + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= CACHE_LIMIT).then_some(bytes)
}

fn owned_cache(root:&Path, bytes:&[u8])->Option<Cache> {
    let envelope:Envelope=serde_json::from_slice(bytes).ok()?;
    if digest(envelope.payload.as_bytes())!=envelope.sha256 { return None; }
    let cache:Cache=serde_json::from_str(&envelope.payload).ok()?;
    if cache.schema!=1 || cache.channel!="stable" || cache.platform!=std::env::consts::OS ||
        cache.root!=root_id(root)? { return None; }
    Some(cache)
}

#[derive(PartialEq,Eq)]
struct ReceiptSnapshot { bytes:Vec<u8>, stamp:Stamp }

fn receipt_snapshot(root:&Path)->Option<ReceiptSnapshot> {
    let path=inventory::file(root,RECEIPT).ok()?;
    let mut file=open_regular(&path).ok()?;
    let before=stamp(&file)?;
    if before.size>CACHE_LIMIT { return None; }
    let mut bytes=Vec::new();
    (&mut file).take(CACHE_LIMIT+1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64!=before.size || stamp(&file).as_ref()!=Some(&before) { return None; }
    Some(ReceiptSnapshot { bytes, stamp:before })
}

fn publish_receipt(root:&Path, path:&Path, staged:tempfile::NamedTempFile,
    previous:Option<ReceiptSnapshot>,cancel:&CancelToken)->Option<()> {
    if inventory::file(root,RECEIPT).ok()?.as_path()!=path || cancel.is_cancelled() { return None; }
    match previous {
        None => { staged.persist_noclobber(path).ok()?; }
        Some(previous) => {
            if owned_cache(root,&previous.bytes).is_none() || receipt_snapshot(root).as_ref()!=Some(&previous) {
                return None;
            }
            if cancel.is_cancelled() { return None; }
            staged.persist(path).ok()?;
        }
    }
    Some(())
}

pub(super) fn load(root: &Path, target: &Manifest, full: bool) -> VerifiedRows {
    if full || !cache_allowed(target) { return VerifiedRows::new(); }
    let parsed = (|| -> Option<VerifiedRows> {
        let cache=owned_cache(root,&bounded_file(root,RECEIPT)?)?;
        let prior = bounded_file(root, "manifest.json")?;
        if digest(&prior) != cache.prior_manifest_sha256 { return None; }
        let prior = strict_manifest(&prior)?;
        if !cache_allowed(&prior) { return None; }
        // A cache row must have been known to the previously verified manifest.
        // Never use a cache entry to authorize a DIFFERENT target SHA or size.
        for (name, row) in &cache.rows {
            let old = prior.files.get(name)?;
            inventory::file(root,name).ok()?;
            if !cacheable(name) || old.size != row.size || old.sha256 != row.sha256 || row.stamp.size != row.size {
                return None;
            }
        }
        Some(cache.rows)
    })();
    parsed.unwrap_or_default()
}

// Called only after all actual replacements and the normal inventory save
// succeeded. Read failures/cancelled/partially skipped updates never refresh it.
pub(super) fn save(root: &Path, target: &Manifest, manifest_text: &str, rows: VerifiedRows, cancel: &CancelToken) {
    if cancel.is_cancelled() || !cache_allowed(target) { return; }
    let result = (|| -> Option<()> {
        let root_id = root_id(root)?;
        let path = inventory::file(root, RECEIPT).ok()?;
        // This filename did not exist in older launchers. A user's unrelated
        // file here is not ours to overwrite, even after a successful Verify.
        let previous=match fs::symlink_metadata(&path) {
            Ok(_) => {
                let snapshot=receipt_snapshot(root)?;
                owned_cache(root,&snapshot.bytes)?;
                Some(snapshot)
            }
            Err(e) if e.kind()==ErrorKind::NotFound=>None,
            Err(_)=>return None,
        };
        let prior_manifest_sha256 = digest(manifest_text.as_bytes());
        if digest(&bounded_file(root, "manifest.json")?) != prior_manifest_sha256 { return None; }
        let cache = Cache { schema: 1, channel: "stable".into(), platform: std::env::consts::OS.into(),
            root: root_id, prior_manifest_sha256, rows };
        let payload = serde_json::to_string(&cache).ok()?;
        let envelope = Envelope { sha256: digest(payload.as_bytes()), payload };
        let body = serde_json::to_vec(&envelope).ok()?;
        if body.len() as u64 > CACHE_LIMIT { return None; }
        let mut staged = tempfile::NamedTempFile::new_in(root).ok()?;
        std::io::Write::write_all(&mut staged, &body).ok()?;
        staged.as_file().sync_all().ok()?;
        // No-clobber the initial receipt; replace only the same recognized
        // identity and exact content from preflight for subsequent writes.
        publish_receipt(root,&path,staged,previous,cancel)
    })();
    if result.is_none() { log::warn!("Stable verification cache unavailable; next update will check files normally"); }
}

// Uninstall may remove a recognized launcher-owned receipt after all game
// files were removed; do not delete a foreign/unknown file at this name.
pub(super) fn forget(root:&Path) {
    let owned=(||->Option<PathBuf> {
        let snapshot=receipt_snapshot(root)?;
        owned_cache(root,&snapshot.bytes)?;
        let path=inventory::file(root,RECEIPT).ok()?;
        if receipt_snapshot(root).as_ref()!=Some(&snapshot) { return None; }
        Some(path)
    })();
    if let Some(path)=owned { let _=fs::remove_file(path); }
}

#[derive(Debug)]
struct Inspection { changed: bool, row: Option<VerifiedRow> }
impl Inspection {
    fn changed() -> Self { Self { changed: true, row: None } }
    fn verified(entry: &ManifestFile, stamp: Option<Stamp>) -> Self {
        Self { changed: false, row: stamp.map(|stamp| VerifiedRow { size: entry.size, sha256: entry.sha256.clone(), stamp }) }
    }
}

type Changes = Vec<(String, u64)>;

pub(super) fn scan(
    root: &Path,
    manifest: &Manifest,
    prior: &VerifiedRows,
    cancel: &CancelToken,
    report: impl Fn(u64, u64, u64) + Sync,
) -> Result<(Changes, u64, VerifiedRows), String> {
    scan_with(manifest, cancel, readers(root), report, |name, entry, stopped, received| {
        inspect(root, name, entry, prior.get(name), stopped, received)
    })
}

fn open_regular(path:&Path)->std::io::Result<File> {
    let mut options=fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os="linux")]
    { use std::os::unix::fs::OpenOptionsExt; options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK); }
    #[cfg(windows)]
    { use std::os::windows::fs::OpenOptionsExt; options.custom_flags(0x00200000); }
    let file=options.open(path)?;
    let meta=file.metadata()?;
    if !meta.is_file() { return Err(std::io::Error::new(ErrorKind::InvalidData,"not a regular game file")); }
    #[cfg(windows)]
    { use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 { return Err(std::io::Error::new(ErrorKind::InvalidData,"reparse point")); }
    }
    Ok(file)
}

fn current_stamp(root:&Path,name:&str)->Option<Stamp> {
    let path=inventory::file(root,name).ok()?;
    stamp(&open_regular(&path).ok()?)
}

fn inspect(
    root: &Path,
    name: &str,
    entry: &ManifestFile,
    prior: Option<&VerifiedRow>,
    stopped: &dyn Fn() -> bool,
    read_bytes: &dyn Fn(u64),
) -> Result<Inspection, String> {
    if stopped() { return Err("CANCELLED".into()); }
    let path = inventory::file(root, name)?;
    match fs::metadata(&path) {
        Ok(meta) if meta.len() != entry.size => return Ok(Inspection::changed()),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Inspection::changed()),
        Err(e) => return Err(enrich_io_error("Cannot inspect game file.", &e)),
    }
    let mut file = open_regular(&path)
        .map_err(|e| format!("Failed to open `{}` for hashing.\n{:?}", path.display(), e))?;
    let opened_len=file.metadata().map_err(|e| enrich_io_error("Cannot inspect opened game file.", &e))?.len();
    if opened_len != entry.size { return Err("Game file changed while checking; close the game and retry".into()); }
    let before = cacheable(name).then(|| stamp(&file)).flatten();
    if let (Some(previous), Some(now)) = (prior, before.as_ref()) {
        if previous.sha256 == entry.sha256 && previous.size == entry.size && &previous.stamp == now {
            if stopped() { return Err("CANCELLED".into()); }
            if current_stamp(root,name).as_ref() == Some(now) {
                return Ok(Inspection::verified(entry, before));
            }
            return Err("Game file changed while checking; close the game and retry".into());
        }
    }
    let mut hash = Sha256::new();
    let mut inspected=0u64;
    let mut buf = [0u8; READ_BUFFER];
    loop {
        if stopped() { return Err("CANCELLED".into()); }
        let n = file.read(&mut buf)
            .map_err(|e| format!("Error reading `{}` for hashing.\n{:?}", path.display(), e))?;
        if n == 0 { break; }
        inspected=inspected.checked_add(n as u64).ok_or("Invalid file size")?;
        if inspected>entry.size { return Err("Game file changed while checking; close the game and retry".into()); }
        hash.update(&buf[..n]);
        read_bytes(n as u64);
    }
    if stopped() { return Err("CANCELLED".into()); }
    if inspected != entry.size { return Err("Game file changed while checking; close the game and retry".into()); }
    if format!("{:x}", hash.finalize()) != entry.sha256 {
        return Ok(Inspection::changed());
    }
    let after = before.as_ref().and_then(|_| stamp(&file));
    // A concurrently changing file must not seed the next fast update.
    if let Some(old) = before.as_ref() {
        if after.as_ref() != Some(old) || current_stamp(root,name).as_ref() != Some(old) {
            return Err("Game file changed while checking; close the game and retry".into());
        }
    }
    Ok(Inspection::verified(entry, before))
}

struct State {
    completed: u64,
    last: Instant,
    changed: Changes,
    verified: VerifiedRows,
    error: Option<String>,
}

fn scan_with(
    manifest: &Manifest,
    cancel: &CancelToken,
    readers: usize,
    report: impl Fn(u64, u64, u64) + Sync,
    inspect: impl Fn(&str, &ManifestFile, &dyn Fn() -> bool, &dyn Fn(u64)) -> Result<Inspection, String> + Sync,
) -> Result<(Changes, u64, VerifiedRows), String> {
    let mut jobs: Vec<_> = manifest.files.iter().collect();
    // Start the very large archives first, so a late 2.7 GB file cannot
    // strand the other reader idle after all of the small work is complete.
    jobs.sort_unstable_by(|(a_name, a), (b_name, b)| b.size.cmp(&a.size).then(a_name.cmp(b_name)));
    let total = jobs.len() as u64;
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let bytes = AtomicU64::new(0);
    let state = Mutex::new(State {
        completed: 0,
        last: Instant::now(),
        changed: Vec::new(),
        verified: VerifiedRows::new(),
        error: None,
    });
    report(0, total, 0);
    let stopped = || stop.load(Ordering::Acquire) || cancel.is_cancelled();
    let report_locked = |s: &mut State, force: bool| {
        if s.error.is_none() && (force || s.completed == total || s.last.elapsed() >= INTERVAL) {
            report(s.completed, total, bytes.load(Ordering::Relaxed));
            s.last = Instant::now();
        }
    };
    let worker = || {
        let last_read_report = Cell::new(Instant::now());
        let read_progress = |n| {
            bytes.fetch_add(n, Ordering::Relaxed);
            if last_read_report.get().elapsed() >= INTERVAL {
                report_locked(&mut state.lock().unwrap(), false);
                last_read_report.set(Instant::now());
            }
        };
        while !stopped() {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some((name, entry)) = jobs.get(i) else { break };
            let result = inspect(name, entry, &stopped, &read_progress);
            let mut s = state.lock().unwrap();
            match result {
                Ok(inspection) if !stopped() => {
                    if inspection.changed { s.changed.push(((*name).clone(), entry.size)); }
                    if let Some(row) = inspection.row { s.verified.insert((*name).clone(), row); }
                    s.completed += 1;
                    report_locked(&mut s, false);
                }
                Err(error) => {
                    // Keep the first real error. A peer interrupted by our stop
                    // flag cannot replace a permission/hash-read failure.
                    if s.error.is_none() { s.error = Some(error); }
                    stop.store(true, Ordering::Release);
                }
                _ => {}
            }
        }
    };
    // The coordinator consumes one reader slot itself. A failure to spawn
    // its one peer safely falls back to the same single-reader algorithm.
    // Scoped threads cannot outlive this function, even on panic.
    thread::scope(|scope| {
        if readers >= 2 && jobs.len() >= 2 {
            match thread::Builder::new().name("stable-file-check".into()).spawn_scoped(scope, &worker) {
                Ok(peer) => { worker(); peer.join().map_err(|_| "File checking worker stopped unexpectedly".to_string())?; }
                Err(_) => worker(),
            }
        } else {
            worker();
        }
        Ok::<(), String>(())
    })?;
    let mut s = state.into_inner().map_err(|_| "File checking worker stopped unexpectedly")?;
    if let Some(error) = s.error.take() { return Err(error); }
    if cancel.is_cancelled() { return Err("CANCELLED".into()); }
    if s.completed != total { return Err("File checking stopped before all files were inspected".into()); }
    s.changed.sort_unstable_by(|a,b| a.0.cmp(&b.0));
    log::info!("[stable_check] SHA-read bytes={} inspected_files={} verified_data_rows={}",
        bytes.load(Ordering::Relaxed), s.completed, s.verified.len());
    let download_bytes = s.changed.iter().try_fold(0u64, |sum, (_, size)| sum.checked_add(*size))
        .ok_or("Invalid download size")?;
    Ok((s.changed, download_bytes, s.verified))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, sync::{atomic::AtomicUsize, Barrier}};

    fn manifest(items: &[(&str, &[u8])]) -> Manifest {
        Manifest { version: "2.2.6.1".into(), files: items.iter().map(|(name,data)| (
            (*name).into(), ManifestFile { size: data.len() as u64, sha256: format!("{:x}", Sha256::digest(data)) }
        )).collect::<HashMap<_,_>>() }
    }

    #[test]
    fn checks_equal_sizes_and_missing_files_and_preserves_extras() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, data) in [("same", &b"good"[..]), ("same-size-change", b"evil"), ("wrong-size", b"tiny"), ("mod", b"user-data")] {
            fs::write(tmp.path().join(name), data).unwrap();
        }
        let target = manifest(&[("same", b"good"), ("same-size-change", b"nice"), ("wrong-size", b"longer"), ("missing", b"x")]);
        let expected = vec![("missing".to_string(),1), ("same-size-change".to_string(),4), ("wrong-size".to_string(),6)];
        for readers in [1,2] {
            let reports = Mutex::new(Vec::new());
            let actual = scan_with(&target, &CancelToken::new(), readers, |n,total,bytes| reports.lock().unwrap().push((n,total,bytes)),
                |name, entry, stopped, read| inspect(tmp.path(), name, entry, None, stopped, read)).unwrap();
            assert_eq!((actual.0, actual.1), (expected.clone(), 11));
            let reports = reports.into_inner().unwrap();
            assert_eq!(reports.first(), Some(&(0,4,0)));
            assert_eq!(reports.last(), Some(&(4,4,8)));
            assert!(reports.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].2 <= w[1].2));
            assert_eq!(fs::read(tmp.path().join("mod")).unwrap(), b"user-data");
            assert_eq!(fs::read(tmp.path().join("same-size-change")).unwrap(), b"evil");
        }
    }

    #[test]
    fn two_readers_overlap_and_join_before_return() {
        let target = manifest(&[("a", b"a"), ("b", b"b"), ("c", b"c")]);
        let gate = Barrier::new(2);
        let active = AtomicUsize::new(0);
        let started = AtomicUsize::new(0);
        let result = scan_with(&target, &CancelToken::new(), 2, |_,_,_| {}, |_, _, _, read| {
            active.fetch_add(1, Ordering::SeqCst);
            if started.fetch_add(1, Ordering::SeqCst) < 2 { gate.wait(); }
            read(1);
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(Inspection { changed: false, row: None })
        });
        assert!(result.is_ok());
        assert_eq!(started.load(Ordering::SeqCst),3);
        assert_eq!(active.load(Ordering::SeqCst),0);
    }

    #[test]
    fn error_stops_peer_and_propagates_original_failure() {
        let target = manifest(&[("bad", b"x"), ("peer", b"x"), ("untouched", b"x")]);
        let gate = Barrier::new(2);
        let active = AtomicUsize::new(0);
        let result = scan_with(&target, &CancelToken::new(), 2, |_,_,_| {}, |name, _, stopped, _| {
            if name == "untouched" { panic!("new work after failure"); }
            active.fetch_add(1, Ordering::SeqCst);
            gate.wait();
            if name == "bad" {
                active.fetch_sub(1, Ordering::SeqCst);
                return Err("permission/read failure".into());
            }
            let start = Instant::now();
            while !stopped() {
                assert!(start.elapsed() < Duration::from_secs(2));
                thread::yield_now();
            }
            active.fetch_sub(1, Ordering::SeqCst);
            Err("CANCELLED".into())
        });
        assert_eq!(result.unwrap_err(), "permission/read failure");
        assert_eq!(active.load(Ordering::SeqCst),0);
    }

    #[test]
    fn cancel_stops_and_joins_active_readers() {
        let target = manifest(&[("a", b"x"), ("b", b"x"), ("c", b"x")]);
        let cancel = CancelToken::new();
        let gate = Barrier::new(2);
        let active = AtomicUsize::new(0);
        let result = scan_with(&target, &cancel, 2, |_,_,_| {}, |name, _, stopped, _| {
            if name == "c" { panic!("new work after cancel"); }
            active.fetch_add(1, Ordering::SeqCst);
            gate.wait();
            if name == "a" { cancel.cancel(); }
            let start = Instant::now();
            while !stopped() {
                assert!(start.elapsed() < Duration::from_secs(2));
                thread::yield_now();
            }
            active.fetch_sub(1, Ordering::SeqCst);
            Err("CANCELLED".into())
        });
        assert_eq!(result.unwrap_err(), "CANCELLED");
        assert_eq!(active.load(Ordering::SeqCst),0);
    }

    #[test]
    #[cfg(any(windows,target_os="linux"))]
    fn normal_update_only_rechecks_changed_new_modified_or_missing_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let first = manifest(&[("unchanged.s2z", b"keep"), ("changed.s2z", b"old!"),
            ("edited.s2z", b"good"), ("missing.s2z", b"gone")]);
        for (name, data) in [("unchanged.s2z", &b"keep"[..]), ("changed.s2z", b"old!"),
            ("edited.s2z", b"good"), ("missing.s2z", b"gone")] { fs::write(path.join(name), data).unwrap(); }
        let first_text = serde_json::to_string(&first).unwrap();
        fs::write(path.join("manifest.json"), &first_text).unwrap();
        let (_,_,verified) = scan(path, &first, &VerifiedRows::new(), &CancelToken::new(), |_,_,_| {}).unwrap();
        // The temp fixture must support a reliable identity stamp.
        assert_eq!(verified.len(), 4);
        save(path, &first, &first_text, verified, &CancelToken::new());
        let prior = load(path, &first, false);
        assert_eq!(prior.len(), 4);
        // Replacement changes identity even if the filesystem clock has
        // coarse resolution; a same-size edit must still be inspected.
        fs::write(path.join("replacement"), b"evil").unwrap();
        fs::remove_file(path.join("edited.s2z")).unwrap();
        fs::rename(path.join("replacement"), path.join("edited.s2z")).unwrap();
        fs::remove_file(path.join("missing.s2z")).unwrap();
        let target = manifest(&[("unchanged.s2z", b"keep"), ("changed.s2z", b"new!"),
            ("edited.s2z", b"good"), ("missing.s2z", b"gone"), ("new.s2z", b"x")]);
        let reports = Mutex::new(Vec::new());
        let (changes,_,rows) = scan(path, &target, &load(path,&target,false), &CancelToken::new(),
            |n,t,b| reports.lock().unwrap().push((n,t,b))).unwrap();
        assert_eq!(changes, vec![("changed.s2z".into(),4),("edited.s2z".into(),4),("missing.s2z".into(),4),("new.s2z".into(),1)]);
        assert_eq!(reports.into_inner().unwrap().last(), Some(&(5,5,8)));
        assert_eq!(rows.keys().collect::<Vec<_>>(), vec!["unchanged.s2z"]);
        assert!(load(path, &target, true).is_empty());
    }

    #[test]
    #[cfg(any(windows,target_os="linux"))]
    fn verify_ignores_even_a_matching_stamp_for_hidden_same_size_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let target = manifest(&[("file.s2z", b"good")]);
        let text = serde_json::to_string(&target).unwrap();
        fs::write(path.join("manifest.json"), &text).unwrap();
        fs::write(path.join("file.s2z"), b"evil").unwrap();
        // Model hidden same-size corruption with identical recorded metadata.
        // No claim is made that metadata can prove content integrity forever.
        let metadata = stamp(&File::open(path.join("file.s2z")).unwrap()).unwrap();
        let entry = &target.files["file.s2z"];
        let cached = VerifiedRow { size:entry.size, sha256:entry.sha256.clone(), stamp:metadata };
        save(path, &target, &text, [("file.s2z".into(),cached)].into_iter().collect(), &CancelToken::new());
        assert!(scan(path,&target,&load(path,&target,false),&CancelToken::new(),|_,_,_| {}).unwrap().0.is_empty());
        let result = scan(path,&target,&load(path,&target,true),&CancelToken::new(),|_,_,_| {}).unwrap();
        assert_eq!(result.0, vec![("file.s2z".into(),4)]);
    }

    #[test]
    #[cfg(any(windows,target_os="linux"))]
    fn rejects_missing_stale_corrupt_foreign_and_wrong_manifest_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let target = manifest(&[("file.s2z", b"good")]);
        let text = serde_json::to_string(&target).unwrap();
        fs::write(path.join("manifest.json"), &text).unwrap();
        fs::write(path.join("file.s2z"), b"good").unwrap();
        assert!(load(path,&target,false).is_empty());
        let (_,_,rows)=scan(path,&target,&VerifiedRows::new(),&CancelToken::new(),|_,_,_| {}).unwrap();
        save(path,&target,&text,rows,&CancelToken::new());
        let receipt = fs::read(path.join(RECEIPT)).unwrap();
        assert_eq!(load(path,&target,false).len(),1);
        fs::write(path.join("manifest.json"), format!("{text} ")).unwrap();
        assert!(load(path,&target,false).is_empty());
        fs::write(path.join("manifest.json"), &text).unwrap();
        let mut envelope: Envelope = serde_json::from_slice(&receipt).unwrap();
        envelope.payload.push(' ');
        fs::write(path.join(RECEIPT), serde_json::to_vec(&envelope).unwrap()).unwrap();
        assert!(load(path,&target,false).is_empty());
        fs::write(path.join(RECEIPT), &receipt).unwrap();
        fs::write(other.path().join(RECEIPT), &receipt).unwrap();
        fs::write(other.path().join("manifest.json"), &text).unwrap();
        assert!(load(other.path(),&target,false).is_empty());
        let mut envelope: Envelope = serde_json::from_slice(&receipt).unwrap();
        let mut cache: Cache = serde_json::from_str(&envelope.payload).unwrap();
        cache.rows.get_mut("file.s2z").unwrap().sha256="0".repeat(64);
        envelope.payload=serde_json::to_string(&cache).unwrap();
        envelope.sha256=digest(envelope.payload.as_bytes());
        fs::write(path.join(RECEIPT),serde_json::to_vec(&envelope).unwrap()).unwrap();
        assert!(load(path,&target,false).is_empty());
    }

    #[test]
    #[cfg(any(windows,target_os="linux"))]
    fn executable_and_unknown_files_always_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let target = manifest(&[("game.exe", b"good"), ("file.unknown", b"good")]);
        let mut forged = VerifiedRows::new();
        for (name,entry) in &target.files {
            fs::write(path.join(name), b"evil").unwrap();
            let metadata=stamp(&File::open(path.join(name)).unwrap()).unwrap();
            forged.insert(name.clone(), VerifiedRow { size:entry.size, sha256:entry.sha256.clone(), stamp:metadata });
        }
        let result=scan(path,&target,&forged,&CancelToken::new(),|_,_,_| {}).unwrap();
        assert_eq!(result.0, vec![("file.unknown".into(),4),("game.exe".into(),4)]);
        assert!(result.2.is_empty());
    }

    #[test]
    fn duplicate_manifest_and_cache_rows_fail_closed() {
        let duplicate=br#"{"version":"2.2.6.1","files":{"file.s2z":{"sha256":"1111111111111111111111111111111111111111111111111111111111111111","size":4},"file.s2z":{"sha256":"2222222222222222222222222222222222222222222222222222222222222222","size":4}}}"#;
        assert!(strict_manifest(duplicate).is_none());
        let duplicate_cache=br#"{"schema":1,"channel":"stable","platform":"linux","root":"x","prior_manifest_sha256":"x","rows":{"x":{"size":4,"sha256":"a","stamp":{"size":4,"volume":0,"id":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"modified":1,"modified_sub":0,"changed":1,"changed_sub":0}},"x":{"size":4,"sha256":"a","stamp":{"size":4,"volume":0,"id":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"modified":1,"modified_sub":0,"changed":1,"changed_sub":0}}}}"#;
        assert!(serde_json::from_slice::<Cache>(duplicate_cache).is_err());
    }

    #[test]
    fn cancelled_operation_does_not_write_cache() {
        let tmp=tempfile::tempdir().unwrap();
        let target=manifest(&[("file.s2z", b"good")]);
        let text=serde_json::to_string(&target).unwrap();
        fs::write(tmp.path().join("manifest.json"),&text).unwrap();
        let cancel=CancelToken::new();
        cancel.cancel();
        save(tmp.path(),&target,&text,VerifiedRows::new(),&cancel);
        assert!(!tmp.path().join(RECEIPT).exists());
    }

    #[test]
    #[cfg(any(windows,target_os="linux"))]
    fn concurrent_same_content_replacement_is_not_considered_verified() {
        let tmp=tempfile::tempdir().unwrap();
        let path=tmp.path();
        let content=vec![6u8; READ_BUFFER*2];
        let target=manifest(&[("file.s2z",&content)]);
        fs::write(path.join("file.s2z"),&content).unwrap();
        fs::write(path.join("replacement"),&content).unwrap();
        let changed=AtomicBool::new(false);
        let entry=&target.files["file.s2z"];
        let result=inspect(path,"file.s2z",entry,None,&||false,&|_| {
            if !changed.swap(true,Ordering::SeqCst) {
                // The open read handle continues to hold the original bytes;
                // the pathname now resolves to a different inode/file ID.
                fs::rename(path.join("replacement"), path.join("file.s2z")).unwrap();
            }
        });
        assert!(result.unwrap_err().contains("changed while checking"));
    }

    #[test]
    fn cache_extensions_allow_data_and_not_code() {
        assert!(cacheable("game/textures-high.S2Z"));
        assert!(cacheable("game/video.ivf"));
        assert!(!cacheable("game/s2-update"));
        assert!(!cacheable("game/game.DLL"));
        assert!(!cacheable("game/custom.py"));
        assert!(!cacheable("game/startup.cfg"));
        assert!(!cacheable("game/something.unrecognized"));
    }

    #[test]
    #[cfg(any(windows,target_os="linux"))]
    fn uninstall_removes_only_recognized_receipt() {
        let tmp=tempfile::tempdir().unwrap();
        let root=tmp.path();
        fs::write(root.join(RECEIPT),b"unrelated").unwrap();
        forget(root);
        assert_eq!(fs::read(root.join(RECEIPT)).unwrap(),b"unrelated");
        let target=manifest(&[("file.s2z",b"good")]);
        let text=serde_json::to_string(&target).unwrap();
        fs::write(root.join("manifest.json"),&text).unwrap();
        save(root,&target,&text,VerifiedRows::new(),&CancelToken::new());
        assert_eq!(fs::read(root.join(RECEIPT)).unwrap(),b"unrelated");
        fs::remove_file(root.join(RECEIPT)).unwrap();
        save(root,&target,&text,VerifiedRows::new(),&CancelToken::new());
        assert!(root.join(RECEIPT).is_file());
        fs::remove_file(root.join("manifest.json")).unwrap();
        forget(root);
        assert!(!root.join(RECEIPT).exists());
    }

    #[test]
    #[cfg(any(windows,target_os="linux"))]
    fn cache_publication_never_clobbers_racing_foreign_file_or_changed_receipt() {
        let tmp=tempfile::tempdir().unwrap();
        let root=tmp.path();
        let path=root.join(RECEIPT);
        let target=manifest(&[("file.s2z",b"good")]);
        let text=serde_json::to_string(&target).unwrap();
        fs::write(root.join("manifest.json"),&text).unwrap();
        let staged=tempfile::NamedTempFile::new_in(root).unwrap();
        fs::write(&path,b"racing foreign file").unwrap();
        assert!(publish_receipt(root,&path,staged,None,&CancelToken::new()).is_none());
        assert_eq!(fs::read(&path).unwrap(),b"racing foreign file");
        fs::remove_file(&path).unwrap();
        save(root,&target,&text,VerifiedRows::new(),&CancelToken::new());
        let previous=receipt_snapshot(root).unwrap();
        let staged=tempfile::NamedTempFile::new_in(root).unwrap();
        fs::write(&path,b"replaced after preflight").unwrap();
        assert!(publish_receipt(root,&path,staged,Some(previous),&CancelToken::new()).is_none());
        assert_eq!(fs::read(&path).unwrap(),b"replaced after preflight");
        fs::remove_file(&path).unwrap();
        save(root,&target,&text,VerifiedRows::new(),&CancelToken::new());
        fs::write(root.join("file.s2z"),b"good").unwrap();
        let (_,_,rows)=scan(root,&target,&VerifiedRows::new(),&CancelToken::new(),|_,_,_|{}).unwrap();
        save(root,&target,&text,rows,&CancelToken::new());
        assert_eq!(load(root,&target,false).len(),1);
    }

    #[test]
    fn rejects_wrong_destination_type_before_any_write() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("file")).unwrap();
        let target = manifest(&[("file", b"x")]);
        assert!(scan(tmp.path(), &target, &VerifiedRows::new(), &CancelToken::new(), |_,_,_| {}).unwrap_err().contains("Unexpected"));
        assert!(tmp.path().join("file").is_dir());
    }
}
