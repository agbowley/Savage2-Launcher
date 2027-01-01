//! Parallelize small verified whole-file downloads; large archives remain sequential.
use super::{inventory, s2::S2AppProfile, Manifest, PatchResult};
use crate::utils::CancelToken;
use futures_util::StreamExt;
use std::{
    fs::File,
    io::Write,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

const FILES_AT_ONCE: usize = 8;
const LARGE_FILE: u64 = 5_000_000;

// One bounded retry for the official immutable Stable publication only.
// A failed attempt's unverified partial is never treated as a valid resume.
fn retryable_base(base: &str) -> bool {
    let Some(folder) = base.strip_suffix("files/") else { return false };
    if super::stable_archive::target_url(&format!("{folder}manifest.json"), "game/resources0.s2z").is_some() {
        return true;
    }
    #[cfg(test)]
    if reqwest::Url::parse(base).is_ok_and(|url| url.scheme()=="http" && url.host_str()==Some("127.0.0.1")) {
        return true;
    }
    false
}

struct AttemptError {
    message: String,
    retry_after: Option<Duration>,
    received: u64,
}
impl From<String> for AttemptError {
    fn from(message: String) -> Self { Self { message, retry_after: None, received: 0 } }
}
impl From<&str> for AttemptError {
    fn from(message: &str) -> Self { message.to_owned().into() }
}
impl AttemptError {
    fn transient(message: String, received: u64, delay: Duration) -> Self {
        Self { message, retry_after: Some(delay), received }
    }
}

fn retry_status(code: u16, headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if !matches!(code, 408 | 429 | 500 | 502 | 503 | 504) { return None; }
    if let Some(value) = headers.get(reqwest::header::RETRY_AFTER) {
        // Don't ignore server throttling or hold up the whole launcher for a
        // long Retry-After. Only short explicit waits are eligible.
        let seconds = value.to_str().ok()?.parse::<u64>().ok()?;
        return (seconds <= 2).then(|| Duration::from_secs(seconds));
    }
    Some(Duration::from_millis(if code == 429 { 1000 } else { 250 }))
}

fn transient_network(error: &reqwest::Error, expected: &reqwest::Url, after_headers: bool) -> bool {
    if error.is_builder() || error.is_redirect() || error.is_status() {
        return false;
    }
    // No speculative retry of certificate/permission/configuration errors.
    // Reqwest "connect" alone also includes TLS validation failures.
    if !after_headers && error.url() != Some(expected) { return false; }
    if error.is_timeout() || (after_headers && error.is_body() && !error.is_decode()) { return true; }
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if matches!(io.kind(), std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::TimedOut | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::NotConnected) {
                return true;
            }
        }
        source = cause.source();
    }
    false
}

async fn read_attempt<T>(
    cancel: &CancelToken,
    future: impl std::future::Future<Output=Result<T,reqwest::Error>>,
    expected: &reqwest::Url,
    after_headers: bool,
    received: u64,
) -> Result<T,AttemptError> {
    // Preserve the existing cancellation path, but keep the typed reqwest
    // error instead of relying on a user-facing error string.
    let result = crate::utils::download_read(Some(cancel), async {
        Ok::<_,reqwest::Error>(future.await)
    }).await?;
    result.map_err(|error| {
        let message = format!("Download interrupted. Check your connection and retry. {error}");
        if transient_network(&error, expected, after_headers) {
            AttemptError::transient(message, received, Duration::from_millis(250))
        } else { message.into() }
    })
}

async fn retry_wait(cancel: &CancelToken, delay: Duration) -> Result<(),String> {
    let until=Instant::now()+delay;
    loop {
        if cancel.is_cancelled() { return Err("CANCELLED".into()); }
        let remaining=until.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return Ok(()); }
        tokio::time::sleep(remaining.min(Duration::from_millis(100))).await;
    }
}

/// Received means actual network bytes, including failed transfers and archive metadata.
/// Total changes for a legacy missing/wrong-size response, not the amount downloaded.
pub(super) struct Progress<'a> {
    report: &'a (dyn Fn(u64, u64) + Sync),
    state: Mutex<(u64, u64, Instant)>,
}
impl<'a> Progress<'a> {
    pub(super) fn new(report: &'a (dyn Fn(u64, u64) + Sync), current: u64, total: u64) -> Self {
        report(current, total);
        Self {
            report,
            state: Mutex::new((current, total, Instant::now())),
        }
    }

    fn add(&self, bytes: u64) -> Result<(), String> {
        let mut s = self.state.lock().unwrap();
        s.0 = s.0.checked_add(bytes).ok_or("Invalid download size")?;
        if s.2.elapsed() >= Duration::from_millis(150) {
            (self.report)(s.0, s.1);
            s.2 = Instant::now();
        }
        Ok(())
    }

    fn skipped(&self, expected: u64, received: u64) -> Result<(), String> {
        let mut s = self.state.lock().unwrap();
        s.1 =
            s.1.checked_sub(expected)
                .and_then(|v| v.checked_add(received))
                .ok_or("Invalid download size")?;
        (self.report)(s.0, s.1);
        s.2 = Instant::now();
        Ok(())
    }

    fn retry_received(&self, received: u64) -> Result<(),String> {
        let mut s=self.state.lock().unwrap();
        // The first partial response was real network traffic. Increase the
        // remaining estimate by those bytes rather than resetting progress.
        s.1=s.1.checked_add(received).ok_or("Invalid download size")?;
        (self.report)(s.0,s.1);
        s.2=Instant::now();
        Ok(())
    }

    pub(super) fn finish(&self) -> (u64, u64) {
        let s = self.state.lock().unwrap();
        (self.report)(s.0, s.1);
        (s.0, s.1)
    }
}

pub(super) struct Patch<'a> {
    pub client: &'a reqwest::Client,
    pub game_folder: &'a Path,
    /// Ends with a slash.
    pub base_url: &'a str,
    pub manifest: &'a Manifest,
    pub pinned: bool,
    pub cancel: &'a CancelToken,
}

impl Patch<'_> {
    pub(super) async fn download(
        &self,
        files: Vec<(String, u64)>,
        progress: &Progress<'_>,
    ) -> Result<PatchResult, String> {
        // Unicode filesystem normalization is platform/volume dependent. Keep unusual
        // names sequential rather than introducing concurrent destination aliases.
        let concurrency = if !inventory::parallel_safe(self.manifest)
            || self.manifest.files.keys().any(|p| !p.is_ascii())
        {
            1
        } else {
            FILES_AT_ONCE
        };
        self.download_at_once(concurrency, files, progress).await
    }

    async fn download_at_once(
        &self,
        at_once: usize,
        files: Vec<(String, u64)>,
        progress: &Progress<'_>,
    ) -> Result<PatchResult, String> {
        let mut result = PatchResult::default();
        let (large, small): (Vec<_>, Vec<_>) =
            files.into_iter().partition(|(_, size)| *size >= LARGE_FILE);
        #[cfg(windows)]
        {
            let mut sizes: Vec<_> = small.iter().map(|(_, size)| *size).collect();
            sizes.sort_unstable_by(|a, b| b.cmp(a));
            let reserve: u64 = sizes.into_iter().take(at_once).sum();
            crate::utils::check_space(self.game_folder, reserve)?;
        }
        for (files, concurrent) in [(small, at_once), (large, 1)] {
            let mut running = futures_util::stream::iter(files)
                .map(|(rel_path, size)| async move {
                    let updated = self.file(&rel_path, size, progress).await?;
                    Ok::<_, String>((rel_path, updated))
                })
                .buffer_unordered(concurrent);
            // No detached workers: any error/cancellation drops active futures and TempPaths.
            while let Some(done) = running.next().await {
                let (rel_path, updated) = done?;
                if updated {
                    result.repaired.push(rel_path);
                } else {
                    result.skipped.push(rel_path);
                }
            }
        }
        progress.finish();
        Ok(result)
    }

    async fn file(
        &self,
        rel_path: &str,
        size: u64,
        progress: &Progress<'_>,
    ) -> Result<bool, String> {
        if self.cancel.is_cancelled() {
            return Err("CANCELLED".into());
        }
        let target = inventory::file(self.game_folder, rel_path)?;
        let staged = S2AppProfile::stage_patch(&target)?;
        #[cfg(windows)]
        if let Some(parent) = target.parent() {
            crate::utils::check_space(parent, size)?;
        }
        if !self
            .full_to_stage(rel_path, size, &staged, progress)
            .await?
        {
            return Ok(false);
        }
        if self.cancel.is_cancelled() {
            return Err("CANCELLED".into());
        }
        // Recheck destination type/path before our atomic replacement.
        let target = inventory::file(self.game_folder, rel_path)?;
        S2AppProfile::commit_patch(staged, &target)?;
        Ok(true)
    }

    /// Also used by the original, sequential archive fallback. A caller owns
    /// the stage and may only commit it after this returns true.
    pub(super) async fn full_to_stage(
        &self,
        rel_path: &str,
        size: u64,
        stage: &Path,
        progress: &Progress<'_>,
    ) -> Result<bool, String> {
        let retry = self.pinned && retryable_base(self.base_url);
        for attempt in 0..=1 {
            match self.full_attempt(rel_path,size,stage,progress).await {
                Ok(value) => return Ok(value),
                Err(error) if retry && attempt==0 && error.retry_after.is_some() => {
                    // Only a typed transient network/status failure retries.
                    // The next request truncates this unverified staging file.
                    progress.retry_received(error.received)?;
                    log::warn!("[stable_patch] retrying immutable file {rel_path} received_bytes={}",error.received);
                    retry_wait(self.cancel,error.retry_after.unwrap()).await?;
                }
                Err(error) => return Err(error.message),
            }
        }
        unreachable!()
    }

    async fn full_attempt(
        &self, rel_path:&str, size:u64, stage:&Path, progress:&Progress<'_>,
    ) -> Result<bool, AttemptError> {
        let url = format!("{}{}", self.base_url, rel_path.replace('\\', "/"));
        let expected=reqwest::Url::parse(&url).map_err(|e| format!("Invalid download URL: {e}"))?;
        let resp=read_attempt(self.cancel,self.client.get(expected.clone()).send(),&expected,false,0).await?;
        let exact=resp.url()==&expected;
        if !resp.status().is_success() {
            let code=resp.status().as_u16();
            if exact {
                if let Some(delay)=retry_status(code,resp.headers()) {
                    return Err(AttemptError::transient(format!("Download failed with HTTP {code} for {url}."),0,delay));
                }
            }
            let code = resp.status().as_u16();
            if (400..500).contains(&code) {
                if self.pinned {
                    return Err(format!("FILE_UNAVAILABLE:{code}:{url}").into());
                }
                eprintln!("[patch_update] Skipping unavailable file {rel_path} ({code})");
                progress.skipped(size, 0)?;
                return Ok(false);
            }
            return Err(format!("Download failed with HTTP {code} for {url}.").into());
        }

        let declared = resp.content_length();
        let mut stream = resp.bytes_stream();
        let mut file = File::create(stage).map_err(|e| crate::utils::enrich_io_error(&format!("Cannot stage {rel_path}."),&e))?;
        let mut received = 0u64;
        loop {
            let next=read_attempt(self.cancel,async {stream.next().await.transpose()},&expected,exact,received).await?;
            let Some(bytes)=next else { break };
            received = received
                .checked_add(bytes.len() as u64)
                .ok_or("Invalid download size")?;
            progress.add(bytes.len() as u64)?;
            // Never write more than the exact manifest size, even for an unpinned release.
            if received > size {
                break;
            }
            file.write_all(&bytes)
                .map_err(|e| crate::utils::enrich_io_error(&format!("Cannot write {rel_path}."),&e))?;
        }
        drop(file);
        if self.cancel.is_cancelled() {
            return Err("CANCELLED".into());
        }
        if received <= size && declared.is_some_and(|n| n != received) {
            if exact && declared==Some(size) && received<size {
                return Err(AttemptError::transient("Download interrupted. The response ended before the file was downloaded.".into(),received,Duration::from_millis(250)));
            }
            return Err("The response ended before the file was downloaded.".into());
        }
        let matches = received == size
            && S2AppProfile::sha256_file_with_cancel(stage, Some(self.cancel))? == self.manifest.files[rel_path].sha256;
        if !matches {
            if self.pinned {
                return Err(format!(
                    "Snapshot file failed SHA-256 verification: {rel_path}"
                ).into());
            }
            eprintln!("[patch_update] Skipping size or hash mismatch for {rel_path}");
            progress.skipped(size, received)?;
            return Ok(false);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::{
        collections::HashMap,
        fs,
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        },
    };

    /// What the server does with one file instead of sending it correctly.
    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        Missing,
        WrongBytes,
        Oversize,
        Undersize,
        CutOff,
        Stall,
        ServiceOnce,
        CutOffOnce,
        ServiceAlways,
    }

    #[derive(Default)]
    struct Seen {
        connections: AtomicUsize,
        requests: AtomicUsize,
        running: AtomicUsize,
        most: AtomicUsize,
        beside_large: AtomicUsize,
        fault_hits: AtomicUsize,
    }

    struct Fixture {
        dir: tempfile::TempDir,
        files: Arc<HashMap<String, Vec<u8>>>,
        manifest: Manifest,
        url: String,
        seen: Arc<Seen>,
        stop: Arc<AtomicBool>,
        server: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(server) = self.server.take() {
                let _ = server.join();
            }
        }
    }

    impl Fixture {
        /// 60 small files and 2 large ones, on a server that keeps connections open.
        fn new(delay: u64, fault: Option<(&'static str, Fault)>) -> Self {
            let mut files: HashMap<_, _> = (0..60)
                .map(|i| {
                    (
                        format!("game/folder {}/file{i}.dds", i % 7),
                        vec![i as u8; 1000 + i * 700],
                    )
                })
                .collect();
            for i in 1..3u8 {
                files.insert(
                    format!("game/large{i}.s2z"),
                    vec![i; LARGE_FILE as usize + 9],
                );
            }
            let json: serde_json::Map<_, _> = files
                .iter()
                .map(|(name, data)| {
                    (
                        name.clone(),
                        serde_json::json!({
                            "size": data.len(), "sha256": hex::encode(Sha256::digest(data)),
                        }),
                    )
                })
                .collect();
            let manifest =
                serde_json::from_value(serde_json::json!({ "version": "2.2.6.0", "files": json }))
                    .unwrap();
            let (files, seen) = (Arc::new(files), Arc::new(Seen::default()));
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/files/", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let (served, counts, stops) = (files.clone(), seen.clone(), stop.clone());
            let server = std::thread::spawn(move || {
                let mut handlers = Vec::new();
                while !stops.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let (served, counts, stops) =
                                (served.clone(), counts.clone(), stops.clone());
                            counts.connections.fetch_add(1, Ordering::SeqCst);
                            // Windows accept inherits the listener's nonblocking mode.
                            // A fixture must wait for the real request, not drop on WouldBlock.
                            stream.set_nonblocking(false).unwrap();
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                            handlers.push(std::thread::spawn(move || {
                                while !stops.load(Ordering::SeqCst)
                                    && serve(&stream, &served, &counts, delay, fault).is_some()
                                {
                                }
                            }));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5))
                        }
                        Err(_) => break,
                    }
                }
                for handler in handlers {
                    let _ = handler.join();
                }
            });
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("game")).unwrap();
            fs::write(dir.path().join("game/large1.s2z"), b"old").unwrap();
            Self {
                dir,
                files,
                manifest,
                url,
                seen,
                stop,
                server: Some(server),
            }
        }

        fn run(
            &self,
            at_once: usize,
            pinned: bool,
            cancel: &CancelToken,
        ) -> (Result<PatchResult, String>, Vec<(u64, u64)>) {
            let reports = Mutex::new(Vec::new());
            let report = |current, total| reports.lock().unwrap().push((current, total));
            let client = reqwest::Client::builder()
                .no_proxy()
                .read_timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            let patch = Patch {
                client: &client,
                game_folder: self.dir.path(),
                base_url: &self.url,
                manifest: &self.manifest,
                pinned,
                cancel,
            };
            let list = self
                .manifest
                .files
                .iter()
                .map(|(name, f)| (name.clone(), f.size))
                .collect();
            let total = self.manifest.files.values().map(|f| f.size).sum();
            let progress = Progress::new(&report, 0, total);
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(patch.download_at_once(at_once, list, &progress));
            (result, reports.into_inner().unwrap())
        }

        /// Every file on disk is complete, except for the old one. No staged copies are left.
        fn installed(&self) -> usize {
            fn walk(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        walk(&path, found)
                    } else {
                        found.push(path)
                    }
                }
            }
            let mut found = Vec::new();
            walk(self.dir.path(), &mut found);
            found
                .iter()
                .filter(|path| {
                    let name = path
                        .strip_prefix(self.dir.path())
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .replace('\\', "/");
                    let data = fs::read(path).unwrap();
                    assert!(
                        self.files.get(&name).is_some_and(|f| *f == data) || data == b"old",
                        "{name}"
                    );
                    data != b"old"
                })
                .count()
        }
    }

    fn serve(
        mut stream: &TcpStream,
        files: &HashMap<String, Vec<u8>>,
        seen: &Seen,
        delay: u64,
        fault: Option<(&str, Fault)>,
    ) -> Option<()> {
        let mut lines = BufReader::new(stream).lines();
        let first = lines.next()?.ok()?;
        while !lines.next()?.ok()?.is_empty() {}
        let name = first
            .split(' ')
            .nth(1)?
            .strip_prefix("/files/")?
            .replace("%20", " ");
        seen.requests.fetch_add(1, Ordering::SeqCst);
        let running = seen.running.fetch_add(1, Ordering::SeqCst) + 1;
        seen.most.fetch_max(running, Ordering::SeqCst);
        if name.contains("large") {
            seen.beside_large.fetch_max(running - 1, Ordering::SeqCst);
        }
        std::thread::sleep(Duration::from_millis(delay));
        seen.running.fetch_sub(1, Ordering::SeqCst);
        let mut fault = fault
            .filter(|(file, _)| *file == name)
            .map(|(_, fault)| fault);
        if let Some(f) = fault {
            let hit = seen.fault_hits.fetch_add(1,Ordering::SeqCst);
            fault=match f {
                Fault::ServiceOnce | Fault::CutOffOnce if hit>0 => None,
                _ => Some(f),
            };
        }
        if matches!(fault,Some(Fault::ServiceOnce | Fault::ServiceAlways)) {
            return stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n").ok();
        }
        if fault == Some(Fault::Missing) {
            return stream
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                .ok();
        }
        let mut data = files.get(&name)?.clone();
        if fault == Some(Fault::WrongBytes) {
            data[10] ^= 1;
        }
        if fault == Some(Fault::Oversize) {
            data.push(0xff);
        }
        if fault == Some(Fault::Undersize) {
            data.pop();
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            data.len()
        )
        .ok()?;
        if matches!(fault, Some(Fault::CutOff | Fault::CutOffOnce | Fault::Stall)) {
            stream.write_all(&data[..500]).ok()?;
            if fault == Some(Fault::Stall) {
                std::thread::sleep(Duration::from_secs(4));
            }
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return None;
        }
        stream.write_all(&data).ok()
    }

    const FILE: &str = "game/folder 3/file31.dds";

    #[test]
    fn several_at_once_give_the_same_result_as_one_by_one() {
        let total = |f: &Fixture| f.files.values().map(|d| d.len() as u64).sum::<u64>();
        let mut results = Vec::new();
        for at_once in [1, FILES_AT_ONCE] {
            let f = Fixture::new(15, None);
            let (result, reports) = f.run(at_once, true, &CancelToken::new());
            let mut result = result.unwrap();
            assert_eq!(f.installed(), 62);
            assert!(reports.windows(2).all(|w| w[0].0 <= w[1].0), "{reports:?}");
            assert_eq!(
                (reports[0], *reports.last().unwrap()),
                ((0, total(&f)), (total(&f), total(&f)))
            );
            // One request per file, on connections that are used again.
            assert_eq!(f.seen.requests.load(Ordering::SeqCst), 62);
            assert!(f.seen.connections.load(Ordering::SeqCst) > 0);
            assert!(f.seen.most.load(Ordering::SeqCst) <= at_once);
            if at_once > 1 {
                assert!(f.seen.most.load(Ordering::SeqCst) > 1);
            }
            assert_eq!(f.seen.beside_large.load(Ordering::SeqCst), 0);
            result.repaired.sort();
            results.push((result.repaired, result.skipped));
        }
        assert_eq!(results[0], results[1]);
        assert_eq!(results[0].0.len(), 62);
    }

    #[test]
    fn one_bad_file_stops_a_pinned_release_and_leaves_no_half_files() {
        for (fault, message) in [
            (Fault::Missing, "FILE_UNAVAILABLE:404:"),
            (
                Fault::WrongBytes,
                "Snapshot file failed SHA-256 verification: game/folder 3/file31.dds",
            ),
            (
                Fault::Oversize,
                "Snapshot file failed SHA-256 verification: game/folder 3/file31.dds",
            ),
            (
                Fault::Undersize,
                "Snapshot file failed SHA-256 verification: game/folder 3/file31.dds",
            ),
            (Fault::CutOff, "Download interrupted."),
            (Fault::Stall, "Download interrupted."),
        ] {
            let f = Fixture::new(5, Some((FILE, fault)));
            let error = f
                .run(FILES_AT_ONCE, true, &CancelToken::new())
                .0
                .err()
                .unwrap();
            assert!(error.starts_with(message), "{error}");
            assert!(f.installed() < 62);
            assert!(!f.dir.path().join(FILE).exists());
            if matches!(fault,Fault::Missing | Fault::WrongBytes | Fault::Oversize | Fault::Undersize) {
                assert_eq!(f.seen.fault_hits.load(Ordering::SeqCst),1,"don't retry unavailable/invalid content");
            }
        }
    }

    #[test]
    fn one_transient_response_is_retried_with_truthful_bytes() {
        for fault in [Fault::ServiceOnce,Fault::CutOffOnce] {
            let f=Fixture::new(0,Some((FILE,fault)));
            let (result,reports)=f.run(FILES_AT_ONCE,true,&CancelToken::new());
            assert!(result.is_ok(),"{result:?}");
            assert_eq!(f.installed(),62);
            assert_eq!(f.seen.fault_hits.load(Ordering::SeqCst),2);
            assert_eq!(f.seen.requests.load(Ordering::SeqCst),63);
            let all=f.files.values().map(|d|d.len() as u64).sum::<u64>();
            let (actual,total)=*reports.last().unwrap();
            assert_eq!(actual,total);
            if fault==Fault::ServiceOnce {assert_eq!(actual,all);} else {assert!(actual>all && actual<=all+500);}
        }
        let f=Fixture::new(0,Some((FILE,Fault::ServiceAlways)));
        assert!(f.run(FILES_AT_ONCE,true,&CancelToken::new()).0.is_err());
        assert_eq!(f.seen.fault_hits.load(Ordering::SeqCst),2,"bounded attempts");
        assert!(!f.dir.path().join(FILE).exists());
        let f=Fixture::new(0,Some((FILE,Fault::ServiceOnce)));
        assert!(f.run(FILES_AT_ONCE,false,&CancelToken::new()).0.is_err());
        assert_eq!(f.seen.fault_hits.load(Ordering::SeqCst),1,"legacy mutable requests never retried");
    }

    #[test]
    fn retry_scope_and_server_backoff_are_exact() {
        assert!(retryable_base("https://masterserver1.talesofnewerth.com/wb6/i686/releases/latest/123-1/files/"));
        for base in ["https://example.com/wb6/i686/releases/latest/123-1/files/","https://masterserver1.talesofnewerth.com/wb6/i686/latest/files/","https://masterserver1.talesofnewerth.com/wb6/i686/releases/beta/123-1/files/"] {
            assert!(!retryable_base(base));
        }
        let mut headers=reqwest::header::HeaderMap::new();
        assert!(retry_status(503,&headers).is_some());
        assert!(retry_status(404,&headers).is_none());
        headers.insert(reqwest::header::RETRY_AFTER,"3".parse().unwrap());
        assert!(retry_status(429,&headers).is_none());
        headers.insert(reqwest::header::RETRY_AFTER,"1".parse().unwrap());
        assert_eq!(retry_status(429,&headers),Some(Duration::from_secs(1)));
    }

    #[test]
    fn an_unpinned_release_skips_a_bad_file_and_finishes_the_others() {
        for fault in [
            Fault::Missing,
            Fault::WrongBytes,
            Fault::Oversize,
            Fault::Undersize,
        ] {
            let f = Fixture::new(0, Some((FILE, fault)));
            let (result, reports) = f.run(FILES_AT_ONCE, false, &CancelToken::new());
            assert_eq!(result.unwrap().skipped, [FILE]);
            assert_eq!(f.installed(), 61);
            let all = f.files.values().map(|d| d.len() as u64).sum::<u64>();
            let actual = match fault {
                Fault::Missing => all - f.files[FILE].len() as u64,
                Fault::Oversize => all + 1,
                Fault::Undersize => all - 1,
                _ => all,
            };
            assert_eq!(*reports.last().unwrap(), (actual, actual));
        }
    }

    #[test]
    fn cancel_stops_all_running_files_and_the_next_try_completes() {
        let f = Fixture::new(150, None);
        let cancel = CancelToken::new();
        let token = cancel.clone();
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            token.cancel();
            Instant::now()
        });
        assert_eq!(
            f.run(FILES_AT_ONCE, true, &cancel).0.err().unwrap(),
            "CANCELLED"
        );
        assert!(timer.join().unwrap().elapsed() < Duration::from_secs(3));
        let installed = f.installed();
        assert!(installed < 60, "{installed}");
        assert_eq!(
            fs::read(f.dir.path().join("game/large1.s2z")).unwrap(),
            b"old"
        );
        cancel.reset();
        f.run(FILES_AT_ONCE, true, &cancel).0.unwrap();
        assert_eq!(f.installed(), 62);
    }

    #[test]
    fn archive_metadata_and_skips_preserve_real_progress() {
        let reports = Mutex::new(Vec::new());
        let report = |n, t| reports.lock().unwrap().push((n, t));
        let p = Progress::new(&report, 40, 140);
        p.add(20).unwrap();
        p.skipped(30, 0).unwrap();
        p.add(50).unwrap();
        assert_eq!(p.finish(), (110, 110)); // 40 metadata + 20 + 50 actual bytes
        let final_report = |n, t| reports.lock().unwrap().push((n, t));
        let fallback = Progress::new(&final_report, 110, 210);
        fallback.add(100).unwrap();
        assert_eq!(fallback.finish(), (210, 210));
        assert!(reports.lock().unwrap().windows(2).all(|w| w[0].0 <= w[1].0));
    }
}
