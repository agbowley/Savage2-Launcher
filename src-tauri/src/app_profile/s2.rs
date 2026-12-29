use async_trait::async_trait;
use minisign::{PublicKeyBox, SignatureBox};
use regex::Regex;
use sha2::{Sha256, Digest};
use tauri::Manager;
use std::{collections::HashMap, fs::{self, remove_file, File}, io::Read, path::{Path, PathBuf}, process::Command};

use crate::utils::*;
use crate::utils::CancelToken;

use super::*;

/// Content written to game/autoexec.cfg by the launcher.
/// Used to compare on uninstall so we only delete the file if unmodified.
const LAUNCHER_AUTOEXEC: &str = "set upd_checkForUpdates false\n";

#[cfg(target_os = "windows")]
const INSTALL_DECLINED: &str = "Installation was cancelled — administrator permission is required to install.";

/// VC++ Redistributable uses /install /quiet /norestart (NOT /silent)
#[cfg(target_os = "windows")]
const VCREDIST_ARGS: &str = "/install /quiet /norestart";

/// Held while the VC++ runtime is updated before a launch.
#[cfg(target_os = "windows")]
static VCREDIST_UPDATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Major, minor and build of a VC++ runtime.
#[cfg(any(target_os = "windows", test))]
type VcVersion = [u32; 3];

/// `shipped_x64` is None when the game has no x64 installer or its version
/// cannot be read. Any registered runtime is then good enough.
#[cfg(any(target_os = "windows", test))]
fn vcredist_is_current(shipped_x64: Option<VcVersion>, installed_x64: Option<VcVersion>, any_registered: bool) -> bool {
    match shipped_x64 {
        Some(shipped) => installed_x64.map_or(false, |installed| installed >= shipped),
        None => any_registered,
    }
}

/// Parse a file version such as "14.42.34438.0". The last part is not in the registry.
#[cfg(any(target_os = "windows", test))]
fn parse_file_version(version: &str) -> Option<VcVersion> {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().ok());
    Some([parts.next()??, parts.next()??, parts.next()??])
}

/// Parse the `reg query` output of a VC++ runtime key.
#[cfg(any(target_os = "windows", test))]
fn parse_vc_runtime(output: &str) -> Option<VcVersion> {
    let value = |name: &str| output.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        if parts.next()? != name || parts.next()? != "REG_DWORD" { return None; }
        u32::from_str_radix(parts.next()?.strip_prefix("0x")?, 16).ok()
    });
    if value("Installed")? != 1 { return None; }
    Some([value("Major")?, value("Minor")?, value("Bld")?])
}

/// Run Beta NSIS silently and monitor its actual exit. The mapping only
/// drives the launcher UI. Other prereqs preserve their existing hidden desktop.
#[cfg(target_os = "windows")]
fn run_elevated_and_wait(
    exe_path: &str, args: &str,
    mut beta_progress: Option<(&tauri::AppHandle, silent_setup::Monitor<'_>)>,
) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::mem;

    #[repr(C)]
    #[allow(non_snake_case)]
    struct SHELLEXECUTEINFOW {
        cbSize: u32,
        fMask: u32,
        hwnd: isize,
        lpVerb: *const u16,
        lpFile: *const u16,
        lpParameters: *const u16,
        lpDirectory: *const u16,
        nShow: i32,
        hInstApp: isize,
        lpIDList: isize,
        lpClass: *const u16,
        hkeyClass: isize,
        dwHotKey: u32,
        hIcon: isize,
        hProcess: isize,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteExW(pExecInfo: *mut SHELLEXECUTEINFOW) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn WaitForSingleObject(hHandle: isize, dwMilliseconds: u32) -> u32;
        fn CloseHandle(hObject: isize) -> i32;
        fn GetExitCodeProcess(hProcess: isize, lpExitCode: *mut u32) -> i32;
        fn GetLastError() -> u32;
    }

    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x00000040;
    const SEE_MASK_FLAG_NO_UI: u32 = 0x00000400;
    const SW_HIDE: i32 = 0;
    const INFINITE: u32 = 0xFFFFFFFF;

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    let verb = to_wide("runas");
    let (file, params) = if beta_progress.is_some() {
        (to_wide(exe_path), to_wide(args))
    } else {
        let launcher = std::env::current_exe().map_err(|e| e.to_string())?;
        let path = launcher.to_str().ok_or("Invalid launcher path")?;
        // Escape embedded quotes for the wrapper's single argument.
        let escaped = args.replace('"', r#"\""#);
        (to_wide(path), to_wide(&format!(r#"--hidden-install "{exe_path}" "{escaped}""#)))
    };

    unsafe {
        let mut sei: SHELLEXECUTEINFOW = mem::zeroed();
        sei.cbSize = mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
        sei.lpVerb = verb.as_ptr();
        sei.lpFile = file.as_ptr();
        sei.lpParameters = params.as_ptr();
        sei.nShow = SW_HIDE;

        if ShellExecuteExW(&mut sei) == 0 {
            let err = GetLastError();
            if err == 1223 {
                // ERROR_CANCELLED — user clicked "No" on the UAC prompt
                return Err(INSTALL_DECLINED.into());
            }
            return Err(format!(
                "Failed to start setup (Windows error {}).", err
            ));
        }

        if sei.hProcess == 0 {
            return Err("Unable to monitor setup. Close any running setup before retrying.".into());
        }
        {
            let mut exit_code: u32 = 0;
            if let Some((app, _)) = &beta_progress {
                let _ = app.emit_all("progress_info", serde_json::json!({
                    "state": "setup", "setupStep": "running", "current": 0,
                    "total": 0, "canCancel": false,
                }));
            }
            let mut previous = None;
            let mut local = false;
            let wait = if beta_progress.is_some() { 125 } else { INFINITE };
            let completed = loop {
                match WaitForSingleObject(sei.hProcess, wait) {
                    0 => break GetExitCodeProcess(sei.hProcess, &mut exit_code) != 0,
                    258 => {
                        if let Some((app, monitor)) = &mut beta_progress {
                            if let Some(update) = monitor.poll(std::time::Instant::now()) {
                                if previous.as_ref() == Some(&update) { continue; }
                                if local && matches!(update.state, "downloading" | "pending") { continue; }
                                local |= monitor.bridged() && update.state == "installing";
                                let _ = app.emit_all("progress_info", serde_json::json!({
                                    "state": update.state, "current": update.current, "total": update.total,
                                    "canCancel": false, "setupStep": update.step,
                                }));
                                previous = Some(update);
                            }
                        }
                    }
                    _ => break false,
                }
            };
            CloseHandle(sei.hProcess);
            if !completed {
                return Err("Lost contact with setup. Close any running setup before retrying.".into());
            }
            if beta_progress.is_some() && exit_code == 3010 {
                return Err("Setup requests a Windows restart. Restart, then reopen the launcher to verify the installation.".into());
            }
            if beta_progress.is_some() && exit_code != 0 {
                return Err(format!("Beta setup did not finish (code {exit_code}). Retry in the same folder to reuse verified files."));
            }
            // 3010: installed, restart needed. 1638: a newer version is already there.
            if matches!(exit_code, 3010 | 1638) {
                log::info!("Installer finished with code {exit_code}: {exe_path}");
            } else if exit_code != 0 {
                return Err(format!(
                    "Installer exited with error code {}.\nPath: {}\nArgs: {}",
                    exit_code, exe_path, args
                ));
            }
        }
    }

    Ok(())
}

pub struct S2AppProfile {
    pub beta: bool,
    pub root_folder: PathBuf,
    pub temp_folder: PathBuf,
}

impl S2AppProfile {
    /// Returns the game folder (root_folder is the game folder directly).
    fn get_folder(&self) -> PathBuf {
        self.root_folder.clone()
    }

    /// Returns the platform-specific executable name.
    fn exec_name() -> Result<&'static str, String> {
        match std::env::consts::OS {
            "windows" => Ok("savage2.exe"),
            "linux" => Ok("savage2"),
            "macos" => Ok("savage2.app"),
            _ => Err("Unknown platform!".into()),
        }
    }

    /// Find the actual game executable by checking multiple candidate locations.
    /// Priority: 1) directly in root_folder (the game folder),
    ///           2) root_folder/Savage 2 - A Tortured Soul (legacy/NSIS installs)
    fn find_exec(&self) -> Result<PathBuf, String> {
        let exec_name = Self::exec_name()?;

        let candidates = [
            self.root_folder.clone(),
            self.root_folder.join("Savage 2 - A Tortured Soul"),
        ];

        for dir in &candidates {
            let exec_path = if std::env::consts::OS == "macos" {
                dir.join("savage2.app").join("Contents").join("MacOS").join("Savage2")
            } else if std::env::consts::OS == "linux" {
                // Check for both possible Linux binary names
                let p = dir.join("savage2");
                if p.exists() {
                    p
                } else {
                    let p2 = dir.join("savage2.x86_64");
                    if p2.exists() {
                        p2
                    } else {
                        dir.join("savage2")
                    }
                }
            } else {
                dir.join(exec_name)
            };

            if exec_path.is_file() {
                return Ok(exec_path);
            }
        }

        // Return the standard path even though it doesn't exist (for error messages)
        Ok(self.get_folder().join(exec_name))
    }

    /// Find the actual game folder (the directory containing the executable).
    fn find_game_folder(&self) -> PathBuf {
        if let Ok(exec) = self.find_exec() {
            if exec.exists() {
                if let Some(parent) = exec.parent() {
                    if std::env::consts::OS == "macos" {
                        if let Some(app_parent) = parent.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
                            return app_parent.to_path_buf();
                        }
                    }
                    return parent.to_path_buf();
                }
            }
        }
        if !(self.beta && beta::managed_install(&self.root_folder))
            && crate::destination::local_manifest(&self.root_folder).is_none() {
            let nested = self.root_folder.join(crate::destination::NESTED);
            if (self.beta && beta::managed_install(&nested)) || crate::destination::local_manifest(&nested).is_some() {
                return nested;
            }
        }
        self.get_folder()
    }

    fn get_exec(&self) -> Result<PathBuf, String> {
        self.find_exec()
    }

    /// Read the FileVersion from the PE version resource of an executable (Windows only).
    /// Uses the GetFileVersionInfoW / VerQueryValueW Windows APIs.
    #[cfg(target_os = "windows")]
    fn read_pe_version(exe_path: &Path) -> Option<String> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::mem;

        #[link(name = "version")]
        extern "system" {
            fn GetFileVersionInfoSizeW(lptstrFilename: *const u16, lpdwHandle: *mut u32) -> u32;
            fn GetFileVersionInfoW(
                lptstrFilename: *const u16, dwHandle: u32,
                dwLen: u32, lpData: *mut u8,
            ) -> i32;
            fn VerQueryValueW(
                pBlock: *const u8, lpSubBlock: *const u16,
                lplpBuffer: *mut *const u8, puLen: *mut u32,
            ) -> i32;
        }

        #[repr(C)]
        #[allow(non_snake_case)]
        struct VS_FIXEDFILEINFO {
            dwSignature: u32,
            dwStrucVersion: u32,
            dwFileVersionMS: u32,
            dwFileVersionLS: u32,
            dwProductVersionMS: u32,
            dwProductVersionLS: u32,
            dwFileFlagsMask: u32,
            dwFileFlags: u32,
            dwFileOS: u32,
            dwFileType: u32,
            dwFileSubtype: u32,
            dwFileDateMS: u32,
            dwFileDateLS: u32,
        }

        fn to_wide(s: &str) -> Vec<u16> {
            OsStr::new(s).encode_wide().chain(Some(0)).collect()
        }

        let path_wide = to_wide(&exe_path.to_string_lossy());

        unsafe {
            let mut handle: u32 = 0;
            let size = GetFileVersionInfoSizeW(path_wide.as_ptr(), &mut handle);
            if size == 0 {
                return None;
            }

            let mut buffer = vec![0u8; size as usize];
            if GetFileVersionInfoW(path_wide.as_ptr(), handle, size, buffer.as_mut_ptr()) == 0 {
                return None;
            }

            let sub_block = to_wide("\\");
            let mut info_ptr: *const u8 = std::ptr::null();
            let mut info_len: u32 = 0;

            if VerQueryValueW(buffer.as_ptr(), sub_block.as_ptr(), &mut info_ptr, &mut info_len) == 0 {
                return None;
            }

            if info_len < mem::size_of::<VS_FIXEDFILEINFO>() as u32 {
                return None;
            }

            let info = &*(info_ptr as *const VS_FIXEDFILEINFO);

            // Validate the signature (0xFEEF04BD)
            if info.dwSignature != 0xFEEF04BD {
                return None;
            }

            let major = (info.dwFileVersionMS >> 16) & 0xFFFF;
            let minor = info.dwFileVersionMS & 0xFFFF;
            let patch = (info.dwFileVersionLS >> 16) & 0xFFFF;
            let build = info.dwFileVersionLS & 0xFFFF;

            Some(format!("{}.{}.{}.{}", major, minor, patch, build))
        }
    }

    /// Scan the first portion of the game binary for a version string.
    /// Looks for the pattern X.X.X.X near known context like build date markers.
    fn scan_binary_for_version(exe_path: &Path) -> Option<String> {
        let mut file = File::open(exe_path).ok()?;

        // Read up to 8 MB of the binary — the version string is typically in the
        // early portion embedded as a string literal by the compiler.
        let max_read = 8 * 1024 * 1024;
        let file_size = file.metadata().ok()?.len() as usize;
        let read_size = file_size.min(max_read);

        let mut buffer = vec![0u8; read_size];
        file.read_exact(&mut buffer).ok()?;

        // Convert to string lossy for regex scanning.
        // We look for a version pattern near recognizable context strings.
        let content = String::from_utf8_lossy(&buffer);

        // Look for the version pattern near a date-like context that the S2 engine emits,
        // e.g. "[Feb 18 2026][14:30:00][2.2.2.0]" or just "2.2.2.0" near "Savage"
        let re = Regex::new(r"\b(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})\b").ok()?;

        // Collect all matches and prefer ones that look like game versions (not IPs like 127.0.0.1)
        let mut best: Option<String> = None;
        for caps in re.captures_iter(&content) {
            let version = caps[1].to_string();
            let parts: Vec<u32> = version.split('.').filter_map(|p| p.parse().ok()).collect();
            if parts.len() != 4 { continue; }

            // Skip obvious non-versions: 0.0.0.0, 127.0.0.1, 255.255.255.255, etc.
            if parts[0] == 0 || parts[0] == 127 || parts[0] == 255 { continue; }
            if parts.iter().all(|&p| p == 0) { continue; }

            // Prefer versions where the first component is small (1-9) — game version, not IP
            if parts[0] <= 9 {
                best = Some(version);
                // Don't break — the last match in the binary is often the best
                // (string literals come after header data)
            }
        }

        best
    }

    /// The pinned, verified NSIS executable
    /// runs silently. It may report status but does not decide update success.
    async fn run_nsis_installer(
        &self, app: &tauri::AppHandle, installer_path: &Path,
        installer_url: &str, cancel: &CancelToken,
    ) -> Result<(), String> {
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (app, installer_path, installer_url, cancel);
            Err("NSIS installers are only supported on Windows.".into())
        }

        #[cfg(target_os = "windows")]
        {
            let install_dir = self.get_folder();
            let installer = installer_path.to_str().ok_or("Invalid installer path")?.to_owned();
            let expected = if self.beta { Some(beta::installer_snapshot(installer_url)?) } else { None };
            let installer_url = installer_url.to_owned();
            let app = app.clone();
            let cancel = cancel.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let install_destination = install_dir.to_str().ok_or("Invalid install directory path")?
                    .trim_end_matches(['/', '\\']);
                // IPC failure must not turn a successful install into a failure.
                let mapping = if expected.is_some() { silent_setup::Mapping::create().ok() } else { None };
                let args = silent_setup::arguments(install_destination, mapping.as_ref());
                if cancel.is_cancelled() { return Err("CANCELLED".into()); }
                let _ = app.emit_all("progress_info", serde_json::json!({
                    "state": if expected.is_some() { "setup" } else { "installing" },
                    "current": 0, "total": 0, "canCancel": false,
                }));
                if cancel.is_cancelled() { return Err("CANCELLED".into()); }
                let progress = expected.as_ref().map(|_| {
                    let monitor = silent_setup::Monitor::new(&install_dir, mapping.as_ref())
                        .with_manifest(installer_url, cancel.clone());
                    (&app, monitor)
                });
                run_elevated_and_wait(&installer, &args, progress)?;

                if let Some(expected) = expected {
                    let _ = app.emit_all("progress_info", serde_json::json!({
                        "state": "installing", "current": 0, "total": 0,
                        "canCancel": false, "setupStep": "finishing",
                    }));
                    if beta::needs_repair(&install_dir, &expected)
                        || !install_dir.join(Self::exec_name()?).is_file() {
                        return Err("Beta setup did not verify the selected build in this folder. Retry in the same folder.".into());
                    }
                }
                Ok(())
            }).await.map_err(|e| format!("Task join error: {e}"))?
        }
    }

    /// Launch the legacy installer with UAC elevation on the **visible** desktop
    /// so the user can interact with it manually.  Unlike `run_nsis_installer` this
    /// does NOT use the hidden-desktop approach and passes no silent flags.
    ///
    /// The legacy installer always shows a Start Menu error dialog that causes a
    /// non-zero exit code, so we ignore exit codes and instead verify the game was
    /// installed by checking for the executable afterwards.
    #[cfg(target_os = "windows")]
    async fn run_legacy_installer(&self, app: &tauri::AppHandle, installer_path: &Path) -> Result<(), String> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::mem;

        #[repr(C)]
        #[allow(non_snake_case)]
        struct SHELLEXECUTEINFOW {
            cbSize: u32,
            fMask: u32,
            hwnd: isize,
            lpVerb: *const u16,
            lpFile: *const u16,
            lpParameters: *const u16,
            lpDirectory: *const u16,
            nShow: i32,
            hInstApp: isize,
            lpIDList: isize,
            lpClass: *const u16,
            hkeyClass: isize,
            dwHotKey: u32,
            hIcon: isize,
            hProcess: isize,
        }

        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteExW(pExecInfo: *mut SHELLEXECUTEINFOW) -> i32;
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn WaitForSingleObject(hHandle: isize, dwMilliseconds: u32) -> u32;
            fn CloseHandle(hObject: isize) -> i32;
            fn GetLastError() -> u32;
        }

        const SEE_MASK_NOCLOSEPROCESS: u32 = 0x00000040;
        const SW_SHOWNORMAL: i32 = 1;
        const INFINITE: u32 = 0xFFFFFFFF;

        fn to_wide(s: &str) -> Vec<u16> {
            OsStr::new(s).encode_wide().chain(Some(0)).collect()
        }

        let installer_str = installer_path.to_str().ok_or("Invalid installer path")?;

        let _ = app.emit_all(
            "progress_info",
            ProgressPayload {
                state: "installing".to_string(),
                current: 0,
                total: 0,
            },
        );

        let verb = to_wide("runas");
        let file = to_wide(installer_str);

        unsafe {
            let mut sei: SHELLEXECUTEINFOW = mem::zeroed();
            sei.cbSize = mem::size_of::<SHELLEXECUTEINFOW>() as u32;
            sei.fMask = SEE_MASK_NOCLOSEPROCESS;
            sei.lpVerb = verb.as_ptr();
            sei.lpFile = file.as_ptr();
            sei.nShow = SW_SHOWNORMAL;

            if ShellExecuteExW(&mut sei) == 0 {
                let err = GetLastError();
                if err == 1223 {
                    return Err(
                        "Installation was cancelled — administrator permission is required.".into()
                    );
                }
                return Err(format!(
                    "Failed to launch the legacy installer with elevation (Windows error {}).\nPath: {}",
                    err, installer_str
                ));
            }

            if sei.hProcess != 0 {
                WaitForSingleObject(sei.hProcess, INFINITE);
                // We intentionally ignore the exit code — the legacy installer
                // always shows a Start Menu error dialog that causes a non-zero
                // exit, but the game files are installed correctly.
                CloseHandle(sei.hProcess);
            }
        }

        if !self.find_exec()?.is_file() {
            return Err(format!("Legacy setup did not install the game in {}. Choose that same folder in the installer.",
                self.root_folder.display()));
        }

        Ok(())
    }

    async fn run_installer_with_elevation(&self, installer_path: &Path, args: &str) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            let owned_exe = installer_path.to_str().ok_or("Invalid path")?.to_string();
            let owned_args = args.to_string();

            // Offload the blocking WaitForSingleObject to a dedicated thread
            // so we don't starve the async executor during long installs.
            tauri::async_runtime::spawn_blocking(move || {
                run_elevated_and_wait(&owned_exe, &owned_args, None)
            }).await.map_err(|e| format!("Task join error: {:?}", e))??;
        }

        #[cfg(not(target_os = "windows"))]
        {
            let status = Command::new(installer_path)
                .args(args.split_whitespace())
                .status()
                .map_err(|e| format!("Failed to start installer: {}", e))?;

            if !status.success() {
                return Err("Failed to execute installer.".into());
            }
        }

        Ok(())
    }

    /// Query a VC++ runtime key, or None when it is not registered.
    #[cfg(target_os = "windows")]
    fn query_vc_runtime(arch: &str) -> Option<String> {
        use std::os::windows::process::CommandExt;
        Command::new("reg")
            .args(["query", &format!(r"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\{arch}")])
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    }

    /// Version of the x64 runtime installer that comes with the game.
    #[cfg(target_os = "windows")]
    fn shipped_vcredist_x64(&self) -> Option<VcVersion> {
        Self::read_pe_version(&self.find_game_folder().join("VC_redist.x64.exe"))
            .and_then(|v| parse_file_version(&v))
    }

    /// Remember that this runtime version was offered, so a failed or declined
    /// installation does not ask for elevation again at every launch.
    #[cfg(target_os = "windows")]
    fn vcredist_marker(&self, version: VcVersion) -> PathBuf {
        let [major, minor, build] = version;
        self.temp_folder.join(format!("vcredist-x64-{major}.{minor}.{build}.attempted"))
    }

    /// Existing installations get game updates without going through install(),
    /// so bring an outdated x64 runtime up to date before the game starts.
    /// Only an update that is still running stops the launch.
    #[cfg(target_os = "windows")]
    fn update_vcredist_before_launch(&self) -> Result<(), String> {
        let _guard = match VCREDIST_UPDATE.try_lock() {
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err("The Visual C++ runtime is still being installed. Try again in a moment.".into());
            }
            other => other,
        };
        let Some(version) = self.shipped_vcredist_x64() else { return Ok(()) };
        let marker = self.vcredist_marker(version);
        if marker.exists() || self.is_vcredist_installed() { return Ok(()); }

        // Without the marker every launch would ask again.
        if let Err(e) = fs::create_dir_all(&self.temp_folder).and_then(|_| fs::write(&marker, "")) {
            log::warn!("VC++ Redistributable update skipped, cannot write {}: {e}", marker.display());
            return Ok(());
        }
        let installer = self.find_game_folder().join("VC_redist.x64.exe");
        log::info!("Updating VC++ Redistributable to {version:?}...");
        match run_elevated_and_wait(&installer.to_string_lossy(), VCREDIST_ARGS, None) {
            Ok(_) => log::info!("VC++ Redistributable update finished."),
            Err(e) => log::warn!("VC++ Redistributable update failed, launching anyway: {e}"),
        }
        Ok(())
    }

    // ── Patch-update helpers ──────────────────────────────────────────

    /// Compute the SHA-256 hash of a single file and return it as a lowercase hex string.
    pub(super) fn sha256_file(path: &Path) -> Result<String, String> {
        let mut file = File::open(path)
            .map_err(|e| format!("Failed to open `{}` for hashing.\n{:?}", path.display(), e))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf)
                .map_err(|e| format!("Error reading `{}` for hashing.\n{:?}", path.display(), e))?;
            if n == 0 { break; }
            hasher.update(&buf[..n]);
        }
        Ok(format!("{:x}", hasher.finalize()))
    }

    async fn verify_installer(path: &Path, expected: Option<&str>, cancel: &CancelToken) -> Result<(), String> {
        if let Some(expected) = expected {
            let path = path.to_owned();
            let actual = tauri::async_runtime::spawn_blocking(move || Self::sha256_file(&path))
                .await.map_err(|e| e.to_string())??;
            if actual != expected {
                return Err("Beta installer failed SHA-256 verification.".into());
            }
            if cancel.is_cancelled() { return Err("CANCELLED".into()); }
        }
        Ok(())
    }

    /// Stage beside the live file so replacement never needs a cross-drive copy.
    fn stage_patch(target: &Path) -> Result<tempfile::TempPath, String> {
        let parent = target.parent().ok_or("Missing patch destination folder")?;
        fs::create_dir_all(parent)
            .and_then(|_| tempfile::NamedTempFile::new_in(parent))
            .map(|file| file.into_temp_path())
            .map_err(|e| enrich_io_error(&format!("Cannot stage update in {}.", parent.display()), &e))
    }

    fn commit_patch(staged: tempfile::TempPath, target: &Path) -> Result<(), String> {
        staged.persist(target)
            .map_err(|e| enrich_io_error(&format!("Failed to replace {}.", target.display()), &e.error))
    }

    fn save_inventory(folder: &Path, text: &str) -> Result<(), String> {
        let path = inventory::file(folder, "manifest.json")?;
        let staged = Self::stage_patch(&path)?;
        fs::write(&staged, text).map_err(|e| format!("Cannot save inventory in {}: {e}", folder.display()))?;
        Self::commit_patch(staged, &path)
    }

    /// Download a single file via streaming with cumulative progress reporting.
    async fn download_file_with_progress(
        app: &tauri::AppHandle,
        client: &reqwest::Client,
        url: &str,
        output_path: &Path,
        already_downloaded: u64,
        total_size: u64,
        cancel_token: &CancelToken,
    ) -> Result<(), String> {
        use futures_util::StreamExt;

        let _ = app.emit_all("progress_info", ProgressPayload {
            state: "downloading".into(), current: already_downloaded, total: total_size,
        });
        let resp = crate::utils::download_read(Some(cancel_token), client.get(url).send()).await?;

        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            if (400..500).contains(&code) {
                // 4xx = file not found / not accessible on the server
                return Err(format!("FILE_UNAVAILABLE:{}:{}", code, url));
            }
            return Err(format!(
                "Download failed with HTTP {} for `{}`.",
                code, url
            ));
        }

        let mut file = File::create(output_path)
            .map_err(|e| format!("Failed to create `{}`.\n{:?}", output_path.display(), e))?;

        let declared_bytes = resp.content_length();
        let mut stream = resp.bytes_stream();
        let result = async {
            let mut file_downloaded = 0u64;
            let mut last = std::time::Instant::now();
            let report = |bytes| {
                let current = already_downloaded + bytes;
                let _ = app.emit_all("progress_info", ProgressPayload {
                    state: "downloading".into(),
                    current,
                    total: if current <= total_size { total_size } else { 0 },
                });
            };
            while let Some(bytes) = crate::utils::download_read(Some(cancel_token), async {
                stream.next().await.transpose()
            }).await? {
                use std::io::Write;
                file.write_all(&bytes).map_err(|e| format!("Write error. {e}"))?;
                file_downloaded += bytes.len() as u64;
                if last.elapsed() >= std::time::Duration::from_millis(150) {
                    report(file_downloaded);
                    last = std::time::Instant::now();
                }
            }
            if declared_bytes.is_some_and(|len| len != file_downloaded) {
                return Err("The response ended before the file was downloaded.".into());
            }
            report(file_downloaded);
            Ok(())
        }.await;
        drop(file);
        if result.is_err() {
            let _ = std::fs::remove_file(output_path);
        }
        result
    }

    /// Recursively set executable permissions on game binaries and scripts (Unix only).
    #[cfg(unix)]
    fn set_executable_recursive(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_symlink() { continue; }
            if path.is_dir() {
                Self::set_executable_recursive(&path);
                continue;
            }
            let name = path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if name == "savage2" || name == "savage2.x86_64" || name == "s2-update"
                || name == "savage2_update" || name == "savage2_update.bin"
                || name.ends_with(".sh")
                || name.ends_with(".so")
            {
                if let Ok(metadata) = fs::metadata(&path) {
                    let mut perms = metadata.permissions();
                    perms.set_mode(perms.mode() | 0o755);
                    let _ = fs::set_permissions(&path, perms);
                }
            }
        }
    }

    /// Try to load a manifest: fetch from the remote URL first, then fall back
    /// to a local `manifest.json` in the game folder.  Returns `None` only if
    /// both sources are unavailable or unparseable.
    async fn fetch_or_load_manifest(manifest_url: &str, game_folder: &Path) -> Option<Manifest> {
        // A newer release may own different files. Prefer the installed inventory.
        if let Some(manifest) = crate::destination::local_manifest(game_folder) {
            return Some(manifest);
        }
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build().ok()?;
        if let Ok(resp) = client.get(manifest_url).send().await {
            if resp.status().is_success() {
                if let Ok(text) = resp.text().await {
                    if let Ok(manifest) = serde_json::from_str::<Manifest>(&text) {
                        return Some(manifest);
                    }
                }
            }
        }

        None
    }
}

#[async_trait]
impl AppProfile for S2AppProfile {
    async fn download_and_install(
        &self,
        app: &tauri::AppHandle,
        zip_urls: Vec<String>,
        sig_urls: Vec<String>,
        cancel_token: &CancelToken
    ) -> Result<(), String> {
        let zip_url = zip_urls.first().ok_or("Did not get any download URLs.")?;
        let sig_url = sig_urls.first();
        let installer_hash = if self.beta {
            Some(beta::installer_hash(zip_url, cancel_token).await?)
        } else { None };

        let is_exe_installer = zip_url.ends_with(".exe");
        // The CE installer (Savage2CEInstall.exe) is NSIS and supports silent
        // install.  The legacy installer is a different format that requires
        // user interaction (and always shows a Start Menu error dialog).
        let is_legacy_installer = is_exe_installer
            && !zip_url.to_lowercase().contains("savage2ceinstall");

        if is_exe_installer {
            // === EXE Installer Flow (Windows) ===
            // Ensure temp directory exists before downloading
            std::fs::create_dir_all(&self.temp_folder)
                .map_err(|e| format!("Failed to create temp directory.\n{:?}", e))?;

            let installer_filename = if is_legacy_installer { "legacy-setup.exe" } else { "Savage2CEInstall.exe" };
            // Keep elevated payloads in launcher-owned storage, isolated per attempt.
            let staging = tempfile::tempdir_in(&self.temp_folder)
                .map_err(|e| format!("Cannot stage setup in {}: {e}", self.temp_folder.display()))?;
            let installer_path = &staging.path().join(installer_filename);
            download(Some(app), &zip_url, &installer_path, Some(cancel_token)).await?;
            if installer_hash.is_some() {
                let _ = app.emit_all("progress_info", ProgressPayload {
                    state: "verifying".into(), current: 0, total: 0,
                });
            }
            Self::verify_installer(installer_path, installer_hash.as_deref(), cancel_token).await?;

            // Verify the installer file actually exists after download
            // (Windows Defender can quarantine .exe files immediately)
            if !installer_path.exists() {
                return Err(format!(
                    "Installer was downloaded but the file no longer exists at:\n{}\n\
                    This is likely caused by Windows Defender or antivirus software quarantining the file. \
                    Try adding an exclusion for the Savage 2 Launcher folder.",
                    installer_path.display()
                ));
            }

            // Verify the file is a valid PE executable (starts with "MZ")
            {
                let mut header = [0u8; 2];
                let mut f = File::open(&installer_path)
                    .map_err(|e| format!("Failed to open downloaded installer for validation.\n{:?}", e))?;
                use std::io::Read;
                f.read_exact(&mut header)
                    .map_err(|_| format!(
                        "Downloaded installer is too small to be a valid executable ({}). \
                        The file may not exist on the remote server.",
                        installer_path.display()
                    ))?;
                if header != [0x4D, 0x5A] { // "MZ" magic bytes
                    let file_size = installer_path.metadata()
                        .map(|m| m.len())
                        .unwrap_or(0);
                    return Err(format!(
                        "Downloaded file is not a valid Windows executable (size: {} bytes, header: {:02X} {:02X}).\n\
                        The server may have returned an error page instead of the installer.\n\
                        URL: {}",
                        file_size, header[0], header[1], zip_url
                    ));
                }
            }

            if is_legacy_installer {
                // Legacy installer — launch on the visible desktop so the user
                // can interact with it.  Exit code is ignored; we verify the
                // executable exists afterwards inside run_legacy_installer.
                #[cfg(target_os = "windows")]
                self.run_legacy_installer(app, installer_path).await?;

                #[cfg(not(target_os = "windows"))]
                return Err("EXE installers are only supported on Windows.".into());
            } else {
                // CE (NSIS) installer.
                let install_dir = self.get_folder();
                std::fs::create_dir_all(&install_dir)
                    .map_err(|e| format!("Failed to create install directory.\n{:?}", e))?;

                self.run_nsis_installer(app, installer_path, &zip_url, cancel_token).await?;
            }

            // Clean up installer
            let _ = remove_file(installer_path);

            // Ensure runtime dependencies (DirectX, VC++, .NET) are installed.
            // The NSIS installer may have handled these itself, but install()
            // checks before installing so this is safe to call unconditionally.
            if !self.find_exec()?.is_file() {
                return Err(format!("Setup finished without installing the game in {}. Check the drive and retry.", self.root_folder.display()));
            }
            self.install().await?;
        } else {
            // === Zip/Tar.gz Flow (Linux/macOS) ===
            let folder = self.get_folder();

            // Preserve the original file extension so extract() picks the right method
            let archive_ext = if zip_url.ends_with(".tar.gz") || zip_url.ends_with(".tgz") {
                "tar.gz"
            } else {
                "zip"
            };
            let archive_name = format!("update.{}", archive_ext);
            let staging = tempfile::tempdir_in(&folder)
                .map_err(|e| format!("Cannot stage archive in {}: {e}", folder.display()))?;
            let zip_path = &staging.path().join(archive_name);
            download(Some(app), &zip_url, &zip_path, Some(cancel_token)).await?;
            if installer_hash.is_some() {
                let _ = app.emit_all("progress_info", ProgressPayload {
                    state: "verifying".into(), current: 0, total: 0,
                });
            }
            Self::verify_installer(zip_path, installer_hash.as_deref(), cancel_token).await?;

            // Verify (if signature is provided and a public key is configured)
            if let Some(sig_url) = sig_url {
                if PUB_KEY.is_empty() {
                    eprintln!("[download_and_install] Signature URL provided but PUB_KEY is empty — skipping verification.");
                } else {
                    let sig_path = &staging.path().join("update.sig");
                    download(Some(app), &sig_url, &sig_path, Some(cancel_token)).await?;
                    let _ = app.emit_all("progress_info", ProgressPayload {
                        state: "verifying".into(), current: 0, total: 0,
                    });

                    let pk_box = PublicKeyBox::from_string(PUB_KEY)
                        .map_err(|e| format!("Invalid public key configuration.\n{:?}", e))?;
                    let pk = pk_box.into_public_key()
                        .map_err(|e| format!("Failed to parse public key.\n{:?}", e))?;

                    let sig_box = SignatureBox::from_file(sig_path)
                        .map_err(|e| format!("Invalid signature file! Try reinstalling.\n{:?}", e))?;

                    let zip_file = File::open(zip_path)
                        .map_err(|e| format!("Failed to open archive while verifying.\n{:?}", e))?;
                    minisign::verify(&pk, &sig_box, zip_file, true, false, false)
                        .map_err(|_| "Failed to verify downloaded file! Try reinstalling.")?;
                }
            }

            let _ = app.emit_all(
                "progress_info",
                ProgressPayload {
                    state: "installing".to_string(),
                    current: 0,
                    total: 0,
                },
            );

            let archive = zip_path.to_owned();
            tauri::async_runtime::spawn_blocking(move || extract(&archive, &folder))
                .await.map_err(|e| e.to_string())??;

            let _ = remove_file(&zip_path);

            if !self.find_exec()?.is_file() {
                return Err(format!("Setup finished without installing the game in {}. Check the drive and retry.", self.root_folder.display()));
            }
            self.install().await?;
        }

        Ok(())
    }

    fn log_message(&self, message: &str) {
        println!("{}", message);
    }

    async fn patch_update(
        &self,
        app: &tauri::AppHandle,
        manifest_url: String,
        cancel_token: &CancelToken
    ) -> Result<PatchResult, String> {
        let game_folder = self.find_game_folder();
        if !game_folder.exists() {
            return Err("Game is not installed. Use a full install instead.".into());
        }

        if game_folder != self.root_folder { crate::check_install_folder(&game_folder)?; }
        if self.beta {
            beta::snapshot(&manifest_url)?;
            // Linux full Beta tar intentionally has no signed local receipt. Do not enter
            // v1 executable seeding on the stock known-alias package; authenticate it first.
            #[cfg(target_os = "linux")]
            if beta::packaged_linux_candidate(&game_folder) {
                return beta::run_managed_linux(game_folder, &manifest_url, app, cancel_token, true).await;
            }
            if beta::managed_install(&game_folder) && beta::executable(&game_folder).is_file() {
                #[cfg(target_os = "linux")]
                return beta::run_managed_linux(game_folder, &manifest_url, app, cancel_token, false).await;
                #[cfg(not(target_os = "linux"))]
                return beta::run(game_folder, &manifest_url, app, cancel_token, None).await;
            }
        }

        // --- 1. Fetch the remote manifest ---
        let _ = app.emit_all("progress_info", ProgressPayload {
            state: "checking".to_string(),
            current: 0,
            total: 0,
        });

        let client = if self.beta { beta::client()? } else { reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(30)).build().map_err(|e| e.to_string())? };
        let resp = crate::utils::download_read(Some(cancel_token), client.get(&manifest_url).send()).await?;

        if !resp.status().is_success() {
            return Err(format!(
                "Manifest download failed with HTTP {} for `{}`.",
                resp.status().as_u16(), manifest_url
            ));
        }

        let manifest_text = resp.text().await
            .map_err(|e| format!("Failed to read manifest response.\n{:?}", e))?;

        let manifest: Manifest = serde_json::from_str(&manifest_text)
            .map_err(|e| format!("Failed to parse manifest JSON.\n{:?}", e))?;

        if cancel_token.is_cancelled() {
            return Err("CANCELLED".into());
        }

        if self.beta {
            if let Some(entry) = manifest.files.get(beta::HELPER) {
                let bootstrap = beta::bootstrap(app, &game_folder, &manifest_url, entry, &client, cancel_token).await?;
                return beta::run(game_folder, &manifest_url, app, cancel_token, bootstrap).await;
            }
            if beta::managed_install(&game_folder) || beta::executable(&game_folder).exists() {
                return Err("Signed beta updater missing from release.".into());
            }
        }

        // A sealed publication promises that every manifest entry is available.
        let pinned = manifest_url.contains("/releases/");

        // --- 2. Check only manifest files and build a diff ---
        let _ = app.emit_all("progress_info", ProgressPayload {
            state: "checking".to_string(),
            current: 0,
            total: manifest.files.len() as u64,
        });

        // Determine which files need to be downloaded (new or changed)
        // Only hash files listed in the manifest — skip user mods/extras
        let mut to_download: Vec<(String, u64)> = Vec::new();
        let mut total_download_size: u64 = 0;

        for (rel_path, manifest_entry) in &manifest.files {
            let full_path = inventory::file(&game_folder, rel_path)?;
            let needs_download = if full_path.exists() {
                let local_hash = Self::sha256_file(&full_path)?;
                local_hash != manifest_entry.sha256
            } else {
                true
            };
            if needs_download {
                to_download.push((rel_path.clone(), manifest_entry.size));
                total_download_size = total_download_size.checked_add(manifest_entry.size).ok_or("Invalid download size")?;
            }
        }

        // If nothing needs downloading, we're already up to date
        if to_download.is_empty() {
            Self::save_inventory(&game_folder, &manifest_text)?;
            #[cfg(unix)]
            Self::set_executable_recursive(&game_folder);
            return Ok(PatchResult::default());
        }

        // --- 3. Download changed / new files ---
        // Derive the base URL for individual files from the manifest URL.
        // e.g. ".../latest/manifest.json" → ".../latest/files/"
        let base_url = manifest_url
            .rsplit_once('/')
            .map(|(base, _)| format!("{}/files/", base))
            .ok_or("Invalid manifest URL — cannot derive file base URL.")?;

        let mut downloaded: u64 = 0;
        // The stable manifest's existing whole-file SHA remains the authority.
        // Plan one official pinned resource ZIP from bounded ranges, otherwise
        // retain the current full-file updater. Count spent metadata even if
        // the optimization is not available.
        let mut archive_plan = None;
        if !self.beta {
            if let Some((rel_path, file_size)) = to_download.iter().find(|(name, _)|
                stable_archive::target_url(&manifest_url, name).is_some()) {
                let local = inventory::file(&game_folder, rel_path)?;
                match stable_archive::Plan::prepare(&manifest_url, rel_path, &local,
                    *file_size, cancel_token, &mut downloaded).await {
                    Ok(plan) => {
                        total_download_size = total_download_size.checked_sub(*file_size)
                            .and_then(|n| n.checked_add(plan.network_bytes())).ok_or("Invalid delta size")?;
                        archive_plan = Some(plan);
                    }
                    Err(e) if e == "CANCELLED" => return Err(e),
                    Err(e) => eprintln!("[patch_update] Stable archive delta unavailable: {e}"),
                }
            }
        }
        total_download_size = total_download_size.checked_add(downloaded).ok_or("Invalid download size")?;
        if archive_plan.is_some() {
            // Download the other files first, then the missing archive ranges,
            // then rebuild locally. Do not alternate network and disk-only work.
            to_download.sort_by_key(|(name, _)| name == "game/resources0.s2z");
        }
        let file_count = to_download.len() as u64;

        let mut repaired: Vec<String> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();

        for (file_index, (rel_path, file_size)) in to_download.iter().enumerate() {
            if cancel_token.is_cancelled() {
                return Err("CANCELLED".into());
            }

            let file_url = format!("{}{}", base_url, rel_path.replace('\\', "/"));
            let target_path = inventory::file(&game_folder, rel_path)?;
            let temp_file = Self::stage_patch(&target_path)?;
            #[cfg(windows)]
            if let Some(parent) = target_path.parent() { check_space(parent, *file_size)?; }

            let expected_hash = &manifest.files[rel_path].sha256;
            let mut verified_delta = false;
            if rel_path == "game/resources0.s2z" {
                if let Some(plan) = archive_plan.take() {
                    let planned = plan.network_bytes();
                    let before = downloaded;
                    let result = plan.apply(&temp_file, expected_hash, cancel_token, &mut downloaded,
                        |current| {
                            let _ = app.emit_all("progress_info", ProgressPayload {
                                state: "downloading".into(), current,
                                total: if current <= total_download_size { total_download_size } else { 0 },
                            });
                        },
                        |step, current, total, received| {
                            let _ = app.emit_all("progress_info", update_progress::Event::stable_archive_work(
                                step, current, total, received, file_index as u64 + 1, file_count));
                        }).await;
                    match result {
                        Ok(()) => verified_delta = true,
                        Err(e) if e == "CANCELLED" => return Err(e),
                        Err(e) => {
                            // Preserve actual transferred bytes and add the full
                            // archive fallback to the denominator exactly once.
                            // The failed stage is never persisted.
                            eprintln!("[patch_update] Archive reconstruction failed, downloading full file: {e}");
                            total_download_size = stable_archive::fallback_total(total_download_size,
                                planned, before, downloaded, *file_size)?;
                        }
                    }
                }
            }
            if !verified_delta {
                // Download with streaming progress — skip gracefully if the file
                // is listed in the manifest but missing/inaccessible on the server.
                let download_result = Self::download_file_with_progress(
                    app,
                    &client,
                    &file_url,
                    &temp_file,
                    downloaded,
                    total_download_size,
                    cancel_token,
                ).await;

                match download_result {
                    Ok(()) => {}
                    Err(e) if e == "CANCELLED" => return Err(e),
                    Err(e) if !pinned && e.starts_with("FILE_UNAVAILABLE:") => {
                        eprintln!("[patch_update] Skipping `{}` — file not available on server ({})",
                            rel_path, e);
                        skipped.push(rel_path.clone());
                        downloaded += file_size;
                        continue;
                    }
                    Err(e) => return Err(e),
                }

                // Verify the hash of the downloaded file
                let actual_hash = Self::sha256_file(&temp_file)?;
                if &actual_hash != expected_hash {
                    let _ = std::fs::remove_file(&temp_file);
                    if pinned {
                        return Err(format!("Snapshot file failed SHA-256 verification: {}", rel_path));
                    }
                    // Hash mismatch — the server copy may be stale/corrupt.
                    // Skip rather than aborting the entire update.
                    eprintln!(
                        "[patch_update] Hash mismatch for `{}` (expected {}, got {}). Skipping.",
                        rel_path, expected_hash, actual_hash
                    );
                    skipped.push(rel_path.clone());
                    downloaded += file_size;
                    continue;
                }

            }

            if cancel_token.is_cancelled() { return Err("CANCELLED".into()); }
            Self::commit_patch(temp_file, &target_path)?;

            repaired.push(rel_path.clone());
            if !verified_delta { downloaded += file_size; }
        }

        if !skipped.is_empty() {
            eprintln!(
                "[patch_update] Completed with {} file(s) skipped: {}",
                skipped.len(),
                skipped.join(", ")
            );
        }

        if skipped.is_empty() {
            Self::save_inventory(&game_folder, &manifest_text)?;
        }

        // Ensure game binaries have executable permissions after patching (Unix only)
        #[cfg(unix)]
        {
            Self::set_executable_recursive(&game_folder);
            if let Ok(exec_path) = self.find_exec() {
                if exec_path.exists() {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(metadata) = fs::metadata(&exec_path) {
                        let mut perms = metadata.permissions();
                        perms.set_mode(perms.mode() | 0o755);
                        let _ = fs::set_permissions(&exec_path, perms);
                    }
                }
            }
        }

        Ok(PatchResult { repaired, skipped })
    }

    async fn verify_files(
        &self,
        app: &tauri::AppHandle,
        manifest_url: &str,
    ) -> Result<bool, String> {
        let game_folder = self.find_game_folder();
        if !game_folder.exists() {
            return Err("Game is not installed.".into());
        }

        if self.beta && (beta::executable(&game_folder).is_file() || beta::managed_install(&game_folder)) {
            return Ok(beta::needs_repair(&game_folder, beta::snapshot(manifest_url)?));
        }

        // Emit a checking state so the UI can show a spinner
        let _ = app.emit_all("progress_info", ProgressPayload {
            state: "verifying".to_string(),
            current: 0,
            total: 0,
        });

        let client = reqwest::Client::new();
        let resp = client.get(manifest_url)
            .send()
            .await
            .map_err(|e| format!("Failed to fetch manifest.\n{:?}", e))?;

        if !resp.status().is_success() {
            return Err(format!(
                "Manifest download failed with HTTP {}.",
                resp.status().as_u16()
            ));
        }

        let manifest_text = resp.text().await
            .map_err(|e| format!("Failed to read manifest response.\n{:?}", e))?;

        let manifest: Manifest = serde_json::from_str(&manifest_text)
            .map_err(|e| format!("Failed to parse manifest JSON.\n{:?}", e))?;

        // Quick check: only look for missing files (no hashing).
        // This keeps the play-button response near-instant.
        for (rel_path, _) in &manifest.files {
            let full_path = inventory::file(&game_folder, rel_path)?;
            if !full_path.exists() {
                return Ok(true); // file missing — needs repair
            }
        }

        Ok(false)
    }

    fn is_directx_installed(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            let system32_path = Path::new("C:\\Windows\\System32\\d3dx9_43.dll");
            return system32_path.exists();
        }
        #[cfg(not(target_os = "windows"))]
        {
            return false;
        }
    }

    fn is_vcredist_installed(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            let x64 = Self::query_vc_runtime("x64");
            let any_registered = x64.is_some() || Self::query_vc_runtime("x86").is_some();
            return vcredist_is_current(
                self.shipped_vcredist_x64(),
                x64.as_deref().and_then(parse_vc_runtime),
                any_registered,
            );
        }
        #[cfg(not(target_os = "windows"))]
        {
            return false;
        }
    }

    fn is_dotnetfx_installed(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            let registry_key_path = r"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\NET Framework Setup\NDP\v4\Full";
            return Command::new("reg")
                .args(&["query", registry_key_path])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
        }
        #[cfg(not(target_os = "windows"))]
        {
            return false;
        }
    }

    async fn install(&self) -> Result<(), String> {
        self.log_message("Starting runtime dependency installation...");

        let install_folder = self.find_game_folder();
        fs::create_dir_all(&self.temp_folder).map_err(|e| format!("Cannot prepare runtime folder: {e}"))?;
        self.log_message(&format!("Install folder: {}", install_folder.display()));

        #[cfg(target_os = "windows")]
        {
            // ── DirectX June 2010 End-User Runtime ──────────────────────────
            if !self.is_directx_installed() {
                // Prefer pre-extracted DXSETUP.exe; fall back to self-extracting archive
                let dxsetup_extracted = install_folder.join("directxredist/DXSETUP.exe");
                let dx_redist_packed = install_folder.join("directx_Jun2010_redist.exe");

                if dxsetup_extracted.exists() {
                    self.log_message("Installing DirectX (DXSETUP.exe)...");
                    match self.run_installer_with_elevation(&dxsetup_extracted, "/silent").await {
                        Ok(_) => self.log_message("DirectX installation successful."),
                        Err(e) => self.log_message(&format!("DirectX installation failed: {}", e)),
                    }
                } else if dx_redist_packed.exists() {
                    self.log_message("Installing DirectX (directx_Jun2010_redist.exe)...");
                    // The redistributable is a self-extracting cab archive.
                    // Extract to temp, then run DXSETUP.exe /silent from the extracted folder.
                    let dx_stage = tempfile::tempdir_in(&self.temp_folder)
                        .map_err(|e| format!("Cannot stage DirectX: {e}"))?;
                    let dx_temp = dx_stage.path();
                    let extract_args = format!(r#"/Q /C /T:"{}""#, dx_temp.display());
                    match self.run_installer_with_elevation(&dx_redist_packed, &extract_args).await {
                        Ok(_) => {
                            let extracted_setup = dx_temp.join("DXSETUP.exe");
                            if extracted_setup.exists() {
                                match self.run_installer_with_elevation(&extracted_setup, "/silent").await {
                                    Ok(_) => self.log_message("DirectX installation successful."),
                                    Err(e) => self.log_message(&format!("DirectX DXSETUP failed: {}", e)),
                                }
                            } else {
                                self.log_message("DXSETUP.exe not found after extraction. DirectX may not have been installed.");
                            }
                        }
                        Err(e) => self.log_message(&format!("DirectX extraction failed: {}", e)),
                    }
                } else {
                    self.log_message("DirectX installer not found in game folder. Skipping.");
                }
            } else {
                self.log_message("DirectX already installed. Skipping.");
            }

            // ── VC++ Redistributable (2015–2022) ────────────────────────────
            let mut vcredist_declined = false;
            if !self.is_vcredist_installed() {
                // Support both common redistributable filenames
                let vcredist_x64 = install_folder.join("VC_redist.x64.exe");
                let vcredist_x86_new = install_folder.join("VC_redist.x86.exe");
                let vcredist_x86_legacy = install_folder.join("vcredist_x86.exe");

                let vcredist = if vcredist_x64.exists() { Some(vcredist_x64) }
                    else if vcredist_x86_new.exists() { Some(vcredist_x86_new) }
                    else if vcredist_x86_legacy.exists() { Some(vcredist_x86_legacy) }
                    else { None };

                if let Some(installer) = vcredist {
                    let name = installer.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    self.log_message(&format!("Installing VC++ Redistributable ({})...", name));
                    if let Some(version) = self.shipped_vcredist_x64() {
                        let _ = fs::write(self.vcredist_marker(version), "");
                    }
                    match self.run_installer_with_elevation(&installer, VCREDIST_ARGS).await {
                        Ok(_) => self.log_message("VC++ Redistributable installation successful."),
                        Err(e) => {
                            vcredist_declined = e == INSTALL_DECLINED;
                            self.log_message(&format!("VC++ Redistributable installation failed: {}", e));
                        }
                    }
                } else {
                    self.log_message("VC++ Redistributable installer not found in game folder. Skipping.");
                }
            } else {
                self.log_message("VC++ Redistributable already installed. Skipping.");
            }

            // ── .NET Framework ──────────────────────────────────────────────
            if !self.is_dotnetfx_installed() {
                let dotnet = install_folder.join("dotnetfx.exe");
                if dotnet.exists() {
                    self.log_message("Installing .NET Framework...");
                    // .NET Framework installer uses /q /norestart (NOT /silent)
                    match self.run_installer_with_elevation(&dotnet, "/q /norestart").await {
                        Ok(_) => self.log_message(".NET Framework installation successful."),
                        Err(e) => self.log_message(&format!(".NET Framework installation failed: {}", e)),
                    }
                } else {
                    self.log_message(".NET Framework installer not found. Skipping.");
                }
            } else {
                self.log_message(".NET Framework already installed. Skipping.");
            }

            // ── Post-install verification ────────────────────────────────────
            // Some users report that the redistributable installers don't
            // complete properly on the first attempt.  Re-check and retry once.
            if !self.is_directx_installed() {
                self.log_message("DirectX was not detected after installation — retrying...");
                let dxsetup_extracted = install_folder.join("directxredist/DXSETUP.exe");
                let dx_redist_packed = install_folder.join("directx_Jun2010_redist.exe");

                if dxsetup_extracted.exists() {
                    let _ = self.run_installer_with_elevation(&dxsetup_extracted, "/silent").await;
                } else if dx_redist_packed.exists() {
                    let dx_stage = tempfile::tempdir_in(&self.temp_folder)
                        .map_err(|e| format!("Cannot stage DirectX: {e}"))?;
                    let dx_temp = dx_stage.path();
                    let extract_args = format!(r#"/Q /C /T:"{}""#, dx_temp.display());
                    if self.run_installer_with_elevation(&dx_redist_packed, &extract_args).await.is_ok() {
                        let extracted_setup = dx_temp.join("DXSETUP.exe");
                        if extracted_setup.exists() {
                            let _ = self.run_installer_with_elevation(&extracted_setup, "/silent").await;
                        }
                    }
                }

                if self.is_directx_installed() {
                    self.log_message("DirectX installed successfully on retry.");
                } else {
                    self.log_message("WARNING: DirectX installation could not be verified after retry.");
                }
            }

            if !vcredist_declined && !self.is_vcredist_installed() {
                self.log_message("VC++ Redistributable was not detected after installation — retrying...");
                let vcredist_x64 = install_folder.join("VC_redist.x64.exe");
                let vcredist_x86_new = install_folder.join("VC_redist.x86.exe");
                let vcredist_x86_legacy = install_folder.join("vcredist_x86.exe");

                let vcredist = if vcredist_x64.exists() { Some(vcredist_x64) }
                    else if vcredist_x86_new.exists() { Some(vcredist_x86_new) }
                    else if vcredist_x86_legacy.exists() { Some(vcredist_x86_legacy) }
                    else { None };

                if let Some(installer) = vcredist {
                    let _ = self.run_installer_with_elevation(&installer, VCREDIST_ARGS).await;
                }

                if self.is_vcredist_installed() {
                    self.log_message("VC++ Redistributable installed successfully on retry.");
                } else {
                    self.log_message("WARNING: VC++ Redistributable installation could not be verified after retry.");
                }
            }
        }

        #[cfg(unix)]
        {
            self.log_message("Setting executable permissions on game binaries...");
            let game_folder = self.find_game_folder();
            Self::set_executable_recursive(&game_folder);

            match self.find_exec() {
                Ok(exec_path) if exec_path.exists() => {
                    use std::os::unix::fs::PermissionsExt;
                    let metadata = fs::metadata(&exec_path)
                        .map_err(|e| format!("Failed to read permissions for {}: {}", exec_path.display(), e))?;
                    let mut perms = metadata.permissions();
                    perms.set_mode(perms.mode() | 0o755);
                    fs::set_permissions(&exec_path, perms)
                        .map_err(|e| format!("Failed to set executable permissions on {}: {}", exec_path.display(), e))?;
                    self.log_message(&format!("Set executable permissions on: {}", exec_path.display()));
                }
                _ => {
                    self.log_message("Game executable not found — skipping permission fix.");
                }
            }
        }

        Ok(())
    }

    async fn uninstall(&self, manifest_url: &str) -> Result<(), String> {
        let game_folder = self.find_game_folder();
        if !game_folder.exists() {
            return Err("Game is not installed.".into());
        }

        if game_folder != self.root_folder { crate::check_install_folder(&game_folder)?; }
        if self.beta && game_folder.join(".s2-update/pending.json").exists() {
            return Err("Recover the interrupted beta update before uninstalling.".into());
        }
        if !self.exists() {
            return Err("No Savage 2 installation found in this folder.".into());
        }
        let manifest = Self::fetch_or_load_manifest(manifest_url, &game_folder).await
            .ok_or("No game file inventory is available. Repair before uninstalling to preserve other files.")?;
        inventory::remove(&game_folder, &manifest, self.beta, LAUNCHER_AUTOEXEC)?;

        // Remove the root/profile folder if empty
        let _ = std::fs::remove_dir(&self.root_folder);

        Ok(())
    }

    fn exists(&self) -> bool {
        // Consider the game installed if the executable exists OR if a
        // manifest.json is present (meaning a previous install/patch completed).
        // This way, deleting the exe triggers a repair rather than a full reinstall.
        if let Ok(exec_path) = self.get_exec() {
            if exec_path.is_file() {
                return true;
            }
        }
        let root = self.find_game_folder();
        crate::destination::local_manifest(&root).is_some() || (self.beta && beta::managed_install(&root))
    }

    fn launch(&self, profile: String, on_exit: Box<dyn FnOnce() + Send>, options: crate::app_profile::LaunchOptions) -> Result<(), String> {
        let game_path = self.get_exec()?;
        if !game_path.is_file() {
            return Err(format!("Cannot find {}. Reconnect the drive or verify the installation.", game_path.display()));
        }
        let game_folder = self.find_game_folder();

        if self.beta && game_folder.join(".s2-update/pending.json").exists() {
            return Err("Interrupted beta update. Verify the installation before playing.".into());
        }
        // Legacy clients must never ask the stable patcher for beta content.
        let shared = self.beta && beta::executable(&game_folder).is_file()
            && beta::receipt(&game_folder).is_some();
        if self.beta && !shared && game_folder.join(".s2-update/installed.json").exists() {
            return Err("Beta update data is missing or invalid. Verify the installation before playing.".into());
        }
        #[cfg(target_os = "windows")]
        self.update_vcredist_before_launch()?;

        let autoexec_path = inventory::file(&game_folder, "game/autoexec.cfg")?;
        let autoexec_dir = game_folder.join("game");
        std::fs::create_dir_all(&autoexec_dir)
            .map_err(|e| format!("Failed to create game/ directory: {}", e))?;


        let baseline = if self.beta {
            match std::fs::read_to_string(&autoexec_path) {
                Ok(text) => beta::baseline(&text, LAUNCHER_AUTOEXEC),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(format!("Cannot preserve autoexec.cfg: {error}")),
            }
        } else { LAUNCHER_AUTOEXEC.to_owned() };
        // Keep replay and connection commands transient on beta installs.
        //
        // net_cookie and net_accountid are CVAR_READONLY in the engine, so they
        // cannot be set from console commands.  Instead we use the game's own
        // SetUsername / SetPassword / Login commands which trigger an async HTTP
        // auth request.  CClientLogin::ProcessResponse then sets the cvars via
        // the C++ API (bypassing the readonly check) and marks the session as
        // connected (m_bConnected = true), which is what the game checks for
        // CC-menu access, server-browser-on-disconnect, etc.
        //
        // Because Login is async, we use the engine's Sleep command (works in
        // script context) to delay the Connect until the auth response has been
        // processed.
        let mut autoexec = baseline.clone();
        if self.beta && (!shared || options.replay_path.is_some() || options.connect_address.is_some()
            || (options.ms_username.is_some() && options.ms_password.is_some())) {
            if !autoexec.is_empty() && !autoexec.ends_with('\n') { autoexec.push('\n'); }
            autoexec.push_str(beta::TRANSIENT);
            if !shared { autoexec.push_str(LAUNCHER_AUTOEXEC); }
        }
        if let Some(replay_path) = &options.replay_path {
            autoexec.push_str("Sleep 500\n");
            autoexec.push_str(&format!("StartReplay \"{}\"\n", replay_path.replace('"', "\\\"")));
        } else {
            if let (Some(username), Some(password)) = (&options.ms_username, &options.ms_password) {
                autoexec.push_str(&format!("SetUsername {}\n", username));
                autoexec.push_str(&format!("SetPassword {}\n", password));
                autoexec.push_str("Login\n");
            }
            if let Some(addr) = &options.connect_address {
                // Give the async Login HTTP request a brief window to complete
                // before connecting.  500 ms is enough for most networks and
                // keeps the menu flash barely noticeable.
                if options.ms_username.is_some() && options.ms_password.is_some() {
                    autoexec.push_str("Sleep 500\n");
                }
                autoexec.push_str(&format!("Connect {}\n", addr));
            }
        }

        std::fs::write(&autoexec_path, &autoexec)
            .map_err(|e| format!("Failed to write autoexec.cfg: {}", e))?;

        // If autoexec.cfg contains credentials, schedule cleanup after the game
        // has read the file (during engine init).  We overwrite it with the
        // safe baseline so the plaintext password doesn't linger on disk.
        let has_credentials = (self.beta && autoexec != baseline) || (options.ms_username.is_some() && options.ms_password.is_some());
        let cleanup_path = autoexec_path.clone();

        self.log_message(&format!("Launching game from: {}", game_path.display()));

        let result = Command::new(&game_path)
            .current_dir(&game_folder)
            .spawn();

        match result {
            Ok(mut child) => {
                // Store the PID so stop_game can kill the process.
                let pid = child.id();
                {
                    let mut guard = crate::GAME_PROCESSES.lock().unwrap();
                    let map = guard.get_or_insert_with(HashMap::new);
                    map.insert(profile, crate::GameProcess::Child(pid));
                }

                // Wait for the child process in a background thread, then
                // notify the frontend that the game has exited.
                std::thread::spawn(move || {
                    // Scrub credentials from autoexec.cfg after the game has
                    // had time to read it during engine init (~5 seconds).
                    if has_credentials {
                        std::thread::sleep(std::time::Duration::from_secs(5));
                        if std::fs::read_to_string(&cleanup_path).ok().as_ref() == Some(&autoexec) {
                            let _ = std::fs::write(&cleanup_path, &baseline);
                        }
                    }
                    let _ = child.wait();
                    on_exit();
                });
                Ok(())
            }
            #[cfg(target_os = "windows")]
            Err(ref e) if e.raw_os_error() == Some(740) => {
                // ERROR_ELEVATION_REQUIRED (740) — the legacy game executable
                // has an embedded manifest that demands admin privileges.
                // Re-launch it with ShellExecuteEx "runas" so the user gets
                // a UAC prompt instead of an error.
                self.log_message("Game requires elevation, re-launching with runas...");

                use std::ffi::OsStr;
                use std::os::windows::ffi::OsStrExt;
                use std::mem;

                #[repr(C)]
                #[allow(non_snake_case)]
                struct SHELLEXECUTEINFOW {
                    cbSize: u32,
                    fMask: u32,
                    hwnd: isize,
                    lpVerb: *const u16,
                    lpFile: *const u16,
                    lpParameters: *const u16,
                    lpDirectory: *const u16,
                    nShow: i32,
                    hInstApp: isize,
                    lpIDList: isize,
                    lpClass: *const u16,
                    hkeyClass: isize,
                    dwHotKey: u32,
                    hIcon: isize,
                    hProcess: isize,
                }

                #[link(name = "shell32")]
                extern "system" {
                    fn ShellExecuteExW(pExecInfo: *mut SHELLEXECUTEINFOW) -> i32;
                }

                #[link(name = "kernel32")]
                extern "system" {
                    fn GetLastError() -> u32;
                    fn WaitForSingleObject(hHandle: isize, dwMilliseconds: u32) -> u32;
                    fn CloseHandle(hObject: isize) -> i32;
                }

                const SW_SHOWNORMAL: i32 = 1;
                const SEE_MASK_NOCLOSEPROCESS: u32 = 0x00000040;
                const INFINITE: u32 = 0xFFFFFFFF;

                fn to_wide(s: &str) -> Vec<u16> {
                    OsStr::new(s).encode_wide().chain(Some(0)).collect()
                }

                let verb = to_wide("runas");
                let file = to_wide(game_path.to_str().ok_or("Invalid game path")?);
                let dir = to_wide(game_folder.to_str().ok_or("Invalid game folder path")?);

                unsafe {
                    let mut sei: SHELLEXECUTEINFOW = mem::zeroed();
                    sei.cbSize = mem::size_of::<SHELLEXECUTEINFOW>() as u32;
                    sei.fMask = SEE_MASK_NOCLOSEPROCESS;
                    sei.lpVerb = verb.as_ptr();
                    sei.lpFile = file.as_ptr();
                    sei.lpDirectory = dir.as_ptr();
                    sei.nShow = SW_SHOWNORMAL;

                    if ShellExecuteExW(&mut sei) == 0 {
                        let err = GetLastError();
                        if has_credentials { let _ = std::fs::write(&cleanup_path, &baseline); }
                        return Err(format!(
                            "Failed to launch the game with elevation (Windows error {}).",
                            err
                        ));
                    }

                    // Wait for the elevated process to exit in a background thread.
                    let h_process = sei.hProcess;
                    {
                        let mut guard = crate::GAME_PROCESSES.lock().unwrap();
                        let map = guard.get_or_insert_with(HashMap::new);
                        map.insert(profile, crate::GameProcess::Elevated(h_process as usize));
                    }
                    std::thread::spawn(move || {
                        if has_credentials {
                            std::thread::sleep(std::time::Duration::from_secs(5));
                            if std::fs::read_to_string(&cleanup_path).ok().as_ref() == Some(&autoexec) {
                                let _ = std::fs::write(&cleanup_path, &baseline);
                            }
                        }
                        WaitForSingleObject(h_process, INFINITE);
                        CloseHandle(h_process);
                        on_exit();
                    });
                }

                Ok(())
            }
            Err(e) => {
                if has_credentials { let _ = std::fs::write(&cleanup_path, &baseline); }
                Err(format!("Failed to launch game: {}", e))
            },
        }
    }

    fn reveal_folder(&self) -> Result<(), String> {
        let folder = self.find_game_folder();
        if !folder.exists() {
            return Err("The install folder no longer exists on disk.".to_string());
        }

        // opener::reveal may fail on Linux-like environments detected as WSL
        // (tries explorer.exe which doesn't exist). Fall back to opening the folder directly.
        if let Err(_e) = opener::reveal(&folder) {
            opener::open(&folder)
                .map_err(|e| format!("Failed to open folder.\n{:?}", e))?;
        }

        Ok(())
    }

    fn get_install_path(&self) -> Result<String, String> {
        let folder = self.find_game_folder();
        folder.to_str()
            .map(|s| s.to_string())
            .ok_or_else(|| "Failed to convert install path to string.".to_string())
    }

    fn detect_installed_version(&self) -> Result<Option<String>, String> {
        // If the game isn't installed, nothing to detect
        if !self.exists() {
            return Ok(None);
        }

        let game_path = self.get_exec()?;

        // === Strategy 1: PE version resource (Windows) ===
        // Instant, invisible, reads embedded version info from the exe header.
        #[cfg(target_os = "windows")]
        {
            self.log_message("Trying PE version resource...");
            if let Some(version) = Self::read_pe_version(&game_path) {
                // Skip 0.0.0.0 which means "no version set"
                if version != "0.0.0.0" {
                    self.log_message(&format!("Detected version from PE resource: {}", version));
                    return Ok(Some(version));
                }
            }
            self.log_message("PE version resource not available or empty.");
        }

        // === Strategy 2: Binary string scan ===
        // Scan the executable for embedded version strings.
        self.log_message("Trying binary scan...");
        if let Some(version) = Self::scan_binary_for_version(&game_path) {
            self.log_message(&format!("Detected version from binary scan: {}", version));
            return Ok(Some(version));
        }
        self.log_message("Binary scan did not find a version.");

        // A shared console log may describe a different drive or edition.
        if let Some(manifest) = crate::destination::local_manifest(&self.find_game_folder()) {
            return Ok(Some(manifest.version));
        }
        self.log_message("Could not detect installed version by any method.");
        Ok(None)
    }
}
#[cfg(test)]
mod beta_recovery_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn locked_patch_preserves_original_and_retry_replaces_it() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Game Ã©/resources0.s2z");
        let stage = || {
            let staged = S2AppProfile::stage_patch(&target).unwrap();
            assert_eq!(staged.parent(), target.parent());
            fs::write(&staged, b"replacement").unwrap();
            staged
        };
        let cancelled = stage();
        fs::write(&target, b"original").unwrap();
        drop(cancelled);
        let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&target).unwrap();
        assert!(S2AppProfile::commit_patch(stage(), &target).is_err());
        drop(lock);
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
        S2AppProfile::commit_patch(stage(), &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"replacement");
    }

    #[cfg(unix)]
    #[test]
    fn replaced_updater_files_are_executable_again() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        for name in ["savage2_update", "savage2_update.bin", "license.txt"] {
            let target = dir.path().join(name);
            S2AppProfile::commit_patch(S2AppProfile::stage_patch(&target).unwrap(), &target).unwrap();
        }
        S2AppProfile::set_executable_recursive(dir.path());
        let executable = |name| fs::metadata(dir.path().join(name)).unwrap().permissions().mode() & 0o111 != 0;
        assert!(executable("savage2_update"));
        assert!(executable("savage2_update.bin"));
        assert!(!executable("license.txt"));
    }

    #[test]
    fn unrelated_manifest_does_not_mark_a_folder_as_installed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let profile = S2AppProfile { beta: false, root_folder: root.into(), temp_folder: root.join("temp") };
        fs::write(root.join("manifest.json"), r#"{"version":"42","files":{}}"#).unwrap();
        assert!(!profile.exists());
        let nested = root.join(crate::destination::NESTED);
        fs::create_dir(&nested).unwrap();
        S2AppProfile::save_inventory(&nested,
            r#"{"version":"42","files":{"savage2.exe":{"sha256":"abc","size":8}}}"#).unwrap();
        assert!(profile.exists());
        assert_eq!(profile.find_game_folder(), nested);
        assert_eq!(profile.detect_installed_version().unwrap().as_deref(), Some("42"));
    }

    #[test]
    fn interrupted_nested_install_routes_to_repair_even_without_game_binary() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("Savage 2 - A Tortured Soul");
        fs::create_dir_all(game.join(".s2-update")).unwrap();
        fs::write(game.join(".s2-update/pending.json"), "[]").unwrap();
        let mut profile = S2AppProfile {
            beta: true, root_folder: dir.path().to_owned(), temp_folder: dir.path().join("temp"),
        };
        assert!(profile.exists());
        assert_eq!(profile.find_game_folder(), game);
        profile.beta = false;
        assert!(!profile.exists());
    }
}

#[cfg(test)]
mod vcredist_tests {
    use super::*;

    const SHIPPED: Option<VcVersion> = Some([14, 42, 34438]);

    fn reg_output(installed: &str, minor: &str, build: &str) -> String {
        format!("\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\VisualStudio\\14.0\\VC\\Runtimes\\x64\r\n\
            \x20   Version    REG_SZ    v14.28.29914.00\r\n    Installed    REG_DWORD    {installed}\r\n\
            \x20   Major    REG_DWORD    0xe\r\n    Minor    REG_DWORD    {minor}\r\n\
            \x20   Bld    REG_DWORD    {build}\r\n    Rbld    REG_DWORD    0x0\r\n\r\n")
    }

    #[test]
    fn x64_runtime_must_be_at_least_the_shipped_version() {
        assert!(!vcredist_is_current(SHIPPED, None, false), "missing");
        assert!(!vcredist_is_current(SHIPPED, None, true), "x86 only");
        assert!(!vcredist_is_current(SHIPPED, Some([14, 28, 29914]), true), "older");
        assert!(!vcredist_is_current(SHIPPED, Some([14, 42, 34433]), true), "older build");
        assert!(vcredist_is_current(SHIPPED, SHIPPED, true), "equal");
        assert!(vcredist_is_current(SHIPPED, Some([14, 44, 1]), true), "newer");
    }

    #[test]
    fn without_a_shipped_x64_version_any_runtime_counts() {
        assert!(vcredist_is_current(None, None, true));
        assert!(vcredist_is_current(None, Some([14, 28, 29914]), true));
        assert!(!vcredist_is_current(None, None, false));
    }

    #[test]
    fn versions_are_read_from_the_registry_and_the_file() {
        assert_eq!(parse_vc_runtime(&reg_output("0x1", "0x1c", "0x74da")), Some([14, 28, 29914]));
        assert_eq!(parse_vc_runtime(&reg_output("0x0", "0x1c", "0x74da")), None);
        assert_eq!(parse_vc_runtime(&reg_output("0x1", "0x1c", "oops")), None);
        assert_eq!(parse_vc_runtime(""), None);
        assert_eq!(parse_file_version("14.42.34438.0"), SHIPPED);
        assert_eq!(parse_file_version("14.42"), None);
        assert_eq!(parse_file_version("14.x.34438.0"), None);
    }

    /// Read only: prints what this PC has registered.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires an installed x64 VC++ runtime; S2_QA_GAME_DIR may name a game folder"]
    fn registered_runtime_on_this_pc() {
        let output = S2AppProfile::query_vc_runtime("x64").expect("x64 runtime key");
        let installed = parse_vc_runtime(&output).expect("readable version");
        println!("installed x64: {installed:?}");
        if let Some(dir) = std::env::var_os("S2_QA_GAME_DIR") {
            let profile = S2AppProfile { beta: false, root_folder: dir.into(), temp_folder: PathBuf::new() };
            let shipped = profile.shipped_vcredist_x64().expect("shipped version");
            println!("shipped x64: {shipped:?}, current: {}", profile.is_vcredist_installed());
            assert_eq!(profile.is_vcredist_installed(), installed >= shipped);
        }
    }
}
