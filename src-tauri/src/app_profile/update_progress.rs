//! Launcher-side reader for the signed beta helper. Everything in this module
//! is advisory. Only process success and the installed receipt finish a task.
use std::{
    collections::HashMap,
    fs,
    io::{self, BufRead, BufReader},
    path::Path,
    process::{Child, Output},
    sync::mpsc,
    time::Duration,
};

pub(super) const MAX_SAFE_JS_INTEGER: u64 = (1u64 << 53) - 1;

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Event {
    state: &'static str,
    // Only real network payload uses downloading, and has no updateStep.
    #[serde(skip_serializing_if = "Option::is_none")]
    update_step: Option<&'static str>,
    current: u64,
    total: u64,
    file_index: u64,
    file_count: u64,
    file_name: String,
    downloaded_bytes: u64,
    staged_bytes: u64,
    read_bytes: u64,
    can_cancel: bool,
}

impl Event {
    fn local(step: &'static str, current: u64, total: u64) -> Self {
        let state = match step {
            "release" | "checking" | "reading" => "checking",
            "verifying" => "verifying",
            "applying" | "recovering" | "cleanup" | "finishing" => "installing",
            _ => "pending",
        };
        Self {
            state,
            update_step: Some(step),
            current,
            total,
            ..Self::default()
        }
    }

    // Stable ZIP reconstruction uses the same truthful local-work display.
    // Do not treat bytes copied from the existing archive as network transfer.
    pub(super) fn stable_archive_work(step: &'static str, current: u64, total: u64,
        received: u64, index: u64, count: u64) -> Self {
        Self {
            file_name: "resources0.s2z".into(),
            file_index: index,
            file_count: count,
            downloaded_bytes: received,
            can_cancel: true,
            ..Self::local(step, current, total)
        }
    }

    pub(super) fn stable_inventory_check(current: u64, total: u64, read_bytes: u64) -> Self {
        Self {
            read_bytes,
            can_cancel: true,
            ..Self::local("checking", current, total)
        }
    }

    pub fn starting() -> Self {
        Self::local("starting", 0, 0)
    }

    // work STEP CURRENT TOTAL INDEX COUNT [BASENAME WITH SPACES]
    fn work(line: &str) -> Option<Self> {
        let mut fields = line.splitn(6, ' ');
        let step = fields.next()?;
        let (current, total) = counters(fields.next()?, fields.next()?)?;
        if total == 0 && current != 0 {
            return None;
        }
        let (index, count) = counters(fields.next()?, fields.next()?)?;
        let name = fields.next().unwrap_or_default();
        match step {
            "reading" | "rebuilding" | "verifying" | "saving" => {
                if index == 0
                    || count == 0
                    || (step == "saving") != (total == 0)
                    || name.is_empty()
                    || name.len() > 1024
                    || name.contains(['/', '\\', ':'])
                    || name.chars().any(char::is_control)
                {
                    return None;
                }
                let step = match step {
                    "reading" => "reading",
                    "rebuilding" => "rebuilding",
                    "saving" => "saving",
                    _ => "verifying",
                };
                Some(Self {
                    file_index: index,
                    file_count: count,
                    file_name: name.into(),
                    ..Self::local(step, current, total)
                })
            }
            _ if index != 0 || count != 0 || !name.is_empty() => None,
            "release" if current == 0 && total == 0 => Some(Self::local("release", 0, 0)),
            "applying" => Some(Self::local("applying", current, total)),
            "recovering" => Some(Self::local("recovering", current, total)),
            "cleanup" => Some(Self::local("cleanup", current, total)),
            "finishing" if current == 0 && total == 0 => Some(Self::local("finishing", 0, 0)),
            _ => None,
        }
    }
}

fn counters(current: &str, total: &str) -> Option<(u64, u64)> {
    let (current, total) = (current.parse().ok()?, total.parse().ok()?);
    (current <= MAX_SAFE_JS_INTEGER
        && total <= MAX_SAFE_JS_INTEGER
        && (total == 0 || current <= total))
        .then_some((current, total))
}

#[derive(Default)]
struct Reporter {
    detailed: bool,
    checked: bool,
    committing: bool,
    done: bool,
    staging: Option<(u64, u64)>,
    rebuilding: Option<Event>,
    received: u64,
}

impl Reporter {
    fn parse(&mut self, line: &str) -> Option<Event> {
        if self.done {
            return None;
        }
        if line == "done" {
            self.done = true;
            return Some(Event::local("finishing", 0, 0));
        }
        if let Some(fields) = line.strip_prefix("work ") {
            let mut event = Event::work(fields)?;
            // Past the live-file boundary accept only transaction telemetry.
            if self.committing && event.state != "installing" {
                return None;
            }
            self.detailed = true;
            if event.update_step == Some("rebuilding") {
                event.downloaded_bytes = self.received;
                self.rebuilding = Some(event.clone());
            } else {
                self.rebuilding = None;
            }
            return Some(event);
        }
        if self.committing {
            return None;
        }
        if line == "committing" {
            self.committing = true;
            return Some(Event::local("applying", 0, 0));
        }
        if line == "preparing" {
            // A transport pause for a local copy isn't a new update stage.
            if self.rebuilding.is_some() {
                return None;
            }
            if let Some((i, total)) = self.staging {
                return Some(Event::local("staging", i, total));
            }
            return Some(Event::local(
                if self.checked { "preparing" } else { "release" },
                0,
                0,
            ));
        }
        if line.starts_with("file ") {
            self.rebuilding = None;
            // Old helpers name a changed file only *after* staging it.
            let (i, total) = self.staging.take()?;
            return Some(Event::local("staging", i + 1, total));
        }
        let mut fields = line.split_whitespace();
        let step = fields.next()?;
        let (current, total) = counters(fields.next()?, fields.next()?)?;
        if fields.next().is_some() {
            return None;
        }
        match step {
            "checking" if total > 0 => {
                self.checked = true;
                Some(Event::local("checking", current, total))
            }
            "staging" if current < total => {
                self.checked = true;
                self.staging = Some((current, total));
                self.rebuilding = None;
                Some(Event::local("staging", current, total))
            }
            "downloading" => {
                self.received = current;
                if let Some(event) = &mut self.rebuilding {
                    // A single archive can alternate between disk and network
                    // thousands of times. Keep its bar and show both counters.
                    event.downloaded_bytes = current;
                    return Some(event.clone());
                }
                Some(Event {
                    state: "downloading",
                    current,
                    total,
                    ..Event::default()
                })
            }
            _ => None,
        }
    }
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

/// A read-only hint for pre-telemetry helpers and older Windows installers.
/// Never derive an update percentage from the size of a full installation.
pub(super) fn staged_bytes(root: &Path, slots: Option<&HashMap<String, u64>>) -> Option<u64> {
    let state = root.join(".s2-update");
    match state.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(0),
        Ok(m) if m.is_dir() && !is_link(&m) => {}
        _ => return None,
    }
    let mut total = 0u64;
    for entry in fs::read_dir(state).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let Some(key) = name.to_str().and_then(|s| s.strip_suffix(".new")) else {
            continue;
        };
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let limit = match slots {
            Some(plan) => match plan.get(key) {
                Some(&size) => size,
                None => continue,
            },
            None => u64::MAX,
        };
        let meta = entry.path().symlink_metadata().ok()?;
        if meta.is_file() && !is_link(&meta) {
            total = total.checked_add(meta.len().min(limit))?;
        }
    }
    (total <= MAX_SAFE_JS_INTEGER).then_some(total)
}

// Read activity is an optional hint from our own updater process. The OS
// can include reads from caches and devices. Never treat these bytes as
// network payload, completed output, or a fraction of the installation.
#[cfg(windows)]
fn read_counter(child: &Child) -> impl Fn() -> Option<u64> {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use windows_sys::Win32::System::Threading::{GetProcessIoCounters, IO_COUNTERS};

    // The waiter owns the Child. Keep a separate handle to that exact process.
    let handle = child.as_handle().try_clone_to_owned().ok();
    move || {
        let process = handle.as_ref()?.as_raw_handle();
        let mut counters = IO_COUNTERS::default();
        // SAFETY: the process handle remains owned by this closure and the
        // system call writes only to the supplied IO_COUNTERS for this call.
        let ok = unsafe { GetProcessIoCounters(process, &mut counters) };
        (ok != 0).then_some(counters.ReadTransferCount)
    }
}

#[cfg(target_os = "linux")]
fn read_counter(child: &Child) -> impl Fn() -> Option<u64> {
    use std::os::unix::fs::FileExt;

    // Open once to avoid observing a reused PID. Some systems restrict procfs.
    let io = fs::File::open(format!("/proc/{}/io", child.id())).ok();
    move || {
        let mut buf = [0; 1024];
        let len = io.as_ref()?.read_at(&mut buf, 0).ok()?;
        std::str::from_utf8(&buf[..len])
            .ok()?
            .lines()
            .find_map(|s| s.strip_prefix("rchar:"))?
            .trim()
            .parse()
            .ok()
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn read_counter(_: &Child) -> impl Fn() -> Option<u64> {
    || None
}

fn observe(
    root: &Path,
    reads: impl Fn() -> Option<u64>,
    mut read: impl FnMut() -> Result<String, mpsc::RecvTimeoutError>,
    mut emit: impl FnMut(Event),
) -> Vec<String> {
    let mut reporter = Reporter::default();
    let mut repaired = Vec::new();
    let mut previous = Event::starting();
    let mut baseline = None;
    let mut growth = 0;
    let mut quiet_sample = None;
    let mut read_base = None;
    loop {
        let mut event = match read() {
            Ok(line) => {
                if let Some(name) = line.strip_prefix("file ") {
                    repaired.push(name.to_owned());
                }
                let Some(event) = reporter.parse(&line) else {
                    continue;
                };
                quiet_sample = None;
                read_base = None;
                if !reporter.detailed
                    && baseline.is_none()
                    && matches!(event.update_step, Some("checking" | "staging"))
                {
                    baseline = staged_bytes(root, None);
                }
                event
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if reporter.detailed || reporter.committing || reporter.done {
                    continue;
                }
                let mut local = if let Some((i, total)) = reporter.staging {
                    if let Some(bytes) = baseline
                        .and_then(|start| staged_bytes(root, None).map(|n| n.saturating_sub(start)))
                    {
                        // A .27 range can be followed by silent local copying.
                        // Require two samples showing growth before displacing
                        // the network state, so we don't hide a stalled request.
                        if previous.state == "downloading"
                            && quiet_sample.replace(bytes).is_none_or(|last| bytes <= last)
                        {
                            continue;
                        }
                        growth = bytes;
                    } else if previous.state == "downloading" {
                        continue;
                    }
                    Event::local("staging", i, total)
                } else if previous.update_step == Some("checking")
                    && previous.current < previous.total
                {
                    Event::local("checking", previous.current, previous.total)
                } else {
                    continue;
                };

                // Old helpers read archives before writing and hash them again
                // afterwards. When output isn't growing, show observed reads
                // during this quiet spell, without guessing the operation.
                if growth != previous.staged_bytes {
                    read_base = None;
                } else if let Some(n) = reads() {
                    let delta = n.saturating_sub(*read_base.get_or_insert(n));
                    if (256 * 1024..=MAX_SAFE_JS_INTEGER).contains(&delta) {
                        local.read_bytes = delta;
                    }
                }
                local
            }
        };
        if !reporter.detailed && event.update_step == Some("staging") {
            event.staged_bytes = growth;
            event.downloaded_bytes = reporter.received;
        }
        if event != previous {
            emit(event.clone());
            previous = event;
        }
    }
    repaired
}

/// Drain both pipes concurrently, even when the helper produces no stdout
/// for several minutes. All observers stop before the caller checks the receipt.
pub(super) fn follow(
    root: &Path,
    mut child: Child,
    emit: impl FnMut(Event),
) -> io::Result<(Output, Vec<String>)> {
    let reads = read_counter(&child);
    let stdout = child.stdout.take().expect("updater stdout is piped");
    let (sender, receiver) = mpsc::sync_channel(64);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let result = scope.spawn(move || child.wait_with_output());
        let repaired = observe(
            root,
            reads,
            || receiver.recv_timeout(Duration::from_millis(750)),
            emit,
        );
        Ok((result.join().expect("waiting for updater")?, repaired))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_helpers_report_files_and_keep_their_place_through_network_events() {
        let mut p = Reporter::default();
        assert_eq!(p.parse("preparing"), Some(Event::local("release", 0, 0)));
        assert_eq!(
            p.parse("checking 32 952"),
            Some(Event::local("checking", 32, 952))
        );
        let stage = Event::local("staging", 10, 31);
        assert_eq!(p.parse("staging 10 31"), Some(stage.clone()));
        let network = p.parse("downloading 175 0").unwrap();
        assert_eq!(
            (network.state, network.current, network.total),
            ("downloading", 175, 0)
        );
        assert!(!network.can_cancel);
        assert!(serde_json::to_value(network)
            .unwrap()
            .get("updateStep")
            .is_none());
        assert_eq!(p.parse("downloading 177 173"), None);
        assert_eq!(p.parse("preparing"), Some(stage));
        assert_eq!(
            p.parse("file game/resources0.s2z"),
            Some(Event::local("staging", 11, 31))
        );
        assert_eq!(p.parse("file repeated"), None);
        assert_eq!(p.parse("preparing"), Some(Event::local("preparing", 0, 0)));
        assert_eq!(p.parse("committing"), Some(Event::local("applying", 0, 0)));
        assert_eq!(p.parse("downloading 0 8"), None);
        assert_eq!(p.parse("work verifying 1 2 1 1 test"), None);
        assert_eq!(p.parse("done"), Some(Event::local("finishing", 0, 0)));
        assert_eq!(p.parse("work applying 1 2 0 0"), None);
    }

    #[test]
    fn archive_work_and_network_payload_remain_distinct() {
        let mut p = Reporter::default();
        p.parse("work release 0 0 0 0 ");
        p.parse("staging 10 31");
        p.parse("downloading 763 0");
        let event = p
            .parse("work reading 500 1000 11 31 large pack.s2z")
            .unwrap();
        assert_eq!(event.file_name, "large pack.s2z");
        assert_eq!((event.file_index, event.file_count), (11, 31));
        let partial = p
            .parse("work rebuilding 800 2000 11 31 large pack.s2z")
            .unwrap();
        assert_eq!(partial.downloaded_bytes, 763);
        let combined = p.parse("downloading 1000 0").unwrap();
        assert_eq!(combined.update_step, Some("rebuilding"));
        assert_eq!((combined.current, combined.total), (800, 2000));
        assert_eq!(combined.downloaded_bytes, 1000);
        assert_eq!(p.parse("preparing"), None);
        let payload = serde_json::to_value(combined).unwrap();
        assert_eq!(payload["canCancel"], false);
        assert_eq!(payload["updateStep"], "rebuilding");
        assert_eq!(payload["fileCount"], 31);
        let saving = p.parse("work saving 0 0 11 31 large pack.s2z").unwrap();
        assert_eq!(saving.update_step, Some("saving"));
        assert_eq!(saving.file_name, "large pack.s2z");
        assert_eq!((saving.current, saving.total), (0, 0));
        let checked = p
            .parse("work verifying 100 2000 11 31 large pack.s2z")
            .unwrap();
        assert_eq!(checked.update_step, Some("verifying"));
        assert_eq!(checked.downloaded_bytes, 0);
        p.parse("file game/large pack.s2z");
        p.parse("committing");
        assert_eq!(
            p.parse("work applying 2 7 0 0"),
            Some(Event::local("applying", 2, 7))
        );
        assert_eq!(
            p.parse("work recovering 1 7 0 0"),
            Some(Event::local("recovering", 1, 7))
        );
        assert_eq!(
            p.parse("work cleanup 1 7 0 0"),
            Some(Event::local("cleanup", 1, 7))
        );
    }

    #[test]
    fn invalid_advisory_lines_cannot_override_a_meter() {
        let mut p = Reporter::default();
        for line in [
            "staging 1 1",
            "staging 0 0",
            "checking 123 2",
            "downloading -1 0",
            "downloading 9007199254740992 0",
            "checking 2 3 extra",
            "work reading 1 2 0 0 missing",
            "work rebuilding 2 1 1 1 bad",
            "work applying 0 7 1 2 filename",
            "work applying 9 0 0 0",
            "work saving 2 2 1 1 filename",
            "work saving 0 0 0 0",
            "work reading 0 0 1 1 filename",
            "work verifying 1 3 1 1 ../test",
            "work reading 0 1 1 2 test\tfile",
            "work unknown 0 0 0 0",
        ] {
            assert_eq!(p.parse(line), None, "{line}");
        }
        assert!(!p.detailed);
    }

    #[test]
    fn legacy_staging_shows_only_observed_growth_until_commit() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let state = root.join(".s2-update");
        fs::create_dir(&state).unwrap();
        let slot = state.join(format!("{}.new", "a".repeat(64)));
        fs::write(&slot, vec![0u8; 4096]).unwrap();
        let mut writer = fs::OpenOptions::new().append(true).open(&slot).unwrap();
        let mut lines = [
            "checking 0 4",
            "staging 0 1",
            "+",
            "downloading 75 0",
            "+",
            ".",
            "+",
            "file game/pack.s2z",
            "committing",
            "+",
            "done",
        ]
        .into_iter();
        let mut events = Vec::new();
        let repaired = observe(
            root,
            || None,
            || {
                use mpsc::RecvTimeoutError::*;
                match lines.next() {
                    None => Err(Disconnected),
                    Some("+") => {
                        writer.write_all(&[1u8; 512]).unwrap();
                        fs::write(state.join("extra.new"), b"irrelevant").unwrap();
                        Err(Timeout)
                    }
                    Some(".") => Err(Timeout),
                    Some(line) => Ok(line.into()),
                }
            },
            |event| events.push(event),
        );
        assert_eq!(repaired, ["game/pack.s2z"]);
        // .24 reports no network bytes. .27 can fall silent after a range.
        // Its first quiet sample or an unchanged sample must not hide a stall.
        let samples: Vec<_> = events
            .iter()
            .filter(|e| e.update_step == Some("staging"))
            .map(|e| (e.current, e.total, e.staged_bytes, e.downloaded_bytes))
            .collect();
        assert_eq!(
            samples,
            [
                (0, 1, 0, 0),
                (0, 1, 512, 0),
                (0, 1, 1536, 75),
                (1, 1, 1536, 75)
            ]
        );
        assert!(events.iter().all(|e| !e.can_cancel));
        assert_eq!(events.last().unwrap().update_step, Some("finishing"));
    }

    #[test]
    fn legacy_reads_only_count_during_silent_checks_and_staging() {
        use mpsc::RecvTimeoutError::*;
        use std::cell::Cell;
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(".s2-update");
        fs::create_dir(&state).unwrap();
        let mut lines = [
            "checking 0 2",
            ".",
            ".",
            "staging 0 1",
            ".",
            ".",
            "+",
            ".",
            ".",
            "downloading 128 0",
            ".",
            ".",
            "file pack",
            "committing",
            ".",
            "done",
        ]
        .into_iter();
        let counter = Cell::new(0u64);
        let mut events = Vec::new();
        observe(
            root.path(),
            || Some(counter.get()),
            || match lines.next() {
                None => Err(Disconnected),
                Some(sign @ ("." | "+")) => {
                    if sign == "+" {
                        fs::write(state.join(format!("{}.new", "b".repeat(64))), [0; 512]).unwrap();
                    }
                    counter.set(counter.get() + (1 << 20));
                    Err(Timeout)
                }
                Some(line) => Ok(line.into()),
            },
            |e| events.push(e),
        );
        let reads: Vec<_> = events
            .iter()
            .filter(|e| e.read_bytes != 0)
            .map(|e| {
                (
                    e.update_step.unwrap(),
                    e.current,
                    e.total,
                    e.read_bytes,
                    e.staged_bytes,
                )
            })
            .collect();
        assert_eq!(
            reads,
            [
                ("checking", 0, 2, 1 << 20, 0),
                ("staging", 0, 1, 1 << 20, 0),
                ("staging", 0, 1, 1 << 20, 512),
            ]
        );
        let waiting = events
            .iter()
            .position(|e| e.state == "downloading")
            .unwrap();
        assert_eq!(events[waiting + 1].current, 1);
        assert!(events[waiting..].iter().all(|e| e.read_bytes == 0));
    }

    #[test]
    fn detailed_progress_takes_over_and_ignores_stale_staging_files() {
        use mpsc::RecvTimeoutError::*;
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(".s2-update");
        fs::create_dir(&state).unwrap();
        let mut lines = [
            "checking 0 3",
            "staging 0 1",
            "work rebuilding 6 12 1 1 pack.s2z",
            "+",
            "work rebuilding 12 12 1 1 pack.s2z",
            "file game/pack.s2z",
        ]
        .into_iter();
        let mut events = Vec::new();
        observe(
            root.path(),
            || None,
            || match lines.next() {
                None => Err(Disconnected),
                Some("+") => {
                    fs::write(state.join(format!("{}.new", "b".repeat(64))), vec![0; 8192])
                        .unwrap();
                    Err(Timeout)
                }
                Some(line) => Ok(line.into()),
            },
            |event| events.push(event),
        );
        assert!(events.iter().all(|event| event.staged_bytes == 0));
        assert_eq!(events.len(), 5);
        assert_eq!(events[3].update_step, Some("rebuilding"));
    }

    #[cfg(unix)]
    #[test]
    fn staging_never_follows_links() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(".s2-update");
        fs::create_dir(&state).unwrap();
        let outside = root.path().join("ignored");
        fs::write(&outside, b"irrelevant").unwrap();
        symlink(&outside, state.join(format!("{}.new", "a".repeat(64)))).unwrap();
        assert_eq!(staged_bytes(root.path(), None), Some(0));
        let other = tempfile::tempdir().unwrap();
        symlink(&state, other.path().join(".s2-update")).unwrap();
        assert_eq!(staged_bytes(other.path(), None), None);
    }
}
