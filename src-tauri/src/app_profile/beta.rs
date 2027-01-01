//! Adapter for the signed beta updater shipped by the game.
use super::{Manifest, ManifestFile, PatchResult};
use crate::utils::CancelToken;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use super::update_progress;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use tauri::Manager;

pub const TRANSIENT: &str = "// Savage 2 Launcher transient commands\n";

pub fn baseline(text: &str, legacy: &str) -> String {
    // Strip only our own generated block (e.g. after an interrupted launch).
    let saved = text
        .split_once(TRANSIENT)
        .map_or(text, |(before, _)| before);
    if saved.trim() == legacy.trim()
        || (saved.starts_with(legacy)
            && saved[legacy.len()..].lines().all(|l| {
                [
                    "SetUsername ",
                    "SetPassword ",
                    "Login",
                    "Sleep ",
                    "Connect ",
                    "StartReplay ",
                ]
                .iter()
                .any(|prefix| l.starts_with(prefix))
            }))
    {
        return String::new();
    }
    saved.to_owned()
}

pub const HELPER: &str = if cfg!(windows) {
    "s2-update.exe"
} else {
    "s2-update"
};
const INSTALLER: &str = if cfg!(windows) {
    "Savage2CEInstall.exe"
} else {
    "Savage2CE.tar.gz"
};

pub fn executable(root: &Path) -> PathBuf {
    root.join(HELPER)
}

pub fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent("Savage2-Updater/1.0")
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())
}

async fn get(
    client: &reqwest::Client,
    url: &str,
    limit: u64,
    cancel: &CancelToken,
    mut progress: impl FnMut(u64),
) -> Result<Vec<u8>, String> {
    progress(0);
    let mut response = crate::utils::download_read(Some(cancel), client.get(url).send()).await?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("Beta download failed: {}", response.status()));
    }
    let mut data = Vec::new();
    let mut last = std::time::Instant::now();
    while let Some(chunk) = crate::utils::download_read(Some(cancel), response.chunk()).await? {
        if cancel.is_cancelled() {
            return Err("CANCELLED".into());
        }
        if (data.len() + chunk.len()) as u64 > limit {
            return Err("Oversized beta download.".into());
        }
        data.extend_from_slice(&chunk);
        if last.elapsed() >= std::time::Duration::from_millis(200) {
            progress(data.len() as u64);
            last = std::time::Instant::now();
        }
    }
    progress(data.len() as u64);
    Ok(data)
}

fn descriptor_hash(bytes: &[u8], id: &str) -> Result<String, String> {
    let record: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let digest = record["installerSha256"].as_str().unwrap_or_default();
    if record["snapshot"] != id
        || digest.len() != 64
        || !digest.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("Invalid beta installer descriptor.".into());
    }
    Ok(digest.to_ascii_lowercase())
}

// Discovery is shared, but the Linux archive and Windows installer have distinct hashes.
pub fn installer_snapshot(url: &str) -> Result<String, String> {
    let base = url.strip_suffix(INSTALLER).ok_or("Unexpected beta installer.")?;
    snapshot(&format!("{base}manifest.json")).map(str::to_owned)
}

pub async fn installer_hash(url: &str, cancel: &CancelToken) -> Result<String, String> {
    let id = installer_snapshot(url)?;
    let base = url.strip_suffix(INSTALLER).ok_or("Unexpected beta installer.")?;
    let bytes = get(&client()?, &format!("{base}release.json"), 4096, cancel, |_| {}).await?;
    descriptor_hash(&bytes, &id)
}

/// Only a verified Windows snapshot may reject a setup for insufficient space.
/// Unknown/old publications, missing pins or slow mirrors fall back to normal
/// NSIS. The installer still makes its own authoritative integrity/space check.
#[cfg(all(windows, test))]
fn checked_space_manifest(
    id: &str, idx: &[u8], sig: &[u8], raw: &[u8], key: &[u8],
) -> Option<Manifest> {
    super::setup_reconcile::SignedIndex::verify(Some(id), idx, sig, key)
        .ok()?.manifest(raw).ok()
}

#[cfg(windows)]
#[derive(Default)]
pub(super) struct SetupPreflight {
    pub selected: Option<super::setup_reconcile::SignedIndex>,
    pub checked_manifest: Option<Manifest>,
    pub message: Option<String>,
}

#[cfg(windows)]
pub(super) async fn space_preflight(root: &Path, url: &str, cancel: &CancelToken) -> SetupPreflight {
    async fn run(root: &Path, url: &str, cancel: &CancelToken) -> Option<SetupPreflight> {
        let free = super::setup_space::available(root)?;
        if free > 32_u64 << 30 { return None; }
        let id = installer_snapshot(url).ok()?;
        let base = url.strip_suffix(INSTALLER)?;
        let client = client().ok()?;
        let key = super::setup_reconcile::public_key().ok()?;
        let idx_url = format!("{base}update-v2.json");
        let sig_url = format!("{base}update-v2.sig");
        let manifest_url = format!("{base}manifest.json");
        let channel_url = "https://masterserver1.talesofnewerth.com/wb6/i686/beta/release.json";
        let (idx, sig, raw, channel) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            futures_util::try_join!(
                get(&client, &idx_url, 1 << 19, cancel, |_| {}),
                get(&client, &sig_url, 64, cancel, |_| {}),
                get(&client, &manifest_url, 8 << 20, cancel, |_| {}),
                get(&client, channel_url, 4096, cancel, |_| {})
            )
        }).await.ok()?.ok()?;
        let selected = super::setup_reconcile::SignedIndex::verify(Some(&id), &idx, &sig, &key).ok()?;
        let current = serde_json::from_slice::<serde_json::Value>(&channel).ok()
            .and_then(|v| v["snapshot"].as_str().map(str::to_owned));
        // A stale tile must not reject a different build. Keep the verified
        // selected identity for eventual completion reconciliation.
        let checked_manifest = if current.as_deref() == Some(id.as_str()) {
            selected.manifest(&raw).ok()
        } else { None };
        let message = if let Some(manifest) = checked_manifest.clone() {
            let root = root.to_owned();
            tokio::task::spawn_blocking(move || super::setup_space::shortfall(&root, &manifest))
                .await.ok().flatten()
        } else { None };
        Some(SetupPreflight { selected: Some(selected), checked_manifest, message })
    }
    run(root, url, cancel).await.unwrap_or_default()
}

/// The launcher setup file may share the game volume. Recheck an already
/// authenticated lower bound after it was staged. Only a newly proven
/// shortfall needs a fresh tiny current pointer; don't block a rollover.
#[cfg(windows)]
pub(super) async fn staged_setup_space(root: &Path, manifest: Manifest, id: &str, cancel: &CancelToken) -> Option<String> {
    let root = root.to_owned();
    let message = tokio::task::spawn_blocking(move || super::setup_space::shortfall(&root, &manifest))
        .await.ok().flatten()?;
    let client = client().ok()?;
    let raw = tokio::time::timeout(std::time::Duration::from_secs(3), get(&client,
        "https://masterserver1.talesofnewerth.com/wb6/i686/beta/release.json", 4096, cancel, |_| {}))
        .await.ok()?.ok()?;
    let current: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    (current["snapshot"].as_str() == Some(id)).then_some(message)
}

/// Two small immutable reads, overlapped with the setup transfer when the
/// space preflight did not already authenticate them. Failure leaves the old
/// exact-snapshot completion rule in place.
#[cfg(windows)]
pub(super) async fn selected_setup_index(url: &str, cancel: &CancelToken) -> Option<super::setup_reconcile::SignedIndex> {
    let id = installer_snapshot(url).ok()?;
    let base = url.strip_suffix(INSTALLER)?;
    let client = client().ok()?;
    let key = super::setup_reconcile::public_key().ok()?;
    let idx_url = format!("{base}update-v2.json");
    let sig_url = format!("{base}update-v2.sig");
    let (idx, sig) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        futures_util::try_join!(
            get(&client, &idx_url, 1 << 19, cancel, |_| {}),
            get(&client, &sig_url, 64, cancel, |_| {})
        )
    }).await.ok()?.ok()?;
    super::setup_reconcile::SignedIndex::verify(Some(&id), &idx, &sig, &key).ok()
}

#[cfg(all(windows, test))]
#[test]
fn disk_preflight_accepts_only_matching_signed_windows_beta_manifest() {
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    let kp = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
    let key = kp.public_key().as_ref();
    let e = serde_json::json!({"size":1,"sha256":"0".repeat(64)});
    let raw=serde_json::to_vec(&serde_json::json!({"version":"2.2.7.0","files":{"savage2.exe":e,"s2-update.exe":e,"game/resources0.s2z":e}})).unwrap();
    let mut i = serde_json::json!({"schema":1,"platform":"windows","channel":"beta",
        "snapshot":"123-1","version":"2.2.7.0","manifest":hex::encode(Sha256::digest(&raw))});
    let orig = serde_json::to_vec(&i).unwrap();
    let sig = kp.sign(&orig);
    assert!(checked_space_manifest("123-1", &orig, sig.as_ref(), &raw, key).is_some());
    assert_eq!(checked_bootstrap_entry("123-1", &orig, sig.as_ref(), &raw, key).unwrap().size, 1);
    assert!(checked_bootstrap_entry("123-2", &orig, sig.as_ref(), &raw, key).is_err());
    assert!(checked_bootstrap_entry("123-1", &orig, &[0;64], &raw, key).is_err());
    assert!(checked_bootstrap_entry("123-1", &orig, sig.as_ref(), b"changed", key).is_err());
    assert!(checked_space_manifest("124-1", &orig, sig.as_ref(), &raw, key).is_none());
    assert!(checked_space_manifest("123-1", &orig, &[0; 64], &raw, key).is_none());
    assert!(checked_space_manifest("123-1", &orig, sig.as_ref(), b"changed", key).is_none());
    i["platform"] = "linux".into();
    let bad = serde_json::to_vec(&i).unwrap();
    assert!(checked_space_manifest("123-1", &bad, kp.sign(&bad).as_ref(), &raw, key).is_none());
}

/// Optional display data only. Use the immutable sibling of the installer,
/// never the current channel or a total from a different publication.
#[cfg(windows)]
pub(super) async fn installer_manifest(url: &str, cancel: &CancelToken) -> Option<Manifest> {
    installer_snapshot(url).ok()?;
    let base = url.strip_suffix(INSTALLER)?;
    let bytes = get(&client().ok()?, &format!("{base}manifest.json"), 8 << 20, cancel, |_| {})
        .await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn snapshot(url: &str) -> Result<&str, String> {
    let platform = if cfg!(windows) {
        "wb6/i686"
    } else {
        "lr1/x86_64"
    };
    let prefix = format!("https://masterserver1.talesofnewerth.com/{platform}/releases/beta/");
    let id = url
        .strip_prefix(&prefix)
        .and_then(|s| s.strip_suffix("/manifest.json"))
        .ok_or("Beta requires a pinned release. Retry the update.")?;
    let (run, attempt) = id.split_once('-').ok_or("Invalid beta snapshot.")?;
    if [run, attempt].iter().any(|part| {
        part.starts_with('0')
            || part.is_empty()
            || !part.bytes().all(|b| b.is_ascii_digit())
            || part.parse::<u64>().is_err()
    }) {
        return Err("Invalid beta snapshot.".into());
    }
    Ok(id)
}

// Display hint only. The helper verifies the receipt signature before any update.
pub fn receipt(root: &Path) -> Option<serde_json::Value> {
    if root.join(".s2-update/pending.json").exists() {
        return None;
    }
    let path = root.join(".s2-update/installed.json");
    if path.metadata().ok()?.len() > 1024 * 1024 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(bytes.get(64..)?).ok()?;
    let platform = if cfg!(windows) { "windows" } else { "linux" };
    (value["channel"] == "beta" && value["platform"] == platform && value["schema"] == 1)
        .then_some(value)
}

pub fn managed_install(root: &Path) -> bool {
    root.join(".s2-update/pending.json").exists() || root.join(".s2-update/installed.json").exists()
}

// Only a quick pre-launch hint. Never use local metadata to apply a patch.
// The helper authenticates everything on update or repair.
pub fn needs_repair(root: &Path, id: &str) -> bool {
    // Metadata follows Unix links; a correct signed receipt alone does not mean
    // an older managed folder can survive the next ordinary update.
    #[cfg(target_os="linux")]
    if super::linux_recovery::known_layout(root){return true;}
    let Some(record) = receipt(root) else {
        return true;
    };
    if record["snapshot"] != id || !executable(root).is_file() {
        return true;
    }
    let path = root.join("manifest.json");
    if !path.metadata().is_ok_and(|m| m.len() <= 8 << 20) {
        return true;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return true;
    };
    if record["manifest"] != hex::encode(Sha256::digest(&bytes)) {
        return true;
    }
    let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
        return true;
    };
    manifest.files.iter().any(|(name, entry)| {
        !root
            .join(name)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() == entry.size)
    })
}

// Win32 ERROR_VIRUS_INFECTED and ERROR_VIRUS_DELETED are distinct from
// ordinary access denied, sharing violations and a missing file.
fn security_io_code(windows: bool, error: &std::io::Error) -> Option<i32> {
    if !windows { return None; }
    error.raw_os_error().filter(|code| matches!(*code, 225 | 226))
}

fn security_message(code: i32) -> String {
    format!("Windows security blocked or removed a beta updater file (error {code}). Stop the beta update. Keep antivirus enabled and the file quarantined. Check Windows Security > Virus & threat protection > Protection history for the detection name and contact support. Do not restore or allow the file; wait for a verified release or Microsoft review.")
}

fn io_message(context: &str, error: &std::io::Error) -> String {
    if let Some(code) = security_io_code(cfg!(windows), error) {
        return security_message(code);
    }
    format!("{context}: {error}")
}

// The signed helper is a separate process. Recognize the reported staging
// operation's exact Rust OS-error suffix only on unsuccessful Windows exits.
// Do not infer a security detection from a filename, the user's own text,
// a successful helper, or any other operating system.
fn helper_security_code(windows: bool, successful: bool, stderr: &[u8]) -> Option<i32> {
    if !windows || successful { return None; }
    for line in String::from_utf8_lossy(stderr).lines() {
        let line = line.strip_prefix("Error: ").unwrap_or(line);
        let Some(rest) = line.strip_prefix("staging ") else { continue; };
        let Some((path, detail)) = rest.rsplit_once(": ") else { continue; };
        if path.is_empty() { continue; }
        for (code, suffix) in [(225, " (os error 225)"), (226, " (os error 226)")] {
            if detail.strip_suffix(suffix).is_some_and(|message| !message.trim().is_empty()) {
                return Some(code);
            }
        }
    }
    None
}

fn helper_sha256(path: &Path, cancel: &CancelToken) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| io_message("Cannot open beta updater", &e))?;
    helper_sha256_reader(file, cancel)
}

fn helper_sha256_reader(mut file: impl Read, cancel: &CancelToken) -> Result<String, String> {
    let mut sha = Sha256::new();
    let mut bytes = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        if cancel.is_cancelled() { return Err("CANCELLED".into()); }
        let count = file.read(&mut bytes).map_err(|e| io_message("Cannot read beta updater", &e))?;
        if count == 0 { break; }
        total += count as u64;
        if total > 32 << 20 {
            return Err("The existing beta updater is unexpectedly large. Keep the file and contact support before repairing it.".into());
        }
        sha.update(&bytes[..count]);
    }
    if cancel.is_cancelled() { return Err("CANCELLED".into()); }
    Ok(hex::encode(sha.finalize()))
}

// A readable mismatch is repairable; a security, sharing, permissions or
// unexpected-layout error is not authorization to run another executable.
#[cfg(windows)]
fn installed_helper_matches(root: &Path, entry: &ManifestFile, cancel: &CancelToken) -> Result<Option<bool>, String> {
    use std::os::windows::fs::MetadataExt;
    let path = executable(root);
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_message("Cannot inspect beta updater", &e)),
    };
    if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
        return Err("Cannot repair a non-regular beta updater.".into());
    }
    // Read even a truncated/differently sized helper so a blocked open/read
    // cannot be mistaken for ordinary corruption and trigger bootstrap.
    let digest = helper_sha256(&path, cancel)?;
    Ok(Some(metadata.len() == entry.size && digest == entry.sha256))
}

fn installed_helper(root: &Path) -> Result<PathBuf, String> {
    let path = executable(root);
    let metadata = path.symlink_metadata().map_err(|e| {
        io_message("Cannot find the beta updater. Verify the signed beta installation or contact support", &e)
    })?;
    if !metadata.is_file() {
        return Err("Expected a regular beta updater executable.".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err("Expected a regular beta updater, not a reparse point.".into());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // Older launchers patch plain files without preserving the executable bit.
        if metadata.mode() & 0o100 == 0 {
            if metadata.nlink() != 1 {
                return Err("Cannot repair a linked beta executable.".into());
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("Cannot make the beta updater executable. {e}"))?;
        }
    }
    Ok(path)
}

// An existing v1 installation trusts the same pinned HTTPS distribution as a fresh
// install. Fetch only the helper. From here the helper verifies the signed index,
// the manifest and each staged file before applying anything to the game.
fn seed_helper(
    root: &Path,
    bytes: &[u8],
    entry: &ManifestFile,
) -> Result<Option<tempfile::TempPath>, String> {
    if bytes.is_empty()
        || bytes.len() as u64 != entry.size
        || hex::encode(Sha256::digest(bytes)) != entry.sha256
    {
        return Err("Beta updater failed verification.".into());
    }
    let mut temp = tempfile::Builder::new()
        .prefix("beta-bootstrap-")
        .suffix(std::env::consts::EXE_SUFFIX)
        .tempfile_in(root)
        .map_err(|e| io_message("Cannot create beta updater stage", &e))?;
    temp.write_all(bytes).map_err(|e| io_message("Cannot write beta updater stage", &e))?;
    temp.as_file().sync_all().map_err(|e| io_message("Cannot save beta updater stage", &e))?;
    // Do not retry via a different helper if Windows has just reported a
    // security block on the installed helper. Never overwrite an unknown helper.
    let path = executable(root);
    let current = if cfg!(windows) { path.symlink_metadata() } else { path.metadata() };
    let existing = match current {
        Ok(meta) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
                    return Err("Cannot repair a non-regular beta updater.".into());
                }
            }
            #[cfg(not(windows))]
            let _ = meta;
            true
        }
        Err(e) if cfg!(windows) && e.kind() != std::io::ErrorKind::NotFound =>
            return Err(io_message("Cannot inspect beta updater", &e)),
        Err(_) => false,
    };
    // A temporary sibling lets the signed transaction replace it or recover a pending rename.
    if existing || managed_install(root) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        return Ok(Some(temp.into_temp_path()));
    }
    temp.persist_noclobber(executable(root))
        .map_err(|e| io_message("Cannot install beta updater stage", &e.error))?;
    Ok(None)
}

/// A Windows recovery must authenticate the exact immutable manifest
/// before choosing or executing its official helper. No unsigned fallback.
#[cfg(windows)]
fn checked_bootstrap_entry(
    id: &str, index: &[u8], signature: &[u8], manifest: &[u8], key: &[u8],
) -> Result<ManifestFile, String> {
    let authenticated = super::setup_reconcile::SignedIndex::verify(Some(id), index, signature, key)?;
    authenticated.manifest(manifest)?.files.remove(HELPER)
        .filter(|entry| entry.size > 0 && entry.size <= 32 << 20)
        .ok_or_else(|| "Signed beta updater missing or invalid in the selected release.".into())
}

#[cfg(windows)]
pub(super) async fn verified_bootstrap_entry(
    manifest_url: &str, raw: &[u8], client: &reqwest::Client, cancel: &CancelToken,
) -> Result<ManifestFile, String> {
    let id = snapshot(manifest_url)?;
    let base = manifest_url.strip_suffix("manifest.json").ok_or("Invalid beta manifest URL.")?;
    let idx_url = format!("{base}update-v2.json");
    let sig_url = format!("{base}update-v2.sig");
    let key = super::setup_reconcile::public_key()?;
    let (index, signature) = futures_util::try_join!(
        get(client, &idx_url, 1 << 19, cancel, |_| {}),
        get(client, &sig_url, 64, cancel, |_| {})
    )?;
    checked_bootstrap_entry(id, &index, &signature, raw, &key)
}

pub async fn bootstrap(
    app: &tauri::AppHandle,
    root: &Path,
    manifest: &str,
    entry: &ManifestFile,
    client: &reqwest::Client,
    cancel: &CancelToken,
) -> Result<Option<tempfile::TempPath>, String> {
    snapshot(manifest)?;
    if entry.size == 0 || entry.size > 32 << 20 {
        return Err("Invalid beta updater size.".into());
    }
    #[cfg(windows)]
    let prior = installed_helper_matches(root, entry, cancel)?;
    #[cfg(windows)]
    if prior == Some(true) { return Ok(None); }
    #[cfg(not(windows))]
    match executable(root).symlink_metadata() {
        Ok(m) => {
            if m.is_file() && m.len() == entry.size && helper_sha256(&executable(root),cancel)? == entry.sha256 {
                return Ok(None);
            }
        }
        _ => {}
    }
    let base = manifest.strip_suffix("manifest.json").unwrap();
    let bytes = get(client, &format!("{base}files/{HELPER}"), entry.size, cancel,
        |current| emit(app, "downloading", current, entry.size, true)).await?;
    emit(app, "verifying", 0, 0, true);
    #[cfg(windows)]
    if prior.is_some() {
        match installed_helper_matches(root, entry, cancel)? {
            Some(true) => return Ok(None),
            Some(false) => (),
            None => return Err("The beta updater disappeared during verification. Check the drive and Windows Security Protection History; keep protection enabled and contact support if a file was blocked.".into()),
        }
    }
    seed_helper(root, &bytes, entry)
}

// Internal outcome only: never match human-formatted errors or stdout as a retry signal.
enum RunError {
    Other(String),
    #[cfg(target_os = "linux")]
    OldManagedLink,
}
impl From<String> for RunError {
    fn from(s: String) -> Self {
        Self::Other(s)
    }
}
impl From<&str> for RunError {
    fn from(s: &str) -> Self {
        Self::Other(s.into())
    }
}
impl RunError {
    fn message(self) -> String {
        match self {
            Self::Other(s) => s,
            #[cfg(target_os = "linux")]
            Self::OldManagedLink => super::linux_recovery::GUIDE.into(),
        }
    }
}
pub async fn run(
    root: PathBuf,
    manifest: &str,
    app: &tauri::AppHandle,
    cancel: &CancelToken,
    bootstrap: Option<tempfile::TempPath>,
    repair: bool,
) -> Result<PatchResult, String> {
    once(root, manifest, app, cancel, bootstrap, repair)
        .await
        .map_err(RunError::message)
}

#[cfg(target_os = "linux")]
pub fn packaged_linux_candidate(root:&Path)->bool{
    option_env!("S2_LINUX_BETA_RECOVERY_SNAPSHOT").is_some_and(|s|!s.is_empty())
        && !managed_install(root) && super::linux_recovery::known_layout(root)
}

#[cfg(target_os = "linux")]
pub async fn run_managed_linux(
    root: PathBuf,
    manifest: &str,
    app: &tauri::AppHandle,
    cancel: &CancelToken,
    packaged: bool,
    repair: bool,
) -> Result<PatchResult, String> {
    use super::linux_recovery as recovery;
    struct Launcher<'a> {
        root: PathBuf,
        manifest: &'a str,
        app: &'a tauri::AppHandle,
        cancel: &'a CancelToken,
        repair: bool,
    }
    #[async_trait::async_trait]
    impl recovery::Delivery for Launcher<'_> {
        type Output = PatchResult;
        async fn run(
            &self,
            temp: Option<tempfile::TempPath>,
        ) -> Result<PatchResult, recovery::Failure> {
            once(
                self.root.clone(),
                self.manifest,
                self.app,
                self.cancel,
                temp,
                self.repair,
            )
            .await
            .map_err(|e| match e {
                RunError::OldManagedLink => recovery::Failure::OldLink,
                RunError::Other(s) => recovery::Failure::Other(s),
            })
        }
        async fn get(&self, leaf: &str, cap: u64, show: bool) -> Result<Vec<u8>, String> {
            // Production origins are fixed by snapshot(); never accept arbitrary URLs or redirects.
            let base = self
                .manifest
                .strip_suffix("manifest.json")
                .ok_or("Invalid Beta manifest URL.")?;
            get(
                &client()?,
                &format!("{base}{leaf}"),
                cap,
                self.cancel,
                |n| {
                    if show {
                        emit(self.app, "downloading_setup", n, cap, true);
                    }
                },
            )
            .await
        }
        fn cancelled(&self) -> bool {
            self.cancel.is_cancelled()
        }
        fn verifying(&self) {
            emit(self.app, "verifying", 0, 0, true);
        }
    }
    let id = snapshot(manifest)?;
    let io = Launcher {
        root: root.clone(),
        manifest,
        app,
        cancel,
        repair,
    };
    recovery::deliver(
        &io,
        &root,
        id,
        option_env!("S2_BETA_PUBLIC_KEY").unwrap_or(""),
        option_env!("S2_LINUX_BETA_RECOVERY_HELPER_SHA256").unwrap_or(""),
        Some(recovery::Bundle{
            snapshot:option_env!("S2_LINUX_BETA_RECOVERY_SNAPSHOT").unwrap_or(""),
            bytes:include_bytes!(concat!(env!("OUT_DIR"),"/beta-linux-recovery-helper.bin")),
        }),
        packaged,
    )
    .await
}

async fn once(
    root: PathBuf,
    manifest: &str,
    app: &tauri::AppHandle,
    cancel: &CancelToken,
    bootstrap: Option<tempfile::TempPath>,
    repair: bool,
) -> Result<PatchResult, RunError> {
    let id = snapshot(manifest)?.to_owned();
    let app = app.clone();
    let cancel = cancel.clone();
    let operation = crate::lifecycle::protect_current().map_err(RunError::from)?;
    tauri::async_runtime::spawn_blocking(move || {
        let _operation = operation;
        update(root, id, app, cancel, bootstrap, repair)
    }).await
        .map_err(|e| e.to_string())?
}

fn update(
    root: PathBuf,
    id: String,
    app: tauri::AppHandle,
    cancel: CancelToken,
    bootstrap: Option<tempfile::TempPath>,
    repair: bool,
) -> Result<PatchResult, RunError> {
    update_process(root,id,cancel,bootstrap,repair,|event| {let _=app.emit_all("progress_info",event);})
}

// The signed helper's repair mode alone permits recovering a damaged primary
// receipt from an authenticated backup. Never reset receipts or relax the
// snapshot: explicit verification still targets the same immutable release.
fn helper_args(id: &str, repair: bool) -> [&str; 2] {
    [if repair { "repair" } else { "update" }, id]
}

fn update_process(
    root:PathBuf,id:String,cancel:CancelToken,bootstrap:Option<tempfile::TempPath>,
    repair: bool, mut emit:impl FnMut(update_progress::Event)
)->Result<PatchResult,RunError>{
    if cancel.is_cancelled() {
        return Err("CANCELLED".into());
    }
    let mut command = match &bootstrap {
        Some(path) => Command::new(path),
        None => Command::new(installed_helper(&root)?),
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    // The update subcommand has no cooperative cancel channel yet. Do not
    // kill the subprocess based on the stdout phase: lines may be buffered
    // while the helper has already started replacing the live files.
    emit(update_progress::Event::starting());
    command
        .args(helper_args(&id, repair))
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = start_helper(&mut command, &cancel)?;
    let (output, repaired) = update_progress::follow(&root, child, emit)
        .map_err(|e| io_message("Cannot read beta updater result", &e))?;
    #[cfg(target_os = "linux")]
    if super::linux_recovery::eligible(output.status.code(), &output.stderr) {
        return Err(RunError::OldManagedLink);
    }
    if !output.status.success() {
        if let Some(code) = helper_security_code(cfg!(windows), false, &output.stderr) {
            return Err(security_message(code).into());
        }
        return Err(format!("Beta update failed ({}). {}",
            output.status, String::from_utf8_lossy(&output.stderr)).into());
    }
    if !receipt(&root).is_some_and(|r| r["snapshot"] == id) {
        return Err(format!("Beta update did not produce the expected verified receipt. {}",
            String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(PatchResult { repaired, ..PatchResult::default() })
}

fn start_helper(command: &mut Command, cancel: &CancelToken) -> Result<Child, String> {
    #[cfg(target_os = "linux")]
    {
        super::linux_recovery::start_child(command,||cancel.is_cancelled())
    }
    #[cfg(not(target_os = "linux"))]
    {
        if cancel.is_cancelled() {
            return Err("CANCELLED".into());
        }
        command.spawn().map_err(|e| io_message("Cannot start beta updater", &e))
    }
}

fn emit(app: &tauri::AppHandle, state: &str, current: u64, total: u64, can_cancel: bool) {
    let _ = app.emit_all("progress_info", serde_json::json!({
        "state": state, "current": current, "total": total, "canCancel": can_cancel,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn same_version_beta_package_stock_links_request_repair() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let raw = serde_json::json!({"version":"2.2.6.29","files":{(HELPER):{"size":3,"sha256":"unused"}}}).to_string();
        let state=root.join(".s2-update");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(root.join("manifest.json"), &raw).unwrap();
        std::fs::write(executable(root), b"abc").unwrap();
        let record=serde_json::json!({"schema":1,"channel":"beta","platform":"linux","snapshot":"51215630597-2","manifest":hex::encode(Sha256::digest(raw.as_bytes()))}).to_string();
        std::fs::write(state.join("installed.json"),[&[0u8;64][..],record.as_bytes()].concat()).unwrap();
        assert!(!needs_repair(root,"51215630597-2"));
        std::fs::write(root.join("libluajit-5.1.so.2.1.1761727121"),b"fixture").unwrap();
        symlink("libluajit-5.1.so.2.1.1761727121",root.join("libluajit-5.1.so")).unwrap();
        assert!(needs_repair(root,"51215630597-2"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn actual_managed_process_needs_matching_receipt_and_exact_exit() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(".s2-update");
        std::fs::create_dir(&state).unwrap();
        // Display readback only; the signing chain is exercised in linux_recovery tests.
        let receipt = serde_json::json!({"schema":1,"platform":"linux","channel":"beta","snapshot":"50-1"});
        std::fs::write(state.join("installed.json"),[&[0u8;64][..],receipt.to_string().as_bytes()].concat()).unwrap();
        let helper = executable(root.path());
        for (body,id,expected) in [
            ("echo 'symlink in managed path' >&2; exit 1","50-1","link"),
            ("echo 'symlink in managed path' >&2; exit 2","50-1","other"),
            ("echo 'disk full' >&2; exit 1","50-1","other"),
            ("echo 'symlink in managed path' >&2; exit 0","51-1","other"),
            ("exit 0","51-1","other"), ("exit 0","50-1","ok"),
        ]{
            std::fs::write(&helper,format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&helper,std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut count=0;
            let outcome=update_process(root.path().to_owned(),id.into(),CancelToken::new(),None,false,|_|count+=1);
            assert!(count>0); // the real progress monitor stays wired up
            let kind=match outcome{Ok(_)=>"ok",Err(RunError::OldManagedLink)=>"link",Err(RunError::Other(_))=>"other"};
            assert_eq!(kind,expected,"{body}, {id}");
        }
    }

    #[test]
    fn explicit_verify_uses_repair_and_keeps_the_immutable_snapshot() {
        let id="53064007075-1";
        let mut ordinary=Command::new("fixture");
        ordinary.args(helper_args(id,false));
        assert_eq!(ordinary.get_args().collect::<Vec<_>>(),["update",id]);
        let mut repair=Command::new("fixture");
        repair.args(helper_args(id,true));
        assert_eq!(repair.get_args().collect::<Vec<_>>(),["repair",id]);
    }

    #[cfg(target_os="linux")]
    #[test]
    fn managed_helper_process_receives_repair_mode_only_when_requested() {
        use std::os::unix::fs::PermissionsExt;
        let root=tempfile::tempdir().unwrap();
        let state=root.path().join(".s2-update");
        std::fs::create_dir(&state).unwrap();
        let receipt=serde_json::json!({"schema":1,"platform":"linux","channel":"beta","snapshot":"50-1"});
        std::fs::write(state.join("installed.json"),[&[0u8;64][..],receipt.to_string().as_bytes()].concat()).unwrap();
        let path=executable(root.path());
        for repair in [false,true] {
            let expected=if repair {"repair"} else {"update"};
            std::fs::write(&path,format!("#!/bin/sh\ntest \"$1\" = {expected} && test \"$2\" = 50-1\n")).unwrap();
            std::fs::set_permissions(&path,std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(update_process(root.path().to_owned(),"50-1".into(),CancelToken::new(),None,repair,|_|{}).is_ok());
        }
    }

    #[test]
    fn cancellation_is_authoritative_at_helper_spawn_boundary() {
        let missing = tempfile::tempdir().unwrap().path().join("spawning-must-not-be-attempted");
        let mut command = Command::new(missing);
        let cancel = CancelToken::new();
        cancel.cancel();
        assert_eq!(start_helper(&mut command, &cancel).unwrap_err(), "CANCELLED");
        cancel.reset();
        assert!(start_helper(&mut command, &cancel).unwrap_err().starts_with("Cannot start beta updater:"));
    }

    #[test]
    fn security_errors_use_only_windows_typed_codes_and_failed_staging_stderr() {
        for code in [225, 226] {
            let error=std::io::Error::from_raw_os_error(code);
            assert_eq!(security_io_code(true,&error),Some(code));
            assert_eq!(security_io_code(false,&error),None);
            let message=io_message("Cannot stage beta file",&error);
            if cfg!(windows) { assert_eq!(message,security_message(code)); }
            else { assert!(message.starts_with("Cannot stage beta file:")); }
            let exact=format!("staging s2-update.exe: Operation did not complete successfully because the file contains a virus or potentially unwanted software. (os error {code})");
            assert_eq!(helper_security_code(true,false,exact.as_bytes()),Some(code));
            assert_eq!(helper_security_code(true,true,exact.as_bytes()),None);
            assert_eq!(helper_security_code(false,false,exact.as_bytes()),None);
            let prefixed=format!("Error: {exact}\r\n");
            assert_eq!(helper_security_code(true,false,prefixed.as_bytes()),Some(code));
            let message=security_message(code);
            assert!(message.contains("Keep antivirus enabled"));
            assert!(message.contains("Protection history"));
            assert!(message.contains("Do not restore or allow"));
        }
        for code in [2, 5, 32] {
            assert_eq!(security_io_code(true,&std::io::Error::from_raw_os_error(code)),None);
        }
        for text in [
            "staging s2-update.exe: Access denied (os error 5)",
            "staging s2-update.exe: Sharing violation (os error 32)",
            "staging game/mod (os error 225): File not found (os error 2)",
            "staging game/mod (os error 226)",
            "staging s2-update.exe: (os error 225)",
            "an arbitrary filename (os error 225)",
            "staging unrelated: error (os error 225) other text",
        ] {
            assert_eq!(helper_security_code(true,false,text.as_bytes()),None,"{text}");
        }
    }

    #[test]
    fn first_upgrade_checks_bytes_and_never_clobbers_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bytes = b"test helper";
        let mut entry = ManifestFile {
            size: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(bytes)),
        };
        assert!(seed_helper(root, b"bad! helper", &entry).is_err());
        assert!(seed_helper(root, &bytes[1..], &entry).is_err());
        assert!(!executable(root).exists());
        seed_helper(root, bytes, &entry).unwrap();
        entry.sha256 = hex::encode(Sha256::digest(b"next helper"));
        let sibling = seed_helper(root, b"next helper", &entry).unwrap().unwrap();
        assert_eq!(std::fs::read(&sibling).unwrap(), b"next helper");
        drop(sibling);
        assert_eq!(
            std::fs::read(installed_helper(root).unwrap()).unwrap(),
            bytes
        );
        assert_eq!(root.read_dir().unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_bootstrap_preserves_non_regular_existing_helper() {
        let dir=tempfile::tempdir().unwrap();
        let root=dir.path();
        let bytes=b"official fixture";
        let entry=ManifestFile { size:bytes.len() as u64,sha256:hex::encode(Sha256::digest(bytes)) };
        std::fs::create_dir(executable(root)).unwrap();
        assert!(seed_helper(root,bytes,&entry).is_err());
        assert!(executable(root).is_dir());
        assert_eq!(root.read_dir().unwrap().count(),1);
    }

    #[cfg(windows)]
    #[test]
    fn explicit_windows_repair_distinguishes_readable_corruption_from_denied_access() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir=tempfile::tempdir().unwrap();
        let root=dir.path();
        let official=b"official fixture";
        let entry=ManifestFile { size:official.len() as u64,sha256:hex::encode(Sha256::digest(official)) };
        let cancel=CancelToken::new();
        assert_eq!(installed_helper_matches(root,&entry,&cancel).unwrap(),None);
        let path=executable(root);
        for candidate in [&official[..5], &b"altered! fixture"[..], &official[..]] {
            std::fs::write(&path,candidate).unwrap();
            assert_eq!(installed_helper_matches(root,&entry,&cancel).unwrap(),Some(candidate==official));
            assert_eq!(std::fs::read(&path).unwrap(),candidate);
        }
        // A mismatched length must not trigger official bootstrap if the
        // existing executable cannot be even opened/read.
        std::fs::write(&path,&official[..5]).unwrap();
        let held=std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&path).unwrap();
        assert!(installed_helper_matches(root,&entry,&cancel).is_err());
        drop(held);
        assert_eq!(std::fs::read(&path).unwrap(),&official[..5]);
        let staged=seed_helper(root,official,&entry).unwrap().unwrap();
        assert_eq!(std::fs::read(&staged).unwrap(),official);
        assert_eq!(std::fs::read(&path).unwrap(),&official[..5]);
        drop(staged);
        assert_eq!(root.read_dir().unwrap().count(),1);
    }

    #[cfg(windows)]
    #[test]
    fn helper_read_security_or_permission_errors_are_not_mismatch() {
        struct Fault(i32);
        impl Read for Fault {
            fn read(&mut self,_:&mut [u8])->std::io::Result<usize> {
                Err(std::io::Error::from_raw_os_error(self.0))
            }
        }
        let cancel=CancelToken::new();
        for code in [5,32,225,226] {
            let error=helper_sha256_reader(Fault(code),&cancel).unwrap_err();
            if code >= 225 {
                assert!(error.contains("Keep antivirus enabled"),"{error}");
                assert!(error.contains("Do not restore or allow"),"{error}");
            } else {
                assert!(error.contains("Cannot read beta updater"),"{error}");
            }
        }
        cancel.cancel();
        assert_eq!(helper_sha256_reader(&b"fixture"[..],&cancel).unwrap_err(),"CANCELLED");
    }

    #[test]
    fn quick_check_detects_republish_truncation_and_pending_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let state = root.join(".s2-update");
        std::fs::create_dir(&state).unwrap();
        let raw = serde_json::json!({"version":"2.2.6.9","files":{(HELPER):{"size":3,"sha256":"unused"}}}).to_string();
        std::fs::write(root.join("manifest.json"), &raw).unwrap();
        std::fs::write(executable(root), b"abc").unwrap();
        assert!(needs_repair(root, "12-1"));
        let record =
            serde_json::json!({"schema":1,"channel":"beta","platform":std::env::consts::OS,
            "snapshot":"12-1","manifest":hex::encode(Sha256::digest(raw.as_bytes()))})
            .to_string();
        std::fs::write(
            state.join("installed.json"),
            [&[0u8; 64][..], record.as_bytes()].concat(),
        )
        .unwrap();
        assert!(!needs_repair(root, "12-1"));
        assert!(needs_repair(root, "12-2"));
        std::fs::write(executable(root), b"ab").unwrap();
        assert!(needs_repair(root, "12-1"));
        std::fs::write(executable(root), b"abc").unwrap();
        std::fs::write(state.join("pending.json"), "[]").unwrap();
        assert!(needs_repair(root, "12-1"));
        assert!(receipt(root).is_none());
    }

    #[test]
    fn installer_digest_must_belong_to_selected_release() {
        let digest = "0a".repeat(32);
        let record = serde_json::json!({"snapshot":"234-5","installerSha256":digest}).to_string();
        assert_eq!(descriptor_hash(record.as_bytes(), "234-5").unwrap(), digest);
        assert!(descriptor_hash(record.as_bytes(), "234-6").is_err());
        assert!(descriptor_hash(b"{}", "234-5").is_err());
    }

    #[test]
    fn migrates_only_launcher_owned_settings() {
        let legacy = "set upd_checkForUpdates false\n";
        assert!(baseline(legacy, legacy).is_empty());
        assert!(baseline(&format!("{legacy}Sleep 500\nConnect host\n"), legacy).is_empty());
        let custom = format!("{legacy}set musicVolume 0.5\n");
        assert_eq!(
            baseline(&format!("{custom}{TRANSIENT}Login\n"), legacy),
            custom
        );
    }

    #[test]
    fn accepts_only_immutable_beta_urls() {
        let platform = if cfg!(windows) {
            "wb6/i686"
        } else {
            "lr1/x86_64"
        };
        let url = format!(
            "https://masterserver1.talesofnewerth.com/{platform}/releases/beta/123-1/manifest.json"
        );
        assert_eq!(snapshot(&url).unwrap(), "123-1");
        for bad in [
            url.replace("beta", "latest"),
            url.replace("123-1", "../1"),
            url.replace("https", "http"),
            url.replace("123-1", "0-1"),
        ] {
            assert!(snapshot(&bad).is_err());
        }
    }
}
