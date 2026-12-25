//! A managed Beta install must never obtain an executable from the v1 HTTPS-only seed path.
use super::{Manifest, ManifestFile};
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};

pub const GUIDE: &str = "The Linux Beta updater stopped at a symbolic link. Keep this folder intact; a compatible update is needed for in-place repair.";
pub fn eligible(code: Option<i32>, stderr: &[u8]) -> bool {
    code == Some(1)
        && [
            b"symlink in managed path".as_slice(),
            b"symlink in managed path\n",
            b"symlink in managed path\r\n",
        ]
        .contains(&stderr)
}
fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn serial(s: &str) -> Option<(u64, u64)> {
    let (r, a) = s.split_once('-')?;
    let (r, a): (u64, u64) = (r.parse().ok()?, a.parse().ok()?);
    (r != 0 && a != 0 && s == format!("{r}-{a}")).then_some((r, a))
}
fn version(s: &str) -> Option<[u32; 4]> {
    let mut out = [0; 4];
    let parts: Vec<_> = s.split('.').collect();
    if !(3..=4).contains(&parts.len()) {
        return None;
    }
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        out[i] = p.parse().ok()?;
    }
    Some(out)
}

#[derive(Deserialize)]
pub struct Index {
    schema: u32,
    channel: String,
    platform: String,
    snapshot: String,
    version: String,
    manifest: String,
}
pub fn index(bytes: &[u8], sig: &[u8], key: &[u8]) -> Result<Index, String> {
    if bytes.len() > 1 << 19 {
        return Err("Oversized signed Beta index.".into());
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(bytes, sig)
        .map_err(|_| "Untrusted Beta index.")?;
    let i: Index = serde_json::from_slice(bytes).map_err(|_| "Invalid Beta index.")?;
    if i.schema != 1
        || i.channel != "beta"
        || i.platform != "linux"
        || serial(&i.snapshot).is_none()
        || version(&i.version).is_none()
        || !digest(&i.manifest)
    {
        return Err("Unexpected Beta index target.".into());
    }
    Ok(i)
}

pub fn policy(key: &str, fixed: &str) -> Result<Vec<u8>, String> {
    if !digest(key) || !digest(fixed) {
        return Err(GUIDE.into());
    }
    hex::decode(key).map_err(|_| GUIDE.into())
}

// The temporary sibling executes by pathname because the updater derives its root from
// current_exe(). Do not stage in a symlinked, third-party-owned or shared writable tree.
fn private_tree(root: &Path) -> Result<(), String> {
    if !root.is_absolute() || root.canonicalize().map_err(|e| e.to_string())? != root {
        return Err(GUIDE.into());
    }
    // SAFETY: geteuid takes no arguments and has no memory preconditions.
    let uid = unsafe { libc::geteuid() };
    for dir in root.ancestors() {
        let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
        if !meta.is_dir()
            || (meta.uid() != uid && (dir == root || meta.uid() != 0))
            || meta.mode() & 0o022 != 0
        {
            return Err(GUIDE.into());
        }
    }
    Ok(())
}

fn no_receipt(root: &Path) -> Result<bool, String> {
    private_tree(root)?;
    let state = root.join(".s2-update");
    match fs::symlink_metadata(&state) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        _ => private_tree(&state)?,
    }
    for f in ["installed.json", "installed-backup.json", "pending.json"] {
        match fs::symlink_metadata(state.join(f)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            _ => return Ok(false),
        }
    }
    Ok(true)
}
pub fn base_receipt(root: &Path, key: &[u8]) -> Result<Index, String> {
    private_tree(root)?;
    let state = root.join(".s2-update");
    private_tree(&state)?;
    match fs::symlink_metadata(state.join("pending.json")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        _ => {
            return Err(
                "An interrupted Beta update needs recovery before refreshing the updater.".into(),
            )
        }
    }
    // Require the primary signed receipt. Do not infer a floor from missing or damaged state.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.join("installed.json"))
        .map_err(|_| GUIDE)?;
    if !file.metadata().map_err(|_| GUIDE)?.is_file() {
        return Err(GUIDE.into());
    }
    let mut raw = Vec::new();
    file.take((1 << 20) + 1)
        .read_to_end(&mut raw)
        .map_err(|_| GUIDE)?;
    if raw.len() <= 64 || raw.len() > 1 << 20 {
        return Err(GUIDE.into());
    }
    index(&raw[64..], &raw[..64], key)
}

pub fn known_layout(root: &Path) -> bool {
    let target = Path::new("libluajit-5.1.so.2.1.1761727121");
    fs::symlink_metadata(root.join(target)).is_ok_and(|m| m.is_file())
        && ["libluajit-5.1.so", "libluajit-5.1.so.2"]
            .iter()
            .any(|name| {
                fs::read_link(root.join(name)).is_ok_and(|p| p.as_os_str() == target.as_os_str())
            })
}

fn authenticated_entry(
    old: &Index,
    new: &Index,
    id: &str,
    raw: &[u8],
) -> Result<ManifestFile, String> {
    if new.snapshot != id
        || serial(&new.snapshot) < serial(&old.snapshot)
        || version(&new.version) < version(&old.version)
        || (new.snapshot == old.snapshot
            && (new.manifest != old.manifest || new.version != old.version))
    {
        return Err("Stale or conflicting Beta release.".into());
    }
    if hash(raw) != new.manifest {
        return Err("Signed Beta manifest did not match.".into());
    }
    let mut m: Manifest = serde_json::from_slice(raw).map_err(|_| "Invalid Beta manifest.")?;
    let h = m
        .files
        .remove("s2-update")
        .ok_or("Missing Linux Beta updater.")?;
    if m.version != new.version
        || !m.files.contains_key("savage2")
        || h.size == 0
        || h.size > 32 << 20
        || !digest(&h.sha256)
    {
        return Err(GUIDE.into());
    }
    Ok(h)
}
fn prove_packaged_install(root: &Path, new: &Index, id: &str, raw: &[u8]) -> Result<(), String> {
    if !no_receipt(root)? || new.snapshot != id || hash(raw) != new.manifest || !known_layout(root)
    {
        return Err(GUIDE.into());
    }
    let m: Manifest = serde_json::from_slice(raw).map_err(|_| GUIDE)?;
    if m.version != new.version {
        return Err(GUIDE.into());
    }
    // No receipt means no rollback floor. Only accept the exact signed package of
    // the selected .29 snapshot, never an unknown previous game/helper binary.
    for name in ["savage2", "s2-update", "libluajit-5.1.so.2.1.1761727121"] {
        let e = m.files.get(name).ok_or(GUIDE)?;
        if !digest(&e.sha256) || e.size == 0 || e.size > 8 << 30 {
            return Err(GUIDE.into());
        }
        verified_regular(root, name, e)?;
    }
    let canonical = m
        .files
        .get("libluajit-5.1.so.2.1.1761727121")
        .ok_or(GUIDE)?;
    for name in ["libluajit-5.1.so", "libluajit-5.1.so.2"] {
        let e = m.files.get(name).ok_or(GUIDE)?;
        if e.size != canonical.size || e.sha256 != canonical.sha256 {
            return Err(GUIDE.into());
        }
        match fs::read_link(root.join(name)) {
            Ok(target) if target == Path::new("libluajit-5.1.so.2.1.1761727121") => (),
            _ => verified_regular(root, name, e)?,
        }
    }
    Ok(())
}

pub fn entry(
    old: &Index,
    new: &Index,
    id: &str,
    raw: &[u8],
    fixed: &str,
) -> Result<ManifestFile, String> {
    let h = authenticated_entry(old, new, id, raw)?;
    if !digest(fixed) || h.sha256 != fixed {
        return Err(GUIDE.into());
    }
    Ok(h)
}

pub struct Bundle<'a> {
    pub snapshot: &'a str,
    pub bytes: &'a [u8],
}

// The fixed helper is part of the signed launcher, not the game's old helper entry.
// The selected publication still exclusively authorizes all *game* file contents.
fn bundled_entry(bundle: &Bundle<'_>, id: &str, fixed: &str) -> Result<ManifestFile, String> {
    if bundle.snapshot != id
        || serial(id).is_none()
        || bundle.bytes.is_empty()
        || bundle.bytes.len() > 32 << 20
        || !digest(fixed)
        || hash(bundle.bytes) != fixed
    {
        return Err(GUIDE.into());
    }
    Ok(ManifestFile {
        sha256: fixed.into(),
        size: bundle.bytes.len() as u64,
    })
}

fn verified_regular(root: &Path, name: &str, expected: &ManifestFile) -> Result<(), String> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(name))
        .map_err(|_| GUIDE)?;
    let m = f.metadata().map_err(|_| GUIDE)?;
    if !m.is_file() || m.len() != expected.size {
        return Err(GUIDE.into());
    }
    let mut h = Sha256::new();
    let n = std::io::copy(&mut f.take(expected.size + 1), &mut h).map_err(|_| GUIDE)?;
    if n != expected.size || hex::encode(h.finalize()) != expected.sha256 {
        return Err(GUIDE.into());
    }
    Ok(())
}

fn verify_bundled_result(root: &Path, key: &[u8], new: &Index, raw: &[u8]) -> Result<(), String> {
    let committed = base_receipt(root, key)?;
    if committed.snapshot != new.snapshot
        || committed.version != new.version
        || committed.manifest != new.manifest
    {
        return Err(GUIDE.into());
    }
    let m: Manifest = serde_json::from_slice(raw).map_err(|_| GUIDE)?;
    for name in [
        "libluajit-5.1.so",
        "libluajit-5.1.so.2",
        "libluajit-5.1.so.2.1.1761727121",
        "s2-update",
    ] {
        let e = m.files.get(name).ok_or(GUIDE)?;
        // The signed target may intentionally still carry the old updater. Verify it,
        // don't install the compatibility helper as a game-owned file.
        verified_regular(root, name, e)?;
    }
    Ok(())
}

pub fn sibling(
    root: &Path,
    bytes: &[u8],
    entry: &ManifestFile,
) -> Result<tempfile::TempPath, String> {
    private_tree(root)?;
    if bytes.is_empty() || bytes.len() as u64 != entry.size || hash(bytes) != entry.sha256 {
        return Err("Beta updater failed verification.".into());
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".s2-beta-recovery-")
        .tempfile_in(root)
        .map_err(|e| e.to_string())?;
    temp.write_all(bytes)
        .and_then(|_| {
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o700))
        })
        .and_then(|_| temp.as_file().sync_all())
        .map_err(|e| e.to_string())?;
    Ok(temp.into_temp_path())
}

pub fn already_fixed(root: &Path, expected: &ManifestFile) -> Result<bool, String> {
    let mut f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("s2-update"))
        .map_err(|e| e.to_string())?;
    let m = f.metadata().map_err(|e| e.to_string())?;
    if !m.is_file() {
        return Err(GUIDE.into());
    }
    if m.len() != expected.size {
        return Ok(false);
    }
    let mut h = Sha256::new();
    std::io::copy(&mut (&mut f).take(expected.size + 1), &mut h).map_err(|e| e.to_string())?;
    Ok(hex::encode(h.finalize()) == expected.sha256)
}

// Linux can report ETXTBSY if another thread's fork momentarily inherits a
// writable executable descriptor. A failed Command::spawn returns no Child,
// so only this error is safe to repeat. Never repeat a started updater.
pub fn start_child(
    command: &mut std::process::Command,
    cancelled: impl FnMut() -> bool,
) -> Result<std::process::Child, String> {
    retry_busy_spawn(|| command.spawn(), cancelled)
}

fn retry_busy_spawn<T>(
    mut spawn: impl FnMut() -> std::io::Result<T>,
    mut cancelled: impl FnMut() -> bool,
) -> Result<T, String> {
    // Five attempts, at most 375 ms of backoff.
    for delay in [25, 50, 100, 200, 0] {
        if cancelled() {
            return Err("CANCELLED".into());
        }
        match spawn() {
            Ok(child) => return Ok(child),
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && delay > 0 => {
                if cancelled() {
                    return Err("CANCELLED".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            Err(err) => return Err(format!("Cannot start beta updater: {err}")),
        }
    }
    unreachable!("last attempt always returns")
}

pub enum Failure {
    OldLink,
    Other(String),
}
#[async_trait::async_trait]
pub trait Delivery: Sync {
    type Output;
    async fn run(&self, temp: Option<tempfile::TempPath>) -> Result<Self::Output, Failure>;
    async fn get(&self, leaf: &str, cap: u64, show: bool) -> Result<Vec<u8>, String>;
    fn cancelled(&self) -> bool;
    fn verifying(&self);
}

// The launcher calls this for managed Linux Beta only. The adapter runs the normal
// updater command, reports progress, and fetches only the pinned immutable siblings.
pub async fn deliver<D: Delivery>(
    io: &D,
    root: &Path,
    id: &str,
    pubkey: &str,
    fixed: &str,
    bundled: Option<Bundle<'_>>,
    packaged: bool,
) -> Result<D::Output, String> {
    if !packaged {
        match io.run(None).await {
            Ok(done) => return Ok(done),
            Err(Failure::Other(e)) => return Err(e),
            Err(Failure::OldLink) => (),
        }
    }
    if io.cancelled() {
        return Err("CANCELLED".into());
    }
    let key = policy(pubkey, fixed)?;
    let old = if packaged {
        if !bundled.as_ref().is_some_and(|b| b.snapshot == id) || !no_receipt(root)? {
            return Err(GUIDE.into());
        }
        None
    } else {
        Some(base_receipt(root, &key)?)
    };
    if !known_layout(root) {
        return Err(GUIDE.into());
    }
    io.verifying();
    let raw_index = io.get("update-v2.json", 1 << 19, false).await?;
    let sig = io.get("update-v2.sig", 64, false).await?;
    let new = index(&raw_index, &sig, &key)?;
    let raw = io.get("manifest.json", 8 << 20, false).await?;
    let use_bundle = bundled.as_ref().filter(|b| b.snapshot == id);
    let helper = if let Some(bundle) = use_bundle {
        if let Some(old) = &old {
            authenticated_entry(old, &new, id, &raw)?;
        } else {
            prove_packaged_install(root, &new, id, &raw)?;
        }
        bundled_entry(bundle, id, fixed)?
    } else {
        entry(old.as_ref().ok_or(GUIDE)?, &new, id, &raw, fixed)?
    };
    if already_fixed(root, &helper)? {
        return Err(GUIDE.into());
    }
    let bytes = if let Some(bundle) = use_bundle {
        bundle.bytes.to_vec()
    } else {
        io.get("files/s2-update", helper.size, true).await?
    };
    if io.cancelled() {
        return Err("CANCELLED".into());
    }
    io.verifying();
    // Receipt may change while fetching. The fixed helper rechecks once more under its own lock.
    if packaged {
        prove_packaged_install(root, &new, id, &raw)?;
    } else {
        let current = base_receipt(root, &key)?;
        if use_bundle.is_some() {
            authenticated_entry(&current, &new, id, &raw)?;
        } else {
            entry(&current, &new, id, &raw, fixed)?;
        }
    }
    let temp = sibling(root, &bytes, &helper)?;
    // Exactly one retry, never via the legacy seed path or an unverified helper.
    let done = io.run(Some(temp)).await.map_err(|e| match e {
        Failure::OldLink => GUIDE.to_owned(),
        Failure::Other(s) => s,
    })?;
    if use_bundle.is_some() {
        verify_bundled_result(root, &key, &new, &raw)?;
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use std::os::unix::fs::symlink;
    fn key() -> Ed25519KeyPair {
        Ed25519KeyPair::from_pkcs8(
            Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
                .unwrap()
                .as_ref(),
        )
        .unwrap()
    }
    fn rec(
        k: &Ed25519KeyPair,
        snap: &str,
        ver: &str,
        raw: &[u8],
        platform: &str,
        channel: &str,
    ) -> Vec<u8> {
        let b = serde_json::to_vec(
            &serde_json::json!({"schema":1,"channel":channel,"platform":platform,
            "snapshot":snap,"version":ver,"manifest":hash(raw)}),
        )
        .unwrap();
        [k.sign(&b).as_ref(), &b].concat()
    }
    fn ix(k: &Ed25519KeyPair, r: &[u8]) -> Result<Index, String> {
        index(&r[64..], &r[..64], k.public_key().as_ref())
    }
    fn manifest(ver: &str, bytes: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"version":ver,"files":{
        "savage2":{"size":10,"sha256":hash(b"game")},"s2-update":{"size":bytes.len(),"sha256":hash(bytes)}
    }})).unwrap()
    }
    fn sandbox() -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix(".s2-launcher-tests-")
            .tempdir_in(std::env::var_os("HOME").unwrap())
            .unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }
    #[test]
    fn busy_exec_retry_starts_exactly_once_after_writer_closes() {
        let d = sandbox();
        let root = d.path();
        let exe = root.join("busy-fixture");
        fs::write(&exe, b"#!/bin/sh\nprintf x >> marker\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let writer = fs::OpenOptions::new().write(true).open(&exe).unwrap();
        let (go, wait) = std::sync::mpsc::channel();
        let close = std::thread::spawn(move || {
            wait.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(60));
            drop(writer);
        });
        let mut cmd = std::process::Command::new(&exe);
        cmd.current_dir(root);
        let mut attempts = 0;
        let mut child = retry_busy_spawn(
            || {
                let ret = cmd.spawn();
                attempts += 1;
                if attempts == 1 {
                    assert_eq!(
                        ret.as_ref().err().and_then(|e| e.raw_os_error()),
                        Some(libc::ETXTBSY)
                    );
                    go.send(()).unwrap();
                }
                ret
            },
            || false,
        )
        .unwrap();
        assert!(child.wait().unwrap().success());
        close.join().unwrap();
        assert!((2..=5).contains(&attempts));
        assert_eq!(fs::read(root.join("marker")).unwrap(), b"x");
    }

    #[test]
    fn busy_exec_retry_respects_cancel_exhaustion_and_other_errors() {
        use std::cell::Cell;
        let tries = Cell::new(0);
        let cancel = Cell::new(false);
        let x: Result<(), _> = retry_busy_spawn(
            || {
                tries.set(tries.get() + 1);
                cancel.set(true);
                Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
            },
            || cancel.get(),
        );
        assert_eq!(x.unwrap_err(), "CANCELLED");
        assert_eq!(tries.get(), 1);
        tries.set(0);
        let x: Result<(), _> = retry_busy_spawn(
            || {
                tries.set(tries.get() + 1);
                Err(std::io::Error::from_raw_os_error(libc::EACCES))
            },
            || false,
        );
        assert!(x.unwrap_err().starts_with("Cannot start beta updater:"));
        assert_eq!(tries.get(), 1);
        tries.set(0);
        let x: Result<(), _> = retry_busy_spawn(
            || {
                tries.set(tries.get() + 1);
                Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
            },
            || false,
        );
        assert!(x.unwrap_err().starts_with("Cannot start beta updater:"));
        assert_eq!(tries.get(), 5);
        tries.set(0);
        let x: Result<(), _> = retry_busy_spawn(
            || {
                tries.set(tries.get() + 1);
                Ok(())
            },
            || true,
        );
        assert_eq!(x.unwrap_err(), "CANCELLED");
        assert_eq!(tries.get(), 0);
    }

    #[test]
    fn exact_exit_only() {
        assert!(eligible(Some(1), b"symlink in managed path\n"));
        for s in [
            b"stale release".as_slice(),
            b"",
            b"error: symlink in managed path",
            b"symlink in managed path\nsecond",
        ] {
            assert!(!eligible(Some(1), s));
        }
        for c in [None, Some(0), Some(2)] {
            assert!(!eligible(c, b"symlink in managed path"));
        }
    }
    #[test]
    fn policies_are_exact_and_optional() {
        let d = hash(b"fixed");
        assert!(policy(&d, &d).is_ok());
        assert!(policy("", &d).is_err());
        assert!(policy(&d, "").is_err());
        assert!(policy(&d, "unknown").is_err());
    }
    #[test]
    fn signed_publication_and_floor() {
        let k = key();
        let raw = manifest("2.0.1", b"fixed");
        let fixed = hash(b"fixed");
        let old = ix(&k, &rec(&k, "30-1", "2.0.0", &[], "linux", "beta")).unwrap();
        let signed = rec(&k, "31-1", "2.0.1", &raw, "linux", "beta");
        let new = ix(&k, &signed).unwrap();
        assert!(entry(&old, &new, "31-1", &raw, &fixed).is_ok());
        assert!(entry(&old, &new, "30-1", &raw, &fixed).is_err());
        assert!(entry(&old, &new, "31-1", &manifest("2.0.1", b"other"), &fixed).is_err());
        assert!(entry(&old, &new, "31-1", &raw, &hash(b"not fixed")).is_err());
        assert!(ix(&key(), &signed).is_err());
        assert!(ix(&k, &rec(&k, "31-1", "2.0.1", &raw, "windows", "beta")).is_err());
        assert!(ix(&k, &rec(&k, "31-1", "2.0.1", &raw, "linux", "stable")).is_err());
        for (run, v) in [("32-1", "1.0.1"), ("29-1", "2.0.1"), ("30-1", "2.0.1")] {
            let m = manifest(v, b"fixed");
            let n = ix(&k, &rec(&k, run, v, &m, "linux", "beta")).unwrap();
            assert!(entry(&old, &n, run, &m, &fixed).is_err());
        }
        let n = ix(&k, &rec(&k, "31-1", "2.0.2", &raw, "linux", "beta")).unwrap();
        assert!(entry(&old, &n, "31-1", &raw, &fixed).is_err());
    }
    #[test]
    fn temporary_sibling_never_changes_existing_helper_or_leaf() {
        let d = sandbox();
        let root = d.path();
        let prior = b"installed";
        fs::write(root.join("s2-update"), prior).unwrap();
        fs::write(root.join("libluajit-5.1.so.2.1.1761727121"), b"lib").unwrap();
        assert!(!known_layout(root));
        symlink(
            "libluajit-5.1.so.2.1.1761727121",
            root.join("libluajit-5.1.so"),
        )
        .unwrap();
        assert!(known_layout(root));
        let b = b"fixed";
        let h = ManifestFile {
            sha256: hash(b),
            size: b.len() as u64,
        };
        assert!(!already_fixed(root, &h).unwrap());
        assert!(sibling(root, b"bad", &h).is_err());
        let sibling = sibling(root, b, &h).unwrap();
        let name = sibling.to_path_buf();
        assert_eq!(fs::read(&sibling).unwrap(), b);
        assert_eq!(
            fs::symlink_metadata(&sibling).unwrap().mode() & 0o777,
            0o700
        );
        drop(sibling);
        assert!(!name.exists());
        assert_eq!(fs::read(root.join("s2-update")).unwrap(), prior);
        assert!(root.join("libluajit-5.1.so").is_symlink());
        fs::write(root.join("s2-update"), b).unwrap();
        assert!(already_fixed(root, &h).unwrap());
    }
    #[test]
    fn interrupted_missing_damaged_or_linked_receipt_stops() {
        let d = sandbox();
        let root = d.path();
        let k = key();
        let state = root.join(".s2-update");
        fs::create_dir(&state).unwrap();
        let path = state.join("installed.json");
        let key = k.public_key().as_ref();
        assert!(base_receipt(root, key).is_err());
        let good = rec(&k, "12-1", "2.0.0", &[], "linux", "beta");
        fs::write(&path, &good).unwrap();
        assert!(base_receipt(root, key).is_ok());
        fs::write(state.join("pending.json"), b"[]").unwrap();
        assert!(base_receipt(root, key).is_err());
        fs::remove_file(state.join("pending.json")).unwrap();
        fs::write(&path, b"not a receipt").unwrap();
        assert!(base_receipt(root, key).is_err());
        fs::write(root.join("copy"), &good).unwrap();
        fs::remove_file(&path).unwrap();
        symlink("../copy", &path).unwrap();
        assert!(base_receipt(root, key).is_err());
        assert_eq!(fs::read(root.join("copy")).unwrap(), good);
    }
    #[test]
    fn shared_tree_never_stages_a_helper() {
        let d = sandbox();
        let root = d.path();
        fs::set_permissions(root, fs::Permissions::from_mode(0o777)).unwrap();
        let b = b"fixed";
        let h = ManifestFile {
            size: b.len() as u64,
            sha256: hash(b),
        };
        assert!(sibling(root, b, &h).is_err());
        assert!(root.read_dir().unwrap().next().is_none());
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    // Uses the same state machine as patch_update -> run_managed_linux and executes real
    // ELF/shebang paths on Linux; network transport and UI are in-memory, not a live release.
    #[test]
    fn managed_entry_process_matrix() {
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering::*},
            Mutex,
        };
        struct Io {
            root: std::path::PathBuf,
            signed: Vec<u8>,
            raw: Vec<u8>,
            wire: Vec<u8>,
            cancel_on_get: bool,
            cancel: AtomicBool,
            runs: AtomicUsize,
            fetched: Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl Delivery for Io {
            type Output = ();
            async fn run(&self, sibling: Option<tempfile::TempPath>) -> Result<(), Failure> {
                self.runs.fetch_add(1, SeqCst);
                let path = sibling
                    .as_ref()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| self.root.join("s2-update"));
                let mut cmd = std::process::Command::new(path);
                cmd.args(["update", "41-1"])
                    .current_dir(&self.root)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                let out = start_child(&mut cmd, || self.cancelled())
                    .unwrap()
                    .wait_with_output()
                    .unwrap();
                if out.status.success() {
                    return Ok(());
                }
                if eligible(out.status.code(), &out.stderr) {
                    return Err(Failure::OldLink);
                }
                Err(Failure::Other(
                    String::from_utf8_lossy(&out.stderr).into_owned(),
                ))
            }
            async fn get(&self, leaf: &str, cap: u64, show: bool) -> Result<Vec<u8>, String> {
                self.fetched.lock().unwrap().push(leaf.into());
                let data = match leaf {
                    "update-v2.json" => &self.signed[64..],
                    "update-v2.sig" => &self.signed[..64],
                    "manifest.json" => &self.raw,
                    "files/s2-update" => {
                        assert!(show);
                        if self.cancel_on_get {
                            self.cancel.store(true, SeqCst);
                        }
                        &self.wire[..]
                    }
                    _ => panic!("unexpected request"),
                };
                assert!(data.len() as u64 <= cap);
                Ok(data.to_vec())
            }
            fn cancelled(&self) -> bool {
                self.cancel.load(SeqCst)
            }
            fn verifying(&self) {}
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for case in [
            "recover",
            "old-ok",
            "unrelated",
            "already-fixed",
            "no-policy",
            "wrong-signer",
            "wrong-snapshot",
            "rollback",
            "tampered-manifest",
            "wrong-helper-bytes",
            "interrupted",
            "another-link",
            "new-rejects",
        ] {
            let d = sandbox();
            let root = d.path();
            let k = key();
            let keyhex = hex::encode(k.public_key().as_ref());
            let fail = b"#!/bin/sh\necho 'symlink in managed path' >&2; exit 1\n";
            let fixed = if case == "new-rejects" || case == "already-fixed" {
                fail.as_slice()
            } else {
                b"#!/bin/sh\ntest \"$1\" = update && test \"$2\" = 41-1 || exit 4\nprintf 'ran' > fixture-ran\n".as_slice()
            };
            let good = manifest("2.0.1", fixed);
            let raw = if case == "tampered-manifest" {
                manifest("2.0.1", b"changed")
            } else {
                good.clone()
            };
            let signed = rec(
                &k,
                if case == "wrong-snapshot" {
                    "41-2"
                } else {
                    "41-1"
                },
                "2.0.1",
                &good,
                "linux",
                "beta",
            );
            let old_code = match case {
                "old-ok" => b"#!/bin/sh\nexit 0\n".as_slice(),
                "unrelated" => b"#!/bin/sh\necho 'disk full' >&2; exit 1\n".as_slice(),
                "already-fixed" => fixed,
                _ => b"#!/bin/sh\n# old helper\necho 'symlink in managed path' >&2; exit 1\n"
                    .as_slice(),
            };
            let file = root.join("s2-update");
            fs::write(&file, old_code).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
            fs::create_dir(root.join(".s2-update")).unwrap();
            let installed = rec(
                &k,
                if case == "rollback" { "42-1" } else { "39-1" },
                "2.0.0",
                &[],
                "linux",
                "beta",
            );
            fs::write(root.join(".s2-update/installed.json"), &installed).unwrap();
            fs::write(root.join("libluajit-5.1.so.2.1.1761727121"), b"stock lib").unwrap();
            symlink(
                if case == "another-link" {
                    "not-the-official-target"
                } else {
                    "libluajit-5.1.so.2.1.1761727121"
                },
                root.join("libluajit-5.1.so"),
            )
            .unwrap();
            let wire = if case == "wrong-helper-bytes" {
                vec![0; fixed.len()]
            } else {
                fixed.to_vec()
            };
            let io = Io {
                root: root.to_path_buf(),
                signed,
                raw,
                wire,
                cancel_on_get: case == "interrupted",
                cancel: AtomicBool::new(false),
                runs: AtomicUsize::new(0),
                fetched: Mutex::new(vec![]),
            };
            let policyhash = if case == "no-policy" {
                String::new()
            } else {
                hash(fixed)
            };
            let verify = if case == "wrong-signer" {
                hex::encode(key().public_key().as_ref())
            } else {
                keyhex
            };
            let result = rt.block_on(deliver(
                &io,
                root,
                "41-1",
                &verify,
                &policyhash,
                None,
                false,
            ));
            assert_eq!(
                result.is_ok(),
                case == "recover" || case == "old-ok",
                "{case}"
            );
            assert_eq!(
                io.runs.load(SeqCst),
                if case == "recover" || case == "new-rejects" {
                    2
                } else {
                    1
                },
                "{case}"
            );
            assert_eq!(
                root.join("fixture-ran").exists(),
                case == "recover",
                "{case}"
            );
            if ["unrelated", "old-ok", "no-policy", "another-link"].contains(&case) {
                assert!(io.fetched.lock().unwrap().is_empty(), "{case}");
            }
            if case == "interrupted" {
                assert_eq!(result.unwrap_err(), "CANCELLED");
            }
            assert_eq!(fs::read(&file).unwrap(), old_code);
            assert_eq!(
                fs::read(root.join(".s2-update/installed.json")).unwrap(),
                installed
            );
            assert!(!fs::read_dir(root).unwrap().any(|x| x
                .unwrap()
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".s2-beta-recovery-")));
        }
    }
    #[test]
    fn same_snapshot_bundle_does_not_authorize_old_remote_bytes_as_fixed_helper() {
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering::*},
            Mutex,
        };
        struct Io {
            root: std::path::PathBuf,
            signed: Vec<u8>,
            raw: Vec<u8>,
            runs: AtomicUsize,
            fetched: Mutex<Vec<String>>,
            cancel: AtomicBool,
            cancel_on_manifest: bool,
        }
        #[async_trait::async_trait]
        impl Delivery for Io {
            type Output = ();
            async fn run(&self, sibling: Option<tempfile::TempPath>) -> Result<(), Failure> {
                self.runs.fetch_add(1, SeqCst);
                let p = sibling
                    .as_ref()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| self.root.join("s2-update"));
                let mut cmd = std::process::Command::new(p);
                cmd.args(["update", "51215630597-2"])
                    .current_dir(&self.root)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                let out = start_child(&mut cmd, || self.cancelled())
                    .unwrap()
                    .wait_with_output()
                    .unwrap();
                if out.status.success() {
                    return Ok(());
                }
                if eligible(out.status.code(), &out.stderr) {
                    return Err(Failure::OldLink);
                }
                Err(Failure::Other("fixture failed".into()))
            }
            async fn get(&self, leaf: &str, _: u64, _: bool) -> Result<Vec<u8>, String> {
                self.fetched.lock().unwrap().push(leaf.into());
                match leaf {
                    "update-v2.json" => Ok(self.signed[64..].to_vec()),
                    "update-v2.sig" => Ok(self.signed[..64].to_vec()),
                    "manifest.json" => {
                        if self.cancel_on_manifest {
                            self.cancel.store(true, SeqCst);
                        }
                        Ok(self.raw.clone())
                    }
                    _ => panic!("bundled lane must not download an executable"),
                }
            }
            fn cancelled(&self) -> bool {
                self.cancel.load(SeqCst)
            }
            fn verifying(&self) {}
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for case in [
            "same-snapshot",
            "old-installed",
            "tampered-bundle",
            "already-migrated-no-retry",
            "no-migration",
            "cancelled",
            "wrong-key",
            "newer-receipt",
            "packaged",
            "package-wrong-game",
            "package-wrong-helper",
            "package-pending",
            "package-unknown-alias",
            "package-stale",
            "package-cancelled",
        ] {
            let d = sandbox();
            let root = d.path();
            let k = key();
            let id = "51215630597-2";
            let v = "2.2.6.29";
            let old=b"#!/bin/sh\nif test -L libluajit-5.1.so; then echo 'symlink in managed path' >&2; exit 1; fi; exit 0\n";
            let alias = b"stock LuaJIT package";
            let new = if case == "no-migration" {
                b"#!/bin/sh\nexit 0\n".as_slice()
            } else {
                // Synthetic fixture only: fixed native updater's journal is covered by its own tests.
                b"#!/bin/sh\nset -e\ntest \"$1\" = update && test \"$2\" = 51215630597-2\nfor p in libluajit-5.1.so libluajit-5.1.so.2; do test -L \"$p\"; unlink \"$p\"; cp libluajit-5.1.so.2.1.1761727121 \"$p\"; done\nif test -f fixture-receipt; then cp fixture-receipt .s2-update/installed.json; fi\n".as_slice()
            };
            let entry = serde_json::json!({"size":alias.len(),"sha256":hash(alias)});
            let raw=serde_json::to_vec(&serde_json::json!({"version":v,"files":{
                "savage2":{"size":4,"sha256":hash(b"game")},
                "s2-update":{"size":old.len(),"sha256":hash(old)},
                "libluajit-5.1.so":entry.clone(),"libluajit-5.1.so.2":entry.clone(),"libluajit-5.1.so.2.1.1761727121":entry
            }})).unwrap();
            let receipt = rec(&k, id, v, &raw, "linux", "beta");
            fs::create_dir(root.join(".s2-update")).unwrap();
            let old_r = if case == "newer-receipt" {
                rec(&k, "51215630598-1", "2.2.6.30", &raw, "linux", "beta")
            } else if case == "old-installed" {
                rec(&k, "51215630000-1", "2.2.6.28", &raw, "linux", "beta")
            } else {
                receipt.clone()
            };
            let old_path = root.join("s2-update");
            fs::write(&old_path, old).unwrap();
            fs::set_permissions(&old_path, fs::Permissions::from_mode(0o700)).unwrap();
            let packaged = case.starts_with("package");
            if packaged {
                fs::write(root.join("fixture-receipt"), &receipt).unwrap();
                if case == "package-pending" {
                    fs::write(root.join(".s2-update/pending.json"), b"[]").unwrap();
                }
                if case == "package-stale" {
                    fs::write(root.join(".s2-update/installed-backup.json"), &old_r).unwrap();
                }
                if case == "package-wrong-helper" {
                    fs::write(&old_path, b"#!/bin/sh\nexit 9\n").unwrap();
                }
            } else {
                fs::write(root.join(".s2-update/installed.json"), &old_r).unwrap();
            }
            fs::write(
                root.join("savage2"),
                if case == "package-wrong-game" {
                    b"nope"
                } else {
                    b"game"
                },
            )
            .unwrap();
            fs::write(root.join("libluajit-5.1.so.2.1.1761727121"), alias).unwrap();
            for p in ["libluajit-5.1.so", "libluajit-5.1.so.2"] {
                if case == "already-migrated-no-retry" {
                    fs::write(root.join(p), alias).unwrap();
                } else {
                    symlink(
                        if case == "package-unknown-alias" {
                            "not-the-official-target"
                        } else {
                            "libluajit-5.1.so.2.1.1761727121"
                        },
                        root.join(p),
                    )
                    .unwrap();
                }
            }
            let io = Io {
                root: root.to_path_buf(),
                signed: receipt,
                raw,
                runs: AtomicUsize::new(0),
                fetched: Mutex::new(vec![]),
                cancel: AtomicBool::new(false),
                cancel_on_manifest: case == "cancelled" || case == "package-cancelled",
            };
            let keyhex = if case == "wrong-key" {
                hex::encode(key().public_key().as_ref())
            } else {
                hex::encode(k.public_key().as_ref())
            };
            let digest = if case == "tampered-bundle" {
                hash(b"not the approved bytes")
            } else {
                hash(new)
            };
            let ret = rt.block_on(deliver(
                &io,
                root,
                id,
                &keyhex,
                &digest,
                Some(Bundle {
                    snapshot: id,
                    bytes: new,
                }),
                packaged,
            ));
            assert_eq!(
                ret.is_ok(),
                case == "same-snapshot"
                    || case == "already-migrated-no-retry"
                    || case == "packaged",
                "{case}: {ret:?}"
            );
            // The fixture does not commit a new receipt on old snapshot; the final signed
            // readback must reject that partial success just like a no-op helper.
            assert_eq!(
                io.runs.load(SeqCst),
                if packaged {
                    if case == "packaged" {
                        1
                    } else {
                        0
                    }
                } else if ["same-snapshot", "old-installed", "no-migration"].contains(&case) {
                    2
                } else {
                    1
                },
                "{case}"
            );
            if case != "package-wrong-helper" {
                assert_eq!(fs::read(&old_path).unwrap(), old);
            }
            if case == "same-snapshot" || case == "packaged" {
                assert!(!known_layout(root));
                // The same stock helper now accepts the repaired directory.
                let mut cmd = std::process::Command::new(&old_path);
                cmd.current_dir(root).args(["update", "51215630598-1"]);
                assert!(start_child(&mut cmd, || false)
                    .unwrap()
                    .wait()
                    .unwrap()
                    .success());
            }
        }
    }
}
