//! Adapter for the signed beta updater shipped by the game.
use super::{Manifest, ManifestFile, PatchResult, ProgressPayload};
use crate::utils::CancelToken;
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
) -> Result<Vec<u8>, String> {
    let mut response = client.get(url).send().await.map_err(|e| e.to_string())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("Beta download failed: {}", response.status()));
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if cancel.is_cancelled() {
            return Err("CANCELLED".into());
        }
        if (data.len() + chunk.len()) as u64 > limit {
            return Err("Oversized beta download.".into());
        }
        data.extend_from_slice(&chunk);
    }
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
pub async fn installer_hash(url: &str, cancel: &CancelToken) -> Result<String, String> {
    let base = url
        .strip_suffix(INSTALLER)
        .ok_or("Unexpected beta installer.")?;
    let manifest = format!("{base}manifest.json");
    let id = snapshot(&manifest)?;
    let bytes = get(&client()?, &format!("{base}release.json"), 4096, cancel).await?;
    descriptor_hash(&bytes, id)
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

fn installed_helper(root: &Path) -> Result<PathBuf, String> {
    let path = executable(root);
    let metadata = path.symlink_metadata().map_err(|e| {
        format!("Cannot find the beta updater. Reinstall the signed beta installer. {e}")
    })?;
    if !metadata.is_file() {
        return Err("Expected a regular beta updater executable.".into());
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
        .map_err(|e| e.to_string())?;
    temp.write_all(bytes).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    // Never overwrite or run an unknown helper left in a v1 install. A temporary
    // sibling lets the signed transaction replace it, or recover a pending rename.
    if executable(root).exists() || managed_install(root) {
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
        .map_err(|e| e.to_string())?;
    Ok(None)
}

pub async fn bootstrap(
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
    let path = executable(root);
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() == entry.size)
        && super::s2::S2AppProfile::sha256_file(&path)? == entry.sha256
    {
        return Ok(None);
    }
    let base = manifest.strip_suffix("manifest.json").unwrap();
    let bytes = get(client, &format!("{base}files/{HELPER}"), entry.size, cancel).await?;
    seed_helper(root, &bytes, entry)
}

pub async fn run(
    root: PathBuf,
    manifest: &str,
    app: &tauri::AppHandle,
    cancel: &CancelToken,
    bootstrap: Option<tempfile::TempPath>,
) -> Result<PatchResult, String> {
    let id = snapshot(manifest)?.to_owned();
    let app = app.clone();
    let cancel = cancel.clone();
    tauri::async_runtime::spawn_blocking(move || update(root, id, app, cancel, bootstrap))
        .await
        .map_err(|e| e.to_string())?
}

fn update(
    root: PathBuf,
    id: String,
    app: tauri::AppHandle,
    cancel: CancelToken,
    bootstrap: Option<tempfile::TempPath>,
) -> Result<PatchResult, String> {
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
    let mut child = command
        .args(["update", &id])
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Cannot start beta updater: {e}"))?;
    let mut result = PatchResult::default();
    let mut committing = false;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let Ok(line) = line else { break };
        if line == "committing" || line == "done" {
            committing = true;
        }
        if !committing && cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err("CANCELLED".into());
        }
        if let Some(name) = line.strip_prefix("file ") {
            result.repaired.push(name.into());
        }
        let mut items = line.split_whitespace();
        if let (Some(phase @ ("checking" | "staging")), Some(n), Some(total)) =
            (items.next(), items.next(), items.next())
        {
            if let (Ok(current), Ok(total)) = (n.parse(), total.parse()) {
                let _ = app.emit_all(
                    "progress_info",
                    ProgressPayload {
                        state: if phase == "checking" {
                            "checking"
                        } else {
                            "verifying"
                        }
                        .into(),
                        current,
                        total,
                    },
                );
            }
        }
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() || !receipt(&root).is_some_and(|r| r["snapshot"] == id) {
        return Err(format!(
            "Beta update failed. Close the game and retry. {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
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
