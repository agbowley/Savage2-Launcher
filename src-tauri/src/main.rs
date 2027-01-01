// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

rust_i18n::i18n!("locales", fallback = "en");

mod utils;
mod lifecycle;
mod destination;
mod release_version;
mod app_profile;
mod mods;
mod replays;
mod server_browser;

use app_profile::AppProfile;
// use app_profile::official_setlist::OfficialSetlistProfile;
// use app_profile::yarg::YARGAppProfile;
use app_profile::s2::S2AppProfile;
use directories::BaseDirs;
use rust_i18n::t;
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::{Mutex, RwLock, atomic::{AtomicBool, Ordering}};

static NOTIFICATIONS_ENABLED: AtomicBool = AtomicBool::new(true);

/// Handle to a running game process so we can kill it from the frontend.
/// Normal spawns store a PID; elevated (ShellExecuteExW) launches store a raw
/// Windows HANDLE wrapped in a usize.
pub enum GameProcess {
    Child(u32),             // PID from std::process::Child
    #[cfg(target_os = "windows")]
    Elevated(usize),        // hProcess from ShellExecuteExW
}
unsafe impl Send for GameProcess {}

/// Per-profile map of running game processes.
/// If a profile key is present, that profile's game is currently running.
pub static GAME_PROCESSES: Mutex<Option<HashMap<String, GameProcess>>> = Mutex::new(None);
use tauri::{AppHandle, Manager, CustomMenuItem, SystemTray, SystemTrayMenu, SystemTrayMenuItem, SystemTraySubmenu, SystemTrayEvent};
use lifecycle::{ACTIVITY, Kind};
use window_shadows::set_shadow;

// ── WebView2 crash watchdog ────────────────────────────────────────
// Some users hit a STATUS_STACK_BUFFER_OVERRUN error page from WebView2
// at launch when the renderer cache/profile under
// `%LOCALAPPDATA%\<bundle identifier>\EBWebView` is corrupted.
//
// A marker file is written on startup (in `.setup()`, i.e. only in the
// surviving instance after the single-instance check) and removed by the
// frontend once it has loaded successfully. If the marker is still
// present at the next launch, the previous run never reached a healthy
// state, so WebView2's caches are deleted before the webview starts.
// After two consecutive unhealthy launches the whole EBWebView profile
// is deleted (this signs the user out and clears web storage).
#[cfg(target_os = "windows")]
mod webview2_watchdog {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    const BUNDLE_IDENTIFIER: &str = "net.savage2.launcher";
    const MARKER_FILE: &str = "webview2_unhealthy";

    /// Unhealthy-launch count carried from `cleanup()` (pre-webview) to
    /// `mark_unhealthy()` (setup), so escalation survives across the two.
    static UNHEALTHY_COUNT: AtomicU32 = AtomicU32::new(0);

    fn data_dir() -> Option<PathBuf> {
        directories::BaseDirs::new()
            .map(|d| d.data_local_dir().join(BUNDLE_IDENTIFIER))
    }

    /// Runs at the very start of `main()`, before the webview exists.
    /// If the previous launch never became healthy, delete stale WebView2
    /// caches; on repeated failures delete the entire EBWebView profile.
    pub fn cleanup() {
        let Some(dir) = data_dir() else { return };
        let marker = dir.join(MARKER_FILE);
        // No marker = previous run was healthy, nothing to do.
        let Ok(raw) = fs::read_to_string(&marker) else { return };
        let count = raw.trim().parse::<u32>().unwrap_or(0) + 1;

        let ebwebview = dir.join("EBWebView");
        if count >= 2 {
            // Repeated crashes: caches were not enough, wipe the profile.
            let _ = fs::remove_dir_all(&ebwebview);
            UNHEALTHY_COUNT.store(0, Ordering::SeqCst);
        } else {
            // First crash: delete renderer caches only (no data loss).
            for sub in [
                "Default/Cache",
                "Default/Code Cache",
                "Default/GPUCache",
                "Default/DawnGraphiteCache",
                "Default/DawnWebGPUCache",
                "Default/Service Worker/CacheStorage",
                "Default/Service Worker/ScriptCache",
                "ShaderCache",
                "GrShaderCache",
                "GraphiteDawnCache",
            ] {
                let _ = fs::remove_dir_all(ebwebview.join(sub));
            }
            UNHEALTHY_COUNT.store(1, Ordering::SeqCst);
        }
    }

    /// Called from `.setup()` (only reached by the instance that survives
    /// the single-instance check). Arms the watchdog for this run.
    pub fn mark_unhealthy() {
        if let Some(dir) = data_dir() {
            let _ = fs::create_dir_all(&dir);
            let _ = fs::write(
                dir.join(MARKER_FILE),
                UNHEALTHY_COUNT.load(Ordering::SeqCst).to_string(),
            );
        }
    }

    /// Called via the `webview_healthy` command once the frontend has
    /// loaded successfully. Disarms the watchdog.
    pub fn mark_healthy() {
        if let Some(dir) = data_dir() {
            let _ = fs::remove_file(dir.join(MARKER_FILE));
        }
    }
}

#[cfg(target_os = "windows")]
#[tauri::command]
fn webview_healthy() {
    webview2_watchdog::mark_healthy();
}

#[cfg(not(target_os = "windows"))]
#[tauri::command]
fn webview_healthy() {}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Settings {
    pub download_location: String,
    pub initialized: bool,
    #[serde(default)]
    pub profile_locations: HashMap<String, String>,
    #[serde(default)]
    pub profile_versions: HashMap<String, String>,
}

pub struct InnerState {
    pub local_data_dir: PathBuf,
    pub s2_folder: PathBuf,
    pub launcher_folder: PathBuf,
    pub temp_folder: PathBuf,

    pub settings: Settings,
}

impl InnerState {
    pub fn init(&mut self) -> Result<(), String> {
        let dirs = BaseDirs::new().ok_or("Failed to get directories.")?;

        self.local_data_dir = PathBuf::from(dirs.data_local_dir());

        self.s2_folder = PathBuf::from(dirs.data_local_dir());
        self.s2_folder.push("Savage 2");

        self.launcher_folder = PathBuf::from(&self.s2_folder);
        self.launcher_folder.push("Launcher");

        self.temp_folder = PathBuf::from(&self.launcher_folder);
        self.temp_folder.push("Temp");

        // Create launcher directory (for the settings)
        std::fs::create_dir_all(&self.launcher_folder)
            .map_err(|e| format!("Failed to create launcher directory.\n{:?}", e))?;

        // Load settings
        let settings_path = self.launcher_folder.join("settings.json");
        if settings_path.exists() {
            // Get file
            let settings_file = File::open(settings_path)
                .map_err(|e| format!("Failed to open settings.json file.\n{:?}", e))?;

            // Convert from json and save to settings
            let settings: Result<Settings, _> = serde_json::from_reader(settings_file);
            if let Ok(settings) = settings {
                self.settings = settings;
            } else {
                self.create_new_settings_file()?;
            }
        } else {
            self.create_new_settings_file()?;
        }

        // Each download owns a temporary directory. Never recursively clear
        // a shared location (it could contain an older custom installation).
        Ok(())
    }

    fn create_new_settings_file(&mut self) -> Result<(), String> {
        // Create new settings
        self.settings = Default::default();
        self.settings.download_location = self
            .s2_folder
            .clone()
            .into_os_string()
            .into_string()
            .unwrap();

        // Then save
        self.save_settings_file()?;

        Ok(())
    }

    pub fn save_settings_file(&mut self) -> Result<(), String> {
        // Keep the last usable selection if writing the replacement fails.
        let mut file = tempfile::NamedTempFile::new_in(&self.launcher_folder)
            .map_err(|e| format!("Cannot create settings file: {e}"))?;
        serde_json::to_writer(&mut file, &self.settings)
            .map_err(|e| format!("Cannot write settings: {e}"))?;
        file.persist(self.launcher_folder.join("settings.json"))
            .map_err(|e| format!("Cannot save settings: {e}"))?;
        Ok(())
    }
}

pub struct State(pub RwLock<InnerState>);

/// All known S2 profile keys (must match the tag_name values in the frontend release definitions).
const S2_PROFILES: &[&str] = &["latest", "beta", "legacy"];

#[tauri::command(async)]
fn init(state: tauri::State<State>) -> Result<(), String> {
    let mut state_guard = state.0.write().unwrap();
    state_guard.init()?;
    // Startup cleanup is best-effort and scoped to new, owned stage dirs.
    // An orphan setup may still be working; never treat that as a reason to
    // reset settings, erase its journal or prevent the rest of the UI loading.
    if let Ok(_operation) = ACTIVITY.begin(Kind::Settings, None) {
        if let Err(e) = lifecycle::check_stages(&state_guard.temp_folder) {
            log::warn!("Setup recovery pending: {e}");
        }
        for &profile in S2_PROFILES {
            let root = state_guard.settings.destination(&state_guard.local_data_dir, profile);
            if destination::validate_saved(&state_guard.settings, &state_guard.local_data_dir, profile).is_ok() {
                for folder in [&root, &root.join(destination::NESTED)] {
                    if let Err(e) = lifecycle::check_native_writer(folder).and_then(|_| lifecycle::check_stages(folder)) {
                        log::warn!("Game recovery pending for {profile}: {e}");
                    }
                }
            }
        }
    }

    // Scan each profile for installed versions on startup.
    // This uses PE resource / binary scan — it's instant and doesn't launch the game.
    let mut changed = false;
    for &profile in S2_PROFILES {
        // Skip profiles that already have a cached version
        if let Some(v) = state_guard.settings.profile_versions.get(profile) {
            if !v.is_empty() {
                continue;
            }
        }

        // Never infer a new version from a partially replaced executable.
        let root_folder = state_guard.settings.destination(&state_guard.local_data_dir, profile);
        let candidate = root_folder.join(destination::NESTED);
        if lifecycle::interrupted(&root_folder, &candidate).unwrap_or(true)
            || lifecycle::interrupted(&root_folder, &root_folder).unwrap_or(true) { continue; }

        let app_profile = S2AppProfile {
            beta: profile == "beta",
            root_folder,
            temp_folder: state_guard.temp_folder.clone(),
        };

        // Only attempt detection if the game is actually installed
        if app_profile.exists() {
            if let Ok(Some(version)) = app_profile.detect_installed_version() {
                state_guard.settings.profile_versions.insert(profile.to_string(), version);
                changed = true;
            }
        }
    }

    if changed {
        let _ = state_guard.save_settings_file();
    }

    Ok(())
}

impl Settings {
    fn profile_location(&self, profile: &str) -> Option<&String> {
        self.profile_locations.get(profile).filter(|path| !path.is_empty())
    }

    fn destination(&self, base: &std::path::Path, profile: &str) -> PathBuf {
        self.profile_location(profile).map(PathBuf::from)
            .unwrap_or_else(|| default_profile_folder(base, profile))
    }
}

#[tauri::command]
fn has_profile_location(state: tauri::State<State>, profile: String) -> bool {
    state.0.read().unwrap().settings.profile_location(&profile).is_some()
}

/// Returns the default install folder for a given profile.
/// e.g. %LOCALAPPDATA%/Savage 2 CE, %LOCALAPPDATA%/Savage 2 CE - Beta, etc.
fn default_profile_folder(base: &std::path::Path, profile: &str) -> PathBuf {
    let folder_name = match profile {
        "latest" => "Savage 2 CE",
        "beta" => "Savage 2 CE - Beta",
        "legacy" => "Savage 2 Legacy",
        other => other,
    };
    base.join(folder_name)
}

fn create_app_profile(
    app_name: String,
    state: &tauri::State<State>,
    profile: String
) -> Result<Box<dyn AppProfile + Send>, String> {
    let state_guard = state.0.read().unwrap();

    // Use profile-specific location if set, otherwise use the default per-profile folder
    let root_folder = state_guard.settings.destination(&state_guard.local_data_dir, &profile);

    Ok(match app_name.as_str() {
        "Savage 2" => Box::new(S2AppProfile {
            beta: profile == "beta",
            root_folder,
            temp_folder: state_guard.temp_folder.clone(),
        }),
        _ => Err(format!("Unknown app profile `{}`.", app_name))?
    })
}

// Recheck saved selections when a queued operation actually starts. Older
// settings may overlap, and removable volumes can change between selections.
fn writable_profile(state: &State, app: &str, profile: &str, install: bool) -> Result<S2AppProfile, String> {
    if app != "Savage 2" || is_game_running(profile.to_owned()) {
        return Err("Close the game before changing its files.".into());
    }
    let guard = state.0.read().unwrap();
    let root_folder = destination::validate_saved(&guard.settings, &guard.local_data_dir, profile)?;
    let target = S2AppProfile {
        beta: profile == "beta", root_folder, temp_folder: guard.temp_folder.clone(),
    };
    drop(guard);
    if !install && !target.exists() {
        return Err("Game files are unavailable. Check the drive and install location.".into());
    }
    check_install_folder(&target.root_folder)?;
    let game = PathBuf::from(target.get_install_path()?);
    lifecycle::check_native_writer(&game)?;
    lifecycle::check_stages(&target.temp_folder)?;
    lifecycle::check_stages(&game)?;
    destination::remember(&target.root_folder, profile)?;
    Ok(target)
}

fn profile_recovery(state: &State, profile: &str, app_profile: &dyn AppProfile) -> Result<bool, String> {
    let root = {
        let guard = state.0.read().unwrap();
        guard.settings.destination(&guard.local_data_dir, profile)
    };
    lifecycle::interrupted(&root, std::path::Path::new(&app_profile.get_install_path()?))
}

#[tauri::command]
fn requires_recovery(state: tauri::State<'_, State>, profile: String) -> Result<bool, String> {
    let app = create_app_profile("Savage 2".into(), &state, profile.clone())?;
    profile_recovery(&state, &profile, app.as_ref())
}

#[tauri::command(async)]
async fn download_and_install(
    state: tauri::State<'_, State>,
    app_handle: AppHandle,
    app_name: String,
    profile: String,
    zip_urls: Vec<String>,
    sig_urls: Vec<String>,
    task_id: String,
) -> Result<Option<app_profile::InstalledRelease>, String> {
    let operation = ACTIVITY.begin(Kind::Write, Some(task_id))?;
    let app_profile = writable_profile(&state, &app_name, &profile, true)?;
    let game = PathBuf::from(app_profile.get_install_path()?);
    let recovery = lifecycle::Recovery::begin(&app_profile.root_folder, &game)?;
    let cancel_token = operation.token();
    let installed = app_profile.download_and_install(
        &app_handle,
        zip_urls,
        sig_urls,
        &cancel_token
    ).await?;
    if profile == "legacy" && recovery.was_interrupted {
        // The old Legacy setup checks for an exe despite its known Start Menu
        // exit error. An interrupted install can also leave an old exe; verify
        // the official inventory before declaring recovery complete.
        let platform = if cfg!(target_os = "linux") { "lr1/x86_64" } else { "wb6/i686" };
        let manifest = format!("https://masterserver1.talesofnewerth.com/{platform}/legacy/manifest.json");
        let verified = app_profile.patch_update(&app_handle, manifest, &cancel_token, true).await?;
        if !verified.skipped.is_empty() {
            return Err("Legacy recovery is incomplete. Verify Installation again before playing.".into());
        }
    }
    recovery.completed()?;
    Ok(installed)
}

#[tauri::command(async)]
async fn patch_update(
    state: tauri::State<'_, State>,
    app_handle: AppHandle,
    app_name: String,
    profile: String,
    manifest_url: String,
    force_full_check: Option<bool>,
    task_id: String,
) -> Result<app_profile::PatchResult, String> {
    let operation = ACTIVITY.begin(Kind::Write, Some(task_id))?;
    let app_profile = writable_profile(&state, &app_name, &profile, false)?;
    let game = PathBuf::from(app_profile.get_install_path()?);
    let recovery = lifecycle::Recovery::begin(&app_profile.root_folder, &game)?;
    let cancel_token = operation.token();
    let result = app_profile.patch_update(
        &app_handle,
        manifest_url,
        &cancel_token,
        recovery.was_interrupted || force_full_check.unwrap_or(true),
    ).await?;
    if cancel_token.is_cancelled() { return Err("CANCELLED".into()); }
    if result.skipped.is_empty() { recovery.completed()?; }
    Ok(result)
}

#[tauri::command(async)]
async fn verify_files(
    state: tauri::State<'_, State>,
    app_handle: AppHandle,
    app_name: String,
    profile: String,
    manifest_url: String,
) -> Result<bool, String> {
    let _operation = ACTIVITY.begin(Kind::Verify, None)?;
    let app_profile = create_app_profile(
        app_name,
        &state,
        profile.clone()
    )?;
    if profile_recovery(&state, &profile, app_profile.as_ref())? { return Ok(true); }
    app_profile.verify_files(&app_handle, &manifest_url).await
}

#[tauri::command(async)]
async fn uninstall(
    state: tauri::State<'_, State>,
    app_name: String,
    profile: String,
    manifest_url: String,
    task_id: String,
) -> Result<(), String> {
    let operation = ACTIVITY.begin(Kind::Write, Some(task_id))?;
    operation.protect()?;
    let app_profile = writable_profile(&state, &app_name, &profile, false)?;
    let game = PathBuf::from(app_profile.get_install_path()?);
    let recovery = lifecycle::Recovery::begin(&app_profile.root_folder, &game)?;
    app_profile.uninstall(&manifest_url).await?;
    recovery.completed()?;

    // Clear the cached installed version since the game is now removed
    let mut state_guard = state.0.write().unwrap();
    state_guard.settings.profile_versions.remove(&profile);
    let _ = state_guard.save_settings_file();

    Ok(())
}

#[tauri::command(async)]
fn exists(
    state: tauri::State<State>,
    app_name: String,
    profile: String
) -> Result<bool, String> {
    #[cfg(windows)]
    {
        let guard = state.0.read().unwrap();
        if let Some(saved) = guard.settings.profile_location(&profile) {
            destination::check_drive(std::path::Path::new(saved))?;
        }
    }
    let app_profile = create_app_profile(app_name, &state, profile)?;
    Ok(app_profile.exists())
}

#[tauri::command]
fn is_game_running(profile: String) -> bool {
    let guard = GAME_PROCESSES.lock().unwrap();
    guard.as_ref().map_or(false, |map| map.contains_key(&profile))
}

/// Response from the master-server `f=auth` endpoint.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MsAuthResponse {
    pub cookie: String,
    pub account_id: i32,
}

// ── Credential encryption ───────────────────────────────────────────────
//
// Encrypts / decrypts short strings (passwords) at rest using AES-256-GCM.
// The key is derived from a stable machine identifier so the encrypted blob
// is tied to this device.

mod credential_crypto {
    use aes_gcm::{
        aead::{Aead, KeyInit},
        Aes256Gcm, Nonce,
    };
    use sha2::{Sha256, Digest};

    const APP_SALT: &[u8] = b"savage2-launcher-credential-key";

    /// Derive a 256-bit key from the machine ID + salt.
    fn derive_key() -> [u8; 32] {
        let machine_id = machine_uid::get().unwrap_or_else(|_| "fallback-id".to_string());
        let mut hasher = Sha256::new();
        hasher.update(APP_SALT);
        hasher.update(machine_id.as_bytes());
        hasher.finalize().into()
    }

    /// Encrypt a plaintext string.  Returns a hex-encoded `nonce:ciphertext`.
    pub fn encrypt(plaintext: &str) -> Result<String, String> {
        let key = derive_key();
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| format!("Cipher init error: {e}"))?;

        let mut nonce_bytes = [0u8; 12];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let ciphertext = cipher
            .encrypt(nonce, plaintext.as_bytes())
            .map_err(|e| format!("Encryption error: {e}"))?;

        Ok(format!("{}:{}", hex::encode(nonce_bytes), hex::encode(ciphertext)))
    }

    /// Decrypt a hex-encoded `nonce:ciphertext` back to the original string.
    pub fn decrypt(encrypted: &str) -> Result<String, String> {
        let (nonce_hex, ct_hex) = encrypted
            .split_once(':')
            .ok_or("Invalid encrypted format")?;

        let nonce_bytes = hex::decode(nonce_hex)
            .map_err(|e| format!("Nonce decode error: {e}"))?;
        let ciphertext = hex::decode(ct_hex)
            .map_err(|e| format!("Ciphertext decode error: {e}"))?;

        let key = derive_key();
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| format!("Cipher init error: {e}"))?;
        let nonce = Nonce::from_slice(&nonce_bytes);

        let plaintext = cipher
            .decrypt(nonce, ciphertext.as_ref())
            .map_err(|_| "Decryption failed — credentials may have been stored on a different device".to_string())?;

        String::from_utf8(plaintext)
            .map_err(|e| format!("UTF-8 decode error: {e}"))
    }
}

/// Encrypt a string for secure storage on disk.
#[tauri::command]
fn encrypt_string(plaintext: String) -> Result<String, String> {
    credential_crypto::encrypt(&plaintext)
}

/// Decrypt back from the encrypted blob.
#[tauri::command]
fn decrypt_string(encrypted: String) -> Result<String, String> {
    credential_crypto::decrypt(&encrypted)
}

/// Authenticate with the game master server.
///
/// Sends `f=auth` with the user's **username** and password. The master server
/// returns a PHP-serialised response containing a session cookie and account ID
/// that the game client needs when connecting to a game server.
#[tauri::command(async)]
async fn ms_authenticate(username: String, password: String) -> Result<MsAuthResponse, String> {
    use phpserz::{PhpParser, PhpToken};

    // The password may arrive encrypted from the frontend — try to decrypt.
    let password = credential_crypto::decrypt(&password).unwrap_or(password);

    const MS_AUTH_URL: &str =
        "https://masterserver1.talesofnewerth.com/irc_updater/irc_requester.php";

    let client = reqwest::Client::new();
    let resp = client
        .post(MS_AUTH_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!(
            "f=auth&email={}&password={}",
            urlencoding::encode(&username),
            urlencoding::encode(&password),
        ))
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Master server auth request failed: {e}"))?;

    let body = resp
        .bytes()
        .await
        .map_err(|e| format!("Failed to read MS auth response: {e}"))?;

    // Parse the PHP-serialized response
    let mut parser = PhpParser::new(&body);
    let top = parser
        .read_token()
        .map_err(|e| format!("PHP parse error: {e}"))?;

    let num_fields = match top {
        PhpToken::Array { elements } => elements,
        _ => return Err("Unexpected response format from master server".into()),
    };

    let mut fields: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for _ in 0..num_fields {
        let k = parser.read_token().map_err(|e| format!("PHP parse error: {e}"))?;
        let v = parser.read_token().map_err(|e| format!("PHP parse error: {e}"))?;

        let key = match &k {
            PhpToken::String(s) => String::from_utf8_lossy(s.as_bytes()).to_string(),
            PhpToken::Integer(i) => i.to_string(),
            _ => continue,
        };
        let val = match &v {
            PhpToken::String(s) => String::from_utf8_lossy(s.as_bytes()).to_string(),
            PhpToken::Integer(i) => i.to_string(),
            PhpToken::Array { .. } => {
                // Skip nested arrays (buddy_list, player_stats, etc.)
                // We need to consume all tokens in the nested array
                fn skip_array(parser: &mut PhpParser, elements: u32) {
                    for _ in 0..elements {
                        if let Ok(ak) = parser.read_token() {
                            if let Ok(av) = parser.read_token() {
                                if let PhpToken::Array { elements: inner } = av {
                                    skip_array(parser, inner);
                                    let _ = parser.next_token(); // End token
                                }
                            }
                            let _ = ak; // suppress warning
                        }
                    }
                }
                if let PhpToken::Array { elements: n } = v {
                    skip_array(&mut parser, n);
                    let _ = parser.next_token(); // End token
                }
                continue;
            }
            _ => continue,
        };
        fields.insert(key, val);
    }

    // Check for error response
    if let Some(error) = fields.get("error") {
        return Err(error.clone());
    }

    let cookie = fields
        .get("cookie")
        .ok_or("Master server response missing cookie")?
        .clone();
    let account_id: i32 = fields
        .get("account_id")
        .ok_or("Master server response missing account_id")?
        .parse()
        .map_err(|_| "Invalid account_id in MS response")?;

    Ok(MsAuthResponse { cookie, account_id })
}

#[tauri::command(async)]
fn launch(
    state: tauri::State<'_, State>,
    app_handle: AppHandle,
    app_name: String,
    profile: String,
    connect_address: Option<String>,
    ms_username: Option<String>,
    ms_password: Option<String>,
    replay_filename: Option<String>,
) -> Result<(), String> {
    let _operation = ACTIVITY.begin(Kind::Launch, None)?;
    // Check if THIS profile is already running (other profiles are allowed)
    {
        let guard = GAME_PROCESSES.lock().unwrap();
        if guard.as_ref().map_or(false, |map| map.contains_key(&profile)) {
            return Err("This client is already running.".to_string());
        }
    }

    let app_profile = create_app_profile(
        app_name,
        &state,
        profile.clone()
    )?;

    {
        let guard = state.0.read().unwrap();
        destination::validate_saved(&guard.settings, &guard.local_data_dir, &profile)?;
        lifecycle::check_stages(&guard.temp_folder)?;
    }
    let game = PathBuf::from(app_profile.get_install_path()?);
    lifecycle::check_native_writer(&game)?;
    lifecycle::check_stages(&game)?;
    if profile_recovery(&state, &profile, app_profile.as_ref())? {
        return Err(lifecycle::REPAIR.into());
    }
    let replay_path = replay_filename
        .as_deref()
        .map(replays::resolve_replay_launch_path)
        .transpose()?;

    let on_exit = {
        let app = app_handle.clone();
        let profile = profile.clone();
        Box::new(move || {
            {
                let mut guard = GAME_PROCESSES.lock().unwrap();
                if let Some(map) = guard.as_mut() {
                    map.remove(&profile);
                }
            }
            let _ = app.emit_all("game-exited", &profile);
        })
    };

    let launch_options = app_profile::LaunchOptions {
        connect_address,
        ms_username,
        ms_password: ms_password.map(|enc| {
            credential_crypto::decrypt(&enc).unwrap_or(enc)
        }),
        replay_path,
    };

    match app_profile.launch(profile.clone(), on_exit, launch_options) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Clean up in case launch() partially stored a process
            let mut guard = GAME_PROCESSES.lock().unwrap();
            if let Some(map) = guard.as_mut() {
                map.remove(&profile);
            }
            Err(e)
        }
    }
}

/// Kill the running game process for a specific profile.
#[tauri::command]
fn stop_game(profile: String) -> Result<(), String> {
    let mut guard = GAME_PROCESSES.lock().unwrap();
    let process = guard.as_mut().and_then(|map| map.remove(&profile));
    match process {
        Some(GameProcess::Child(pid)) => {
            // Kill the process tree. On Windows taskkill /T /F kills children too.
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .creation_flags(0x08000000) // CREATE_NO_WINDOW
                    .output();
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .output();
            }
            // on_exit callback in the watcher thread will fire once the process dies
            Ok(())
        }
        #[cfg(target_os = "windows")]
        Some(GameProcess::Elevated(h)) => {
            #[link(name = "kernel32")]
            extern "system" {
                fn TerminateProcess(hProcess: isize, uExitCode: u32) -> i32;
            }
            unsafe { TerminateProcess(h as isize, 1); }
            // on_exit callback in the watcher thread will fire once WaitForSingleObject returns
            Ok(())
        }
        None => {
            Err("No game process to stop.".to_string())
        }
    }
}

#[tauri::command(async)]
fn reveal_folder(
    state: tauri::State<'_, State>,
    app_name: String,
    profile: String
) -> Result<(), String> {
    let app_profile = create_app_profile(
        app_name,
        &state,
        profile
    )?;

    app_profile.reveal_folder()
}

#[tauri::command(async)]
fn get_beta_snapshot(state: tauri::State<'_, State>) -> Result<Option<String>, String> {
    let path = create_app_profile("Savage 2".into(), &state, "beta".into())?.get_install_path()?;
    Ok(app_profile::beta::receipt(std::path::Path::new(&path))
        .and_then(|r| r["snapshot"].as_str().map(str::to_owned)))
}

#[tauri::command(async)]
fn get_installed_version(
    state: tauri::State<'_, State>,
    _app_name: String,
    profile: String
) -> Result<Option<String>, String> {
    let app_profile = create_app_profile("Savage 2".into(), &state, profile.clone())?;
    if profile_recovery(&state, &profile, app_profile.as_ref())? { return Ok(None); }
    if profile == "beta" {
        let path = app_profile.get_install_path()?;
        if let Some(record) = app_profile::beta::receipt(std::path::Path::new(&path)) {
            if let Some(version) = record["version"].as_str() { return Ok(Some(version.to_owned())); }
        }
    }
    let state_guard = state.0.read().unwrap();
    Ok(state_guard.settings.profile_versions
        .get(&profile)
        .filter(|v| !v.is_empty())
        .cloned())
}

#[tauri::command(async)]
fn get_install_path(
    state: tauri::State<'_, State>,
    app_name: String,
    profile: String
) -> Result<String, String> {
    let app_profile = create_app_profile(
        app_name,
        &state,
        profile
    )?;

    app_profile.get_install_path()
}

#[tauri::command(async)]
fn read_local_changelog(
    state: tauri::State<'_, State>,
    app_name: String,
    profile: String,
) -> Result<Option<String>, String> {
    let app_profile = create_app_profile(app_name, &state, profile)?;
    let install_path = app_profile.get_install_path()?;
    let changelog_path = std::path::Path::new(&install_path).join("change_log.txt");
    match std::fs::read_to_string(&changelog_path) {
        Ok(text) if !text.trim().is_empty() => Ok(Some(text)),
        _ => Ok(None),
    }
}

#[tauri::command(async)]
fn detect_installed_version(
    state: tauri::State<'_, State>,
    app_name: String,
    profile: String
) -> Result<Option<String>, String> {
    let app_profile = create_app_profile(app_name.clone(), &state, profile.clone())?;
    if profile_recovery(&state, &profile, app_profile.as_ref())? { return Ok(None); }
    if profile == "beta" {
        let path = app_profile.get_install_path()?;
        if let Some(record) = app_profile::beta::receipt(std::path::Path::new(&path)) {
            if let Some(version) = record["version"].as_str() { return Ok(Some(version.to_owned())); }
        }
    }
    // This command explicitly re-detects when switching folders.
    let original = state.0.read().unwrap().settings.profile_location(&profile).cloned();

    let app_profile = create_app_profile(
        app_name,
        &state,
        profile.clone()
    )?;

    let detected = app_profile.detect_installed_version()?;

    // Cache the detected version in settings
    if let Some(ref version) = detected {
        let mut state_guard = state.0.write().unwrap();
        if state_guard.settings.profile_location(&profile) != original.as_ref() {
            return Ok(None);
        }
        state_guard.settings.profile_versions.insert(profile, version.clone());
        let _ = state_guard.save_settings_file();
    }

    Ok(detected)
}

#[tauri::command(async)]
fn save_installed_version(
    state: tauri::State<'_, State>,
    _app_name: String,
    profile: String,
    version: String
) -> Result<(), String> {
    let app_profile = create_app_profile("Savage 2".into(), &state, profile.clone())?;
    if profile_recovery(&state, &profile, app_profile.as_ref())? {
        return Err(lifecycle::REPAIR.into());
    }
    let mut state_guard = state.0.write().unwrap();
    state_guard.settings.profile_versions.insert(profile, version);
    state_guard.save_settings_file()?;
    Ok(())
}

#[tauri::command(async)]
async fn fetch_remote_version(
    version_url: String
) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get(&version_url)
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .header(reqwest::header::PRAGMA, "no-cache")
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|e| format!("Failed to fetch remote version from `{}`.\n{:?}", &version_url, e))?;

    let text = response
        .text()
        .await
        .map_err(|e| format!("Failed to read remote version response.\n{:?}", e))?;
    release_version::parse_remote_version(&text)
}

/// Sends a HEAD request to the given URL and returns the Last-Modified header value.
#[tauri::command(async)]
async fn fetch_last_modified(
    url: String
) -> Result<Option<String>, String> {
    let client = reqwest::Client::new();
    let response = client
        .head(&url)
        .send()
        .await
        .map_err(|e| format!("Failed to send HEAD request to `{}`.\n{:?}", &url, e))?;

    let last_modified = response
        .headers()
        .get("last-modified")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    Ok(last_modified)
}

#[tauri::command]
fn get_os() -> String {
    std::env::consts::OS.to_string()
}

#[tauri::command(async)]
fn resolve_install_folder(state: tauri::State<State>, profile: String, path: String) -> Result<String, String> {
    let guard = state.0.read().unwrap();
    let resolved = destination::resolve(&guard.settings, &guard.local_data_dir, &profile, path.as_ref())?;
    Ok(resolved.to_string_lossy().into_owned())
}

#[tauri::command]
fn get_profile_location(state: tauri::State<'_, State>, profile: String) -> Result<String, String> {
    let state_guard = state.0.read().unwrap();
    Ok(state_guard.settings.destination(&state_guard.local_data_dir, &profile)
        .to_string_lossy().into_owned())
}

#[tauri::command(async)]
async fn set_profile_location(
    state: tauri::State<'_, State>,
    profile: String,
    path: String,
) -> Result<(), String> {
    let _operation = ACTIVITY.begin(Kind::Settings, None)?;
    let mut guard = state.0.write().unwrap();
    let target = destination::resolve(&guard.settings, &guard.local_data_dir, &profile, path.as_ref())?;
    if target != std::path::Path::new(&path) {
        return Err(format!("Folder contents changed. Select {} to continue.", target.display()));
    }
    check_install_folder(&target)?;
    save_profile_location(&mut guard, profile, target.to_string_lossy().into_owned())
}

fn save_profile_location(state_guard: &mut InnerState, profile: String, path: String) -> Result<(), String> {
    let previous = state_guard.settings.clone();
    if previous.profile_locations.get(&profile) != Some(&path) {
        state_guard.settings.profile_versions.remove(&profile);
    }
    state_guard.settings.profile_locations.insert(profile, path);
    state_guard.settings.initialized = true;
    if let Err(error) = state_guard.save_settings_file() {
        state_guard.settings = previous;
        return Err(error);
    }
    Ok(())
}

fn check_install_folder(target: &std::path::Path) -> Result<(), String> {
    use std::io::Write;
    destination::check_shape(target)?;
    if target.parent().is_none() {
        return Err("Choose a game folder inside the drive, such as D:\\Games\\Savage 2.".into());
    }
    // A folder picker can return Local AppData itself. It contains the
    // launcher and other applications, so require a dedicated child folder.
    #[cfg(windows)]
    if let Some(base) = BaseDirs::new() {
        if let (Ok(selected), Ok(local)) = (target.canonicalize(), base.data_local_dir().canonicalize()) {
            if local.starts_with(&selected) {
                return Err("Choose a dedicated game folder inside Local AppData, such as Savage 2 CE - Beta.".into());
            }
        }
    }
    fs::create_dir_all(target)
        .and_then(|_| tempfile::NamedTempFile::new_in(target))
        .and_then(|mut probe| probe.write_all(b"probe"))
        .map_err(|e| format!(
            "Cannot write to {}. Check that the drive is connected and writable, or choose another folder.\n{e}",
            target.display()
        ))
}

#[cfg(test)]
mod install_folder_tests {
    use super::*;

    #[test]
    fn legacy_global_choice_requires_confirmation_and_profile_changes_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = InnerState {
            local_data_dir: dir.path().join("local"),
            launcher_folder: dir.path().to_owned(),
            s2_folder: PathBuf::new(), temp_folder: PathBuf::new(),
            settings: serde_json::from_str(r#"{"initialized":true,"download_location":"Z:/old"}"#).unwrap(),
        };
        assert!(state.settings.profile_location("beta").is_none());
        let external = dir.path().join("Games é").to_string_lossy().into_owned();
        for profile in ["latest", "beta", "legacy"] {
            state.settings.profile_versions.insert(profile.into(), "old".into());
        }
        save_profile_location(&mut state, "beta".into(), external.clone()).unwrap();
        let saved = dir.path().join("settings.json");
        let reload = || serde_json::from_slice::<Settings>(&fs::read(&saved).unwrap()).unwrap();
        let settings = reload();
        assert_eq!(settings.destination(&state.local_data_dir, "beta"), PathBuf::from(&external));
        assert!(!settings.profile_versions.contains_key("beta"));
        for profile in ["latest", "legacy"] {
            assert_eq!(settings.destination(&state.local_data_dir, profile),
                       default_profile_folder(&state.local_data_dir, profile));
            assert_eq!(settings.profile_versions[profile], "old");
        }
        save_profile_location(&mut state, "latest".into(), "D:/Games/CE".into()).unwrap();
        assert_eq!(reload().profile_locations["latest"], "D:/Games/CE");
        state.launcher_folder = saved.clone(); // a file cannot contain a temporary settings file
        assert!(save_profile_location(&mut state, "beta".into(), "bad".into()).is_err());
        assert_eq!(state.settings.profile_locations["beta"], external);
        assert_eq!(reload().profile_locations["beta"], external);
    }

    #[test]
    fn validates_destination_without_overwriting_user_files() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Games é").join("Savage 2");
        check_install_folder(&target).unwrap();
        let sentinel = target.join(".s2_write_test");
        fs::write(&sentinel, b"user").unwrap();
        check_install_folder(&target).unwrap();
        assert_eq!(fs::read(&sentinel).unwrap(), b"user");
        assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
        assert!(check_install_folder(&sentinel.join("bad")).is_err());
        assert!(check_install_folder(target.ancestors().last().unwrap()).is_err());
        assert!(check_install_folder(std::path::Path::new("relative")).is_err());
        #[cfg(windows)]
        assert!(check_install_folder(BaseDirs::new().unwrap().data_local_dir()).is_err());
    }
}

#[tauri::command]
fn cancel_task(task_id: String) -> Result<(), String> {
    ACTIVITY.cancel_task(&task_id);
    Ok(())
}

#[tauri::command]
fn set_tray_notifications_label(app: AppHandle, enabled: bool) {
    NOTIFICATIONS_ENABLED.store(enabled, Ordering::SeqCst);
    let _ = app.tray_handle().set_menu(build_tray_menu());
}

// Use Tauri's signed updater directly. The JavaScript check protocol arms a
// once_global installer callback for each successful poll, so a failed
// install consumes it and multiple polls can accumulate native installers.
// The same native operation lease also covers launcher self-installation.

#[tauri::command]
async fn check_launcher_update(app: AppHandle) -> Result<Option<String>, String> {
    let updater = app.updater().skip_events()
        .timeout(std::time::Duration::from_secs(20))
        .header("Cache-Control", "no-cache").map_err(|e| e.to_string())?
        .header("Pragma", "no-cache").map_err(|e| e.to_string())?;
    match updater.check().await {
        Ok(update) if update.is_update_available() => Ok(Some(update.latest_version().into())),
        Ok(_) | Err(tauri::updater::Error::UpToDate) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

#[tauri::command]
async fn install_launcher_update(app: AppHandle, state: tauri::State<'_, State>) -> Result<(), String> {
    let _operation = ACTIVITY.begin(Kind::LauncherUpdate, None)
        .map_err(|_| "Finish or cancel the current download before updating the launcher.")?;
    {
        let guard = state.0.read().unwrap();
        lifecycle::check_stages(&guard.temp_folder)?;
        // A restarted GUI must not self-update over an installer/helper that
        // outlived its previous launcher. Ordinary playing games are allowed.
        for &profile in S2_PROFILES {
            let root = guard.settings.destination(&guard.local_data_dir, profile);
            for folder in [&root, &root.join(destination::NESTED)] {
                lifecycle::check_helper_writer(folder)?;
                lifecycle::check_stages(folder)?;
            }
        }
    }
    let update = app.updater().skip_events()
        .timeout(std::time::Duration::from_secs(300))
        .header("Cache-Control", "no-cache").map_err(|e| e.to_string())?
        .header("Pragma", "no-cache").map_err(|e| e.to_string())?
        .check().await.map_err(|e| e.to_string())?;
    if !update.is_update_available() {
        return Err("Launcher is already up to date.".into());
    }
    update.download_and_install().await.map_err(|e| e.to_string())?;
    // Do not release the interlock before a separate frontend relaunch IPC.
    #[cfg(not(windows))]
    app.restart();
    Ok(())
}

fn request_quit(app: &AppHandle) {
    if let Ok(_exit) = ACTIVITY.begin(Kind::Exit, None) {
        app.exit(0);
        return;
    }
    let Some(active) = ACTIVITY.current() else { return; };
    let Some(window) = app.get_window("main") else { return; };
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
    if !active.can_pause() {
        tauri::api::dialog::message(Some(&window), "Launcher is working",
            "Setup or another protected operation is running. Keep the launcher open until it finishes. Closing the window hides it in the tray.");
        return;
    }
    let confirmation = std::sync::Arc::downgrade(&active);
    drop(active);
    let app = app.clone();
    tauri::api::dialog::confirm(Some(&window), "Pause download and quit?",
        "Quit once the download has stopped safely? Verified game files are kept. Incomplete setup downloads and queued tasks may need to restart. Choose Update or Install again when you reopen the launcher.",
        move |confirmed| {
            if !confirmed { return; }
            if !ACTIVITY.pause_and_quit(&confirmation) {
                if let Ok(_exit) = ACTIVITY.begin(Kind::Exit, None) { app.exit(0); }
                if let Some(window) = app.get_window("main") {
                    tauri::api::dialog::message(Some(&window), "Launcher activity changed",
                        "The current task changed while confirming Quit. Please check the download and try again.");
                }
                return;
            }
            tauri::async_runtime::spawn(async move {
                for _ in 0..300 {
                    if let Ok(_exit) = ACTIVITY.begin(Kind::Exit, None) {
                        app.exit(0);
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                ACTIVITY.abort_quit();
                if let Some(window) = app.get_window("main") {
                    tauri::api::dialog::message(Some(&window), "Still stopping",
                        "The launcher could not stop safely yet. Keep it open and try Quit again after the current operation finishes.");
                }
            });
        });
}

/// Enable or disable a tray "Play" submenu item for a given profile.
#[tauri::command]
fn set_tray_play_enabled(app: AppHandle, profile: String, enabled: bool) {
    let item_id = match profile.as_str() {
        "latest" | "stable" => "play_stable",
        "beta" | "nightly" => "play_nightly",
        "legacy" => "play_legacy",
        _ => return,
    };
    let _ = app.tray_handle().get_item(item_id).set_enabled(enabled);
}

#[tauri::command]
fn show_notification(app: AppHandle, title: String, body: String) {
    #[cfg(target_os = "windows")]
    {
        use tauri_winrt_notification::Toast;
        let handle = app.clone();
        // Spawn so we don't block the command handler
        std::thread::spawn(move || {
            let _ = Toast::new("net.savage2.launcher")
                .title(&title)
                .text1(&body)
                .on_activated(move |_action| {
                    if let Some(window) = handle.get_window("main") {
                        let _ = window.show();
                        let _ = window.unminimize();
                        let _ = window.set_focus();
                    }
                    Ok(())
                })
                .show();
        });
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = tauri::api::notification::Notification::new(&app.config().tauri.bundle.identifier)
            .title(&title)
            .body(&body)
            .show();
    }
}

/// Build the system tray menu with translated labels.
fn build_tray_menu() -> SystemTrayMenu {
    let show = CustomMenuItem::new("show", t!("tray.open").to_string());
    let notifications = CustomMenuItem::new("notifications", t!("tray.notifications").to_string());
    let notifications = if NOTIFICATIONS_ENABLED.load(Ordering::SeqCst) {
        notifications.selected()
    } else {
        notifications
    };

    let quit = CustomMenuItem::new("quit", t!("tray.quit").to_string());

    let play_ce = CustomMenuItem::new("play_stable", t!("tray.community_edition").to_string()).disabled();
    let play_beta = CustomMenuItem::new("play_nightly", t!("tray.beta_test_client").to_string()).disabled();
    let play_legacy = CustomMenuItem::new("play_legacy", t!("tray.legacy_client").to_string()).disabled();
    let play_menu = SystemTrayMenu::new()
        .add_item(play_ce)
        .add_item(play_beta)
        .add_item(play_legacy);
    let play_submenu = SystemTraySubmenu::new(t!("tray.play").to_string(), play_menu);

    // Language submenu — each item uses "lang_<code>" as its ID.
    // The currently active locale gets a checkmark.
    let current_locale = rust_i18n::locale().to_string();
    let languages = [
        ("en", "English"),
        ("es", "Español"),
        ("de", "Deutsch"),
        ("fr", "Français"),
        ("pt", "Português"),
        ("ru", "Русский"),
    ];
    let mut lang_menu = SystemTrayMenu::new();
    for (code, label) in languages {
        let item = CustomMenuItem::new(format!("lang_{code}"), label);
        let item = if current_locale == code { item.selected() } else { item };
        lang_menu = lang_menu.add_item(item);
    }
    let lang_submenu = SystemTraySubmenu::new(t!("tray.language").to_string(), lang_menu);

    // Settings submenu containing Language + Notifications
    let settings_menu = SystemTrayMenu::new()
        .add_submenu(lang_submenu)
        .add_item(notifications);
    let settings_submenu = SystemTraySubmenu::new(t!("tray.settings").to_string(), settings_menu);

    SystemTrayMenu::new()
        .add_item(show)
        .add_submenu(play_submenu)
        .add_native_item(SystemTrayMenuItem::Separator)
        .add_submenu(settings_submenu)
        .add_native_item(SystemTrayMenuItem::Separator)
        .add_item(quit)
}

/// Update the backend locale and refresh the tray menu labels.
#[tauri::command]
fn set_locale(app: AppHandle, locale: String) {
    rust_i18n::set_locale(&locale);
    let _ = app.tray_handle().set_menu(build_tray_menu());
}

/// Hidden-install mode: launched as an elevated child process by `run_elevated_and_wait`.
///
/// Creates an invisible Windows desktop, runs the given installer on it (so that ALL
/// windows — including VC Redist, DirectX, and NSIS progress dialogs — are invisible to
/// the user), waits for the installer to complete, and exits with its exit code.
///
/// Usage: `<self_exe> --hidden-install "<installer_path>" "<installer_args>"`
#[cfg(target_os = "windows")]
fn hidden_install_main(installer_path: &str, installer_args: &str) -> i32 {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::mem;
    use std::ptr;

    // ── Win32 type declarations ──────────────────────────────────────

    #[repr(C)]
    #[allow(non_snake_case)]
    struct STARTUPINFOW {
        cb: u32,
        lpReserved: *mut u16,
        lpDesktop: *mut u16,
        lpTitle: *mut u16,
        dwX: u32,
        dwY: u32,
        dwXSize: u32,
        dwYSize: u32,
        dwXCountChars: u32,
        dwYCountChars: u32,
        dwFillAttribute: u32,
        dwFlags: u32,
        wShowWindow: u16,
        cbReserved2: u16,
        lpReserved2: *mut u8,
        hStdInput: isize,
        hStdOutput: isize,
        hStdError: isize,
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    struct PROCESS_INFORMATION {
        hProcess: isize,
        hThread: isize,
        dwProcessId: u32,
        dwThreadId: u32,
    }

    // ── Win32 function imports ───────────────────────────────────────

    #[link(name = "user32")]
    extern "system" {
        fn CreateDesktopW(
            lpszDesktop: *const u16,
            lpszDevice: *const u16,
            pDevmode: *const u8,
            dwFlags: u32,
            dwDesiredAccess: u32,
            lpsa: *const u8,
        ) -> isize;
        fn CloseDesktop(hDesktop: isize) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateProcessW(
            lpApplicationName: *const u16,
            lpCommandLine: *mut u16,
            lpProcessAttributes: *const u8,
            lpThreadAttributes: *const u8,
            bInheritHandles: i32,
            dwCreationFlags: u32,
            lpEnvironment: *const u8,
            lpCurrentDirectory: *const u16,
            lpStartupInfo: *const STARTUPINFOW,
            lpProcessInformation: *mut PROCESS_INFORMATION,
        ) -> i32;
        fn WaitForSingleObject(hHandle: isize, dwMilliseconds: u32) -> u32;
        fn GetExitCodeProcess(hProcess: isize, lpExitCode: *mut u32) -> i32;
        fn CloseHandle(hObject: isize) -> i32;
    }

    const STARTF_USESHOWWINDOW: u32 = 0x00000001;
    const SW_HIDE: u16 = 0;
    const INFINITE: u32 = 0xFFFFFFFF;
    const GENERIC_ALL: u32 = 0x10000000;

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    unsafe {
        // Create a hidden desktop — all windows created by the installer (and its
        // child processes) will appear here instead of on the user's visible desktop.
        let desktop_name = "S2HiddenInstall";
        let desktop_name_wide = to_wide(desktop_name);

        let desktop = CreateDesktopW(
            desktop_name_wide.as_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            GENERIC_ALL,
            ptr::null(),
        );

        // If desktop creation fails, fall back to running on the default desktop.
        // The installer will still work — windows just won't be hidden.
        let mut desktop_str = if desktop != 0 {
            to_wide(desktop_name)
        } else {
            to_wide("")
        };

        // Build command line: "installer_path" installer_args
        // Note: /D= in NSIS takes everything to end-of-line, so spaces in the
        // install path are handled correctly without quoting.
        let cmd_line = format!("\"{}\" {}", installer_path, installer_args);
        let mut cmd_line_wide = to_wide(&cmd_line);

        let mut si: STARTUPINFOW = mem::zeroed();
        si.cb = mem::size_of::<STARTUPINFOW>() as u32;
        si.dwFlags = STARTF_USESHOWWINDOW;
        si.wShowWindow = SW_HIDE;

        if desktop != 0 {
            si.lpDesktop = desktop_str.as_mut_ptr();
        }

        let mut pi: PROCESS_INFORMATION = mem::zeroed();

        let success = CreateProcessW(
            ptr::null(),
            cmd_line_wide.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            0,
            ptr::null(),
            ptr::null(),
            &si,
            &mut pi,
        );

        if success == 0 {
            if desktop != 0 { CloseDesktop(desktop); }
            return 1;
        }

        WaitForSingleObject(pi.hProcess, INFINITE);

        let mut exit_code: u32 = 0;
        GetExitCodeProcess(pi.hProcess, &mut exit_code);

        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        if desktop != 0 { CloseDesktop(desktop); }

        exit_code as i32
    }
}

fn main() {
    // ── WebKitGTK / AppImage compatibility ───────────────────────────
    //
    // The AppImage bundles Ubuntu 22.04's libwebkit2gtk and WebKit process
    // binaries.  On distros with a different graphics stack (Arch, Fedora,
    // etc.) the bundled WebKitGTK can crash when it tries to create GL
    // contexts through the host's EGL — producing:
    //
    //   "Could not create surfaceless EGL display: EGL_BAD_ALLOC"
    //
    // Two mitigations are applied:
    //
    // 1. WEBKIT_DISABLE_DMABUF_RENDERER=1  — always set on Linux;
    //    prevents the DMA-BUF renderer path.
    //
    // 2. When running from an AppImage, prepend standard system library
    //    paths to LD_LIBRARY_PATH so the HOST's own WebKitGTK, Mesa, and
    //    EGL libraries take precedence over the bundled ones.  The host
    //    libraries are matched to the running kernel and GPU driver, so
    //    GL context creation succeeds.  Native builds are unaffected.
    #[cfg(target_os = "linux")]
    {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");

        if std::env::var("APPIMAGE").is_ok() {
            // Common system library paths across distros:
            //   Arch/Fedora: /usr/lib64, /usr/lib
            //   Debian/Ubuntu: /usr/lib/x86_64-linux-gnu
            const SYS_LIB_DIRS: &str =
                "/usr/lib64:/usr/lib/x86_64-linux-gnu:/usr/lib";

            let ld_path = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
            std::env::set_var(
                "LD_LIBRARY_PATH",
                format!("{}:{}", SYS_LIB_DIRS, ld_path),
            );
        }
    }

    // ── Hidden-install dispatch ──────────────────────────────────────
    // When the launcher is re-launched elevated with "--hidden-install", skip
    // Tauri entirely and just run the installer on a hidden desktop.
    #[cfg(target_os = "windows")]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.len() >= 4 && args[1] == "--hidden-install" {
            std::process::exit(hidden_install_main(&args[2], &args[3]));
        }
    }

    // ── WebView2 crash watchdog: cleanup pass ───────────────────────
    // Must run before the webview is created so a corrupted EBWebView
    // cache/profile from a previous crashed run can be removed in time.
    #[cfg(target_os = "windows")]
    webview2_watchdog::cleanup();

    // ── Set AUMID ────────────────────────────────────────────────────
    // Tell Windows this process belongs to "Savage 2 Launcher" so that
    // toast notifications show the correct app name and icon.
    #[cfg(target_os = "windows")]
    {
        extern "system" {
            fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
        }
        let id: Vec<u16> = "net.savage2.launcher"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe { SetCurrentProcessExplicitAppUserModelID(id.as_ptr()); }
    }

    // ── Detect system locale for initial tray translations ───────────
    {
        let sys_locale = sys_locale::get_locale().unwrap_or_else(|| "en".to_string());
        let lang = sys_locale.split(&['-', '_'][..]).next().unwrap_or("en");
        let supported = rust_i18n::available_locales!();
        if supported.contains(&lang) {
            rust_i18n::set_locale(lang);
        }
    }

    // Build the system tray menu
    let system_tray = SystemTray::new().with_menu(build_tray_menu());

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // Another instance was launched — focus the existing window.
            if let Some(window) = app.get_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_log::Builder::default().build())
        .manage(State(RwLock::new(InnerState {
            local_data_dir: PathBuf::new(),
            s2_folder: PathBuf::new(),
            launcher_folder: PathBuf::new(),
            temp_folder: PathBuf::new(),
            settings: Default::default(),
        })))
        .system_tray(system_tray)
        .on_system_tray_event(|app, event| match event {
            SystemTrayEvent::LeftClick { .. } => {
                if let Some(window) = app.get_window("main") {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
            }
            SystemTrayEvent::MenuItemClick { id, .. } => match id.as_str() {
                "show" => {
                    if let Some(window) = app.get_window("main") {
                        let _ = window.show();
                        let _ = window.unminimize();
                        let _ = window.set_focus();
                    }
                }
                id @ ("play_stable" | "play_nightly" | "play_legacy") => {
                    let profile = match id {
                        "play_stable" => "latest",
                        "play_nightly" => "beta",
                        "play_legacy" => "legacy",
                        _ => unreachable!(),
                    };
                    let _ = app.emit_all("tray-play", profile);
                }
                "notifications" => {
                    let prev = NOTIFICATIONS_ENABLED.load(Ordering::SeqCst);
                    let next = !prev;
                    NOTIFICATIONS_ENABLED.store(next, Ordering::SeqCst);

                    // Rebuild the menu so the checkmark updates
                    let _ = app.tray_handle().set_menu(build_tray_menu());

                    // Sync the frontend store
                    let _ = app.emit_all("notifications-toggled", next);
                }
                id if id.starts_with("lang_") => {
                    let lang_code = &id[5..];
                    rust_i18n::set_locale(lang_code);
                    let _ = app.tray_handle().set_menu(build_tray_menu());
                    // Tell the frontend to switch language too
                    let _ = app.emit_all("tray-language-changed", lang_code);
                }
                "quit" => request_quit(app),
                _ => {}
            },
            _ => {}
        })
        .on_window_event(|event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event.event() {
                // Hide to tray. On Windows, Tauri's updater exits the process
                // itself after handing off to the MSI.
                let _ = event.window().hide();
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            init,
            has_profile_location,

            download_and_install,
            patch_update,
            verify_files,
            uninstall,
            exists,
            is_game_running,
            requires_recovery,
            launch,
            stop_game,
            reveal_folder,
            get_beta_snapshot,
            get_installed_version,
            get_install_path,
            read_local_changelog,
            detect_installed_version,
            save_installed_version,
            fetch_remote_version,
            fetch_last_modified,

            get_os,
            resolve_install_folder,

            get_profile_location,
            set_profile_location,
            cancel_task,
            set_tray_notifications_label,
            set_tray_play_enabled,
            show_notification,
            set_locale,
            check_launcher_update,
            install_launcher_update,
            webview_healthy,

            // Mod management
            mods::get_mods_dir,
            mods::scan_game_mods,
            mods::load_mod_manifest,
            mods::save_mod_manifest,
            mods::download_mod_file,
            mods::extract_mod_package,
            mods::enable_mod,
            mods::disable_mod,
            mods::enable_mod_file,
            mods::disable_mod_file,
            mods::reorder_mod,
            mods::hash_file,
            mods::detect_unknown_mods,
            mods::get_game_folder_path,
            mods::uninstall_mod,
            mods::reveal_mod_folder,
            mods::get_mod_folder_path,
            mods::import_mod_files,
            mods::restore_mod_filenames,
            mods::delete_mod_files,
            mods::enable_map,
            mods::disable_map,
            mods::uninstall_map,
            mods::read_mod_file_content,
            mods::write_mod_file_content,

            // Replay management
            replays::get_local_replay_status,
            replays::download_replay_file,
            replays::delete_local_replay,

            // Server browser
            server_browser::fetch_servers,

            // Master server auth
            ms_authenticate,

            // Credential encryption
            encrypt_string,
            decrypt_string,
        ])
        .setup(|app| {
            let window = app.get_window("main").unwrap();
            let _ = set_shadow(&window, true);

            #[cfg(target_os = "windows")]
            {
                // Arm the WebView2 crash watchdog for this run. The frontend
                // disarms it via `webview_healthy` once it has loaded.
                webview2_watchdog::mark_unhealthy();

                // Log the runtime version to help support correlate crashes.
                match wry::webview::webview_version() {
                    Ok(version) => log::info!("WebView2 runtime version: {version}"),
                    Err(e) => log::warn!("Could not determine WebView2 runtime version: {e}"),
                }
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("Error while building Tauri application.")
        .run(|app, event| {
            if let tauri::RunEvent::ExitRequested { api, .. } = event {
                if ACTIVITY.current().is_some_and(|op| op.kind() != Kind::Exit) {
                    api.prevent_exit();
                    request_quit(app);
                }
            }
        });
}
