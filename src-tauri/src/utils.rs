use futures_util::StreamExt;
use reqwest;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::{fs::File, io::Write};
use tauri::{AppHandle, Manager};

use crate::app_profile::ProgressPayload;

/// A shared cancel token that can be checked during long-running operations.
#[derive(Clone)]
pub struct CancelToken(pub Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        CancelToken(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub fn reset(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Enrich a generic I/O error message with Windows-specific guidance when the
/// underlying error indicates a permissions problem (access denied, sharing
/// violation, etc.).  On non-Windows this just returns the base message.
/// Format an IO error for user display.
/// Uses `Display` format (e.g. "The process cannot access the file because it is being
/// used by another process. (os error 32)") instead of `Debug` which dumps raw struct internals.
fn friendly_io_error(err: &std::io::Error) -> String {
    err.to_string()
}

pub fn enrich_io_error(base_msg: &str, err: &std::io::Error) -> String {
    #[cfg(target_os = "windows")]
    {
        // 5 = ERROR_ACCESS_DENIED, 32 = ERROR_SHARING_VIOLATION
        let raw = err.raw_os_error().unwrap_or(0);
        if raw == 5 || raw == 32 {
            return format!(
                "{}\n\n{}\n\n\
                Possible causes:\n\
                • Windows Controlled Folder Access (ransomware protection) is blocking writes\n\
                • The folder is in a protected location (e.g. Program Files)\n\
                • Another program has the file locked\n\n\
                Try adding the Savage 2 Launcher to the Controlled Folder Access allow-list \
                in Windows Security, or choose an install location under your user directory.",
                base_msg, friendly_io_error(err)
            );
        }
    }
    format!("{}\n{}", base_msg, friendly_io_error(err))
}

// Query the volume holding this file, which may differ from the game or
// launcher volume. The subsequent writes remain authoritative if space changes.
#[cfg(windows)]
pub fn check_space(folder: &Path, required: u64) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(path: *const u16, available: *mut u64, total: *mut u64, free: *mut u64) -> i32;
    }
    if required == 0 { return Ok(()); }
    let path: Vec<u16> = folder.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(path.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut())
    };
    if ok != 0 && available < required {
        return Err(format!("Not enough space in {}. This file needs {} MiB, but only {} MiB is available.",
            folder.display(), required.div_ceil(1 << 20), available >> 20));
    }
    Ok(())
}

/// Await network I/O without making Cancel wait for the next packet.
pub async fn download_read<T>(
    cancel: Option<&CancelToken>,
    work: impl std::future::Future<Output = Result<T, reqwest::Error>>,
) -> Result<T, String> {
    use futures_util::future::{select, Either};
    if cancel.is_some_and(CancelToken::is_cancelled) { return Err("CANCELLED".into()); }
    let result = if let Some(cancel) = cancel {
        let wait = async {
            while !cancel.is_cancelled() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        };
        match select(Box::pin(work), Box::pin(wait)).await {
            Either::Left((result, _)) => result,
            Either::Right(_) => return Err("CANCELLED".into()),
        }
    } else {
        work.await
    };
    if cancel.is_some_and(CancelToken::is_cancelled) { return Err("CANCELLED".into()); }
    result.map_err(|e| format!("Download interrupted. Check your connection and retry. {e}"))
}

pub async fn download(
    app: Option<&AppHandle>,
    url: &str,
    output_path: &Path,
    cancel_token: Option<&CancelToken>,
) -> Result<(), String> {
    let phase = if output_path.file_name().is_some_and(|name| name.eq_ignore_ascii_case("Savage2CEInstall.exe")) {
        "downloading_setup"
    } else {
        "downloading"
    };
    let report = |current, total| {
        if let Some(app) = app {
            let _ = app.emit_all("progress_info", ProgressPayload {
                state: phase.into(), current, total,
            });
        }
    };
    report(0, 0);
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
        .build().map_err(|e| e.to_string())?;
    let download = download_read(cancel_token, client.get(url).send()).await?;
    let status = download.status();
    if !status.is_success() {
        return Err(format!("Download failed with HTTP status {} for `{}`.", status.as_u16(), url));
    }
    let total = download.content_length().unwrap_or(0);
    report(0, total);
    #[cfg(windows)]
    if let Some(parent) = output_path.parent() { check_space(parent, total)?; }

    let parent = output_path.parent().ok_or("Missing download directory")?;
    let owned_setup = parent.file_name().is_some_and(|n| n.to_string_lossy().starts_with(".s2-launcher-download-"));
    let mut temporary = if owned_setup { None } else {
        Some(tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?)
    };
    let mut file = match &temporary {
        Some(stage) => stage.reopen(),
        None => File::create(output_path),
    }.map_err(|e| {
        enrich_io_error(&format!("Failed to create file {}.", output_path.display()), &e)
    })?;
    let result = async {
        let mut current = 0u64;
        let mut last_report = std::time::Instant::now();
        let mut stream = download.bytes_stream();
        while let Some(chunk) = download_read(cancel_token, async { stream.next().await.transpose() }).await? {
            file.write_all(&chunk).map_err(|e| format!("Cannot write {}. Check the drive and free space. {e}", output_path.display()))?;
            current += chunk.len() as u64;
            if last_report.elapsed() >= std::time::Duration::from_millis(150) {
                report(current, total);
                last_report = std::time::Instant::now();
            }
        }
        if current == 0 || (total != 0 && current != total) {
            return Err(format!("The response from `{}` was empty or incomplete.", url));
        }
        file.flush().map_err(|e| format!("Failed to flush downloaded file. {e}"))?;
        report(current, total);
        Ok::<(), String>(())
    }.await;
    drop(file);
    if result.is_err() {
        if owned_setup { let _ = std::fs::remove_file(output_path); }
        return result;
    }
    if let Some(stage) = temporary.take() {
        stage.persist(output_path).map_err(|e| format!("Cannot finish download: {}",e.error))?;
    }
    Ok(())
}

pub fn extract(from: &Path, to: &Path) -> Result<(), String> {
    // The install directory may already contain mods, settings and the archive.
    std::fs::create_dir_all(to).map_err(|e| format!("Cannot create {}: {e}", to.display()))?;

    let from_str = from.to_string_lossy().to_lowercase();

    if from_str.ends_with(".tar.gz") || from_str.ends_with(".tgz") {
        // tar.gz extraction
        let file = File::open(from).map_err(|e| format!("Error while opening file.\n{:?}", e))?;
        let decompressed = flate2::read::GzDecoder::new(file);
        let mut archive = tar::Archive::new(decompressed);
        archive.unpack(to)
            .map_err(|e| format!("Error while extracting tar.gz.\n{:?}", e))?;
    } else {
        // zip extraction
        let file = File::open(from).map_err(|e| format!("Error while opening file.\n{:?}", e))?;
        zip_extract::extract(file, to, false)
            .map_err(|e| format!("Error while extracting zip.\n{:?}", e))?;
    }

    // Set execute permissions on Linux/macOS binaries
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fn set_executable_recursive(dir: &Path) {
            let entries = match std::fs::read_dir(dir) {
                Ok(e) => e,
                Err(_) => return,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_symlink() { continue; }
                if path.is_dir() {
                    set_executable_recursive(&path);
                    continue;
                }
                let name = path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                if name == "savage2" || name == "savage2.x86_64"
                    || name.ends_with(".sh")
                    || name.ends_with(".so")
                {
                    if let Ok(metadata) = std::fs::metadata(&path) {
                        let mut perms = metadata.permissions();
                        perms.set_mode(perms.mode() | 0o755);
                        let _ = std::fs::set_permissions(&path, perms);
                    }
                }
            }
        }

        set_executable_recursive(to);
    }

    Ok(())
}

#[cfg(test)]
mod download_tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    #[cfg(windows)]
    fn checks_space_on_the_staging_volume_without_filling_it() {
        let dir = tempfile::tempdir().unwrap();
        check_space(dir.path(), 1).unwrap();
        let msg = check_space(dir.path(), u64::MAX).unwrap_err();
        assert!(msg.contains(dir.path().to_str().unwrap()));
    }

    #[test]
    fn extracting_from_the_destination_keeps_existing_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Games é");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("my mod"), b"mine").unwrap();
        let archive = root.join("update.tar.gz");
        let out = flate2::write::GzEncoder::new(File::create(&archive).unwrap(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(out);
        let mut header = tar::Header::new_gnu();
        header.set_size(4);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, "game/file", &b"game"[..]).unwrap();
        builder.into_inner().unwrap().finish().unwrap();
        extract(&archive, &root).unwrap();
        assert_eq!(std::fs::read(root.join("game/file")).unwrap(), b"game");
        assert_eq!(std::fs::read(root.join("my mod")).unwrap(), b"mine");
        assert!(archive.exists());
    }

    #[test]
    fn delayed_http_download_can_cancel_before_next_chunk_and_retry() {
        let fake = |body: &'static [u8], stall: bool| {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/game", server.local_addr().unwrap());
            let (started, wait) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let thread = std::thread::spawn(move || {
                let (mut stream, _) = server.accept().unwrap();
                let mut req = [0; 4096];
                stream.read(&mut req).unwrap();
                stream.write_all(body).unwrap();
                if stall {
                    started.send(()).unwrap();
                    let _ = released.recv_timeout(std::time::Duration::from_secs(5));
                }
            });
            (url, wait, release, thread)
        };
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("game");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let token = CancelToken::new();
        let (url, wait, release, first) = fake(
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n12",
            true,
        );
        let t = token.clone();
        let trigger = std::thread::spawn(move || {
            wait.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
            t.cancel();
        });
        let result = rt.block_on(download(None, &url, &file, Some(&token)));
        assert_eq!(result.unwrap_err(), "CANCELLED");
        assert!(!file.exists());
        trigger.join().unwrap();
        release.send(()).unwrap();
        first.join().unwrap();

        let (url, _, _, second) = fake(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\ngame\r\n0\r\n\r\n",
            false,
        );
        token.reset();
        rt.block_on(download(None, &url, &file, Some(&token))).unwrap();
        second.join().unwrap();
        assert_eq!(std::fs::read(file).unwrap(), b"game");
    }
}
