//! Coordinate the single native progress stream and guard unfinished installs.
use crate::utils::CancelToken;
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

pub const REPAIR: &str = "The previous game installation or update was interrupted. Use Update or Verify Installation to finish it before playing.";
const MARKER: &str = ".s2-launcher-incomplete";
const MAGIC: &[u8] = b"Savage 2 Launcher operation v1\n";
const BUSY: &str = "Another launcher operation is running. Please wait for it to finish.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Write, Verify, Launch, Settings, LauncherUpdate, Exit,
}

#[derive(Default)]
struct Phase {
    protected: bool,
}

pub struct Operation {
    kind: Kind,
    task: Option<String>,
    phase: Mutex<Phase>,
    cancel: CancelToken,
}

impl Operation {
    pub fn token(&self) -> CancelToken { self.cancel.clone() }
    pub fn can_pause(&self) -> bool {
        self.kind == Kind::Write && !self.phase.lock().unwrap().protected
    }
    pub fn kind(&self) -> Kind { self.kind }
    pub fn protect(&self) -> Result<(), String> {
        let mut phase = self.phase.lock().unwrap();
        if self.cancel.is_cancelled() { return Err("CANCELLED".into()); }
        phase.protected = true;
        Ok(())
    }
    fn request_cancel(&self) -> bool {
        let phase = self.phase.lock().unwrap();
        if self.kind != Kind::Write || phase.protected { return false; }
        self.cancel.cancel();
        true
    }
}

pub struct Coordinator {
    active: Mutex<Weak<Operation>>,
    quitting: Mutex<bool>,
}

impl Coordinator {
    pub const fn new() -> Self {
        Self { active: Mutex::new(Weak::new()), quitting: Mutex::new(false) }
    }
    pub fn begin(&self, kind: Kind, task: Option<String>) -> Result<Arc<Operation>, String> {
        let quitting = self.quitting.lock().unwrap();
        let mut active = self.active.lock().unwrap();
        if (*quitting && kind != Kind::Exit) || active.upgrade().is_some() {
            return Err(BUSY.into());
        }
        let op = Arc::new(Operation {
            kind, task, phase: Mutex::new(Phase::default()), cancel: CancelToken::new()
        });
        *active = Arc::downgrade(&op);
        Ok(op)
    }
    pub fn current(&self) -> Option<Arc<Operation>> {
        self.active.lock().unwrap().upgrade()
    }
    pub fn cancel_task(&self, id: &str) {
        if let Some(op) = self.current() {
            if op.task.as_deref() == Some(id) { op.request_cancel(); }
        }
    }
    // A confirmation made for a previous task must never cancel a new task.
    pub fn pause_and_quit(&self, confirmed: &Weak<Operation>) -> bool {
        let mut quitting = self.quitting.lock().unwrap();
        let active = self.active.lock().unwrap();
        let Some(current) = active.upgrade() else { return false; };
        if !Weak::ptr_eq(&*active, confirmed) || !current.request_cancel() { return false; }
        *quitting = true;
        true
    }
    pub fn abort_quit(&self) { *self.quitting.lock().unwrap() = false; }
}

pub static ACTIVITY: Coordinator = Coordinator::new();

// Called immediately before a child/extraction that cannot be safely killed.
// A cloned lease holds the operation through spawn_blocking even if IPC goes away.
pub fn protect_current() -> Result<Option<Arc<Operation>>, String> {
    let operation = ACTIVITY.current();
    if let Some(op) = &operation { op.protect()?; }
    Ok(operation)
}

fn regular(meta: &fs::Metadata) -> bool {
    let result = meta.is_file() && !meta.is_symlink();
    #[cfg(windows)] {
        use std::os::windows::fs::MetadataExt;
        return result && meta.file_attributes() & 0x400 == 0;
    }
    #[cfg(not(windows))]
    result
}

fn owned_marker(path: &Path) -> Result<bool, String> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Ok(m) if regular(&m) && m.len() == MAGIC.len() as u64
            && fs::read(path).is_ok_and(|bytes| bytes == MAGIC) => Ok(true),
        _ => Err(format!("Cannot read the launcher recovery marker in {}. Check the installation folder.", path.display())),
    }
}

pub fn interrupted(root: &Path, game: &Path) -> Result<bool, String> {
    let local = owned_marker(&root.join(MARKER))?;
    let nested = if game != root { owned_marker(&game.join(MARKER))? } else { false };
    // Do not remove or modify the signed helper's own transaction/checkpoints.
    // A missing receipt is not sufficient to conclude that a transaction ended.
    Ok(local || nested || game.join(".s2-update/pending.json").try_exists().map_err(|e| e.to_string())?)
}

pub struct Recovery {
    marker: PathBuf,
    nested_marker: Option<PathBuf>,
    pub was_interrupted: bool,
}

impl Recovery {
    pub fn begin(root: &Path, game: &Path) -> Result<Self, String> {
        let was_interrupted = interrupted(root, game)?;
        let path = root.join(MARKER);
        if !owned_marker(&path)? {
            let mut file = tempfile::NamedTempFile::new_in(root)
                .map_err(|e| format!("Cannot record interrupted-install protection: {e}"))?;
            file.write_all(MAGIC).and_then(|_| file.as_file().sync_all())
                .map_err(|e| format!("Cannot persist interrupted-install protection: {e}"))?;
            file.persist_noclobber(&path).map_err(|e|format!("Cannot commit recovery marker: {e}"))?;
            sync_dir(root)?;
        }
        Ok(Self { marker: path, nested_marker: (game != root).then(|| game.join(MARKER)), was_interrupted })
    }
    // No cleanup in Drop: cancellation/error/panic/process kill leave the marker.
    // Only the successful native operation may clear it.
    pub fn completed(self) -> Result<(), String> {
        for path in self.nested_marker.into_iter().chain(std::iter::once(self.marker)) {
            if owned_marker(&path)? {
                fs::remove_file(&path).map_err(|e| format!("Cannot clear recovery marker: {e}"))?;
                sync_dir(path.parent().ok_or("Missing marker parent")?)?;
            }
        }
        Ok(())
    }
}

fn sync_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    File::open(dir).and_then(|f| f.sync_all()).map_err(|e| e.to_string())?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

// A prior helper may still be unwinding after the launcher was terminated.
// Probe the same fs2 advisory lock as the native updater/game. Never remove
// the lock file (that can give two writers different inodes on Unix).
pub fn check_native_writer(game: &Path) -> Result<(), String> {
    check_locks(game, &[".s2-update/writer.lock", ".s2-playing.lock"])
}
pub fn check_helper_writer(game: &Path) -> Result<(), String> {
    check_locks(game, &[".s2-update/writer.lock"])
}
fn check_locks(game: &Path, locks: &[&str]) -> Result<(), String> {
    for leaf in locks {
        let path = game.join(leaf);
        let meta = match path.symlink_metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("Cannot check {}: {e}", path.display())),
        };
        if !regular(&meta) { return Err(format!("Unexpected game lock: {}", path.display())); }
        let file = OpenOptions::new().read(true).write(true).open(&path)
            .map_err(|e| format!("Cannot inspect game updater lock: {e}"))?;
        FileExt::try_lock_exclusive(&file)
            .map_err(|_| "The game or its updater is still running. Let it finish, then retry.".to_owned())?;
        FileExt::unlock(&file).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_cancel_has_exact_owner_and_no_reset_race() {
        let c = Coordinator::new();
        let old = c.begin(Kind::Write, Some("old".into())).unwrap();
        assert!(c.begin(Kind::Write, Some("new".into())).is_err());
        assert!(c.begin(Kind::LauncherUpdate, None).is_err());
        assert!(c.begin(Kind::Launch, None).is_err());
        c.cancel_task("new");
        assert!(!old.token().is_cancelled());
        c.cancel_task("old");
        assert!(old.token().is_cancelled());
        drop(old);
        let new = c.begin(Kind::Write, Some("new".into())).unwrap();
        c.cancel_task("old"); // delayed IPC from old task
        assert!(!new.token().is_cancelled());
    }

    #[test]
    fn pause_quit_never_cancels_another_or_during_protected_phase() {
        let c = Coordinator::new();
        let old = c.begin(Kind::Write, Some("old".into())).unwrap();
        let confirmation = Arc::downgrade(&old);
        drop(old);
        let current = c.begin(Kind::Write, None).unwrap();
        assert!(!c.pause_and_quit(&confirmation));
        assert!(!current.token().is_cancelled());
        let confirmation = Arc::downgrade(&current);
        current.protect().unwrap();
        assert!(!c.pause_and_quit(&confirmation));
        drop(current);
        let download = c.begin(Kind::Write, None).unwrap();
        assert!(c.pause_and_quit(&Arc::downgrade(&download)));
        assert!(download.token().is_cancelled());
        drop(download);
        assert!(c.begin(Kind::Write, None).is_err());
        assert!(c.begin(Kind::Exit, None).is_ok());
        c.abort_quit();
        assert!(c.begin(Kind::Write, None).is_ok());
    }

    #[test]
    fn interrupted_mixed_install_only_success_or_repair_clears_marker() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::write(root.join("savage2.exe"), b"old").unwrap();
        fs::write(root.join("asset"), b"old assets").unwrap();
        let attempt = Recovery::begin(root, root).unwrap();
        assert!(!attempt.was_interrupted);
        fs::write(root.join("savage2.exe"), b"new").unwrap();
        drop(attempt); // simulates lost IPC/quit/crash before remaining files
        assert!(interrupted(root, root).unwrap());
        assert_eq!(fs::read(root.join("asset")).unwrap(), b"old assets");
        let retry = Recovery::begin(root, root).unwrap();
        assert!(retry.was_interrupted);
        fs::write(root.join("asset"), b"new assets").unwrap();
        retry.completed().unwrap();
        assert!(!interrupted(root, root).unwrap());
    }

    #[test]
    fn pending_beta_state_and_other_user_files_remain_intact() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::create_dir(root.join(".s2-update")).unwrap();
        fs::write(root.join(".s2-update/pending.json"), b"journal").unwrap();
        fs::write(root.join(".s2-update/verified.new"), b"signed data").unwrap();
        fs::write(root.join("unrelated.tmp"), b"mine").unwrap();
        let retry = Recovery::begin(root, root).unwrap();
        assert!(retry.was_interrupted);
        retry.completed().unwrap();
        assert!(interrupted(root, root).unwrap());
        assert_eq!(fs::read(root.join(".s2-update/verified.new")).unwrap(), b"signed data");
        assert!(root.join("unrelated.tmp").exists());
    }

    #[test]
    fn mismatched_marker_and_live_native_writer_are_not_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::write(root.join(MARKER), b"unrelated").unwrap();
        assert!(Recovery::begin(root, root).is_err());
        assert_eq!(fs::read(root.join(MARKER)).unwrap(), b"unrelated");
        fs::create_dir(root.join(".s2-update")).unwrap();
        let file = File::create(root.join(".s2-update/writer.lock")).unwrap();
        FileExt::try_lock_exclusive(&file).unwrap();
        assert!(check_native_writer(root).is_err());
        drop(file);
        assert!(check_native_writer(root).is_ok());
        assert!(root.join(".s2-update/writer.lock").exists());
    }
}


const STAGE_PREFIX: &str = ".s2-launcher-download-";
const STAGE_OWNER: &str = ".owned";
const STAGE_SETUP: &str = ".setup";
const STAGE_LOCK: &str = ".lock";
const STAGE_FILES: &[&str] = &[
    STAGE_OWNER, STAGE_SETUP, STAGE_LOCK, "legacy-setup.exe", "Savage2CEInstall.exe",
    "update.tar.gz", "update.zip", "update.sig"
];

fn plain_dir(meta: &fs::Metadata) -> bool {
    let result = meta.is_dir() && !meta.is_symlink();
    #[cfg(windows)] {
        use std::os::windows::fs::MetadataExt;
        return result && meta.file_attributes() & 0x400 == 0;
    }
    #[cfg(not(windows))]
    result
}

fn owned_stage(path: &Path) -> Result<bool, String> {
    Ok(path.file_name().is_some_and(|n| n.to_string_lossy().starts_with(STAGE_PREFIX))
        && path.symlink_metadata().is_ok_and(|m| plain_dir(&m))
        && owned_marker(&path.join(STAGE_OWNER))?)
}

// Only directories created by this version, identified by a marker inside
// them, with an exact allowlisted set of ordinary files; never follow links,
// recursively erase unknown .tmp dirs, or clear signed .s2-update work.
pub fn check_stages(parent: &Path) -> Result<(), String> {
    let entries = match parent.read_dir() {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Cannot inspect previous setup downloads: {e}")),
    };
    for item in entries {
        let path = item.map_err(|e| e.to_string())?.path();
        if !owned_stage(&path)? { continue; }
        clean_stage(&path)?;
    }
    Ok(())
}

fn clean_stage(path: &Path) -> Result<(), String> {
    if !owned_stage(path)? { return Ok(()); }
    let lock_path = path.join(STAGE_LOCK);
    if !lock_path.symlink_metadata().is_ok_and(|m| regular(&m)) { return Ok(()); }
    let lock = OpenOptions::new().read(true).write(true).open(&lock_path)
        .map_err(|e| e.to_string())?;
    FileExt::try_lock_exclusive(&lock).map_err(|_| "A setup download is still running. Let it finish before retrying.".to_owned())?;
    #[cfg(windows)]
    child_setup::check(&path.join(STAGE_SETUP))?;
    #[cfg(not(windows))]
    if path.join(STAGE_SETUP).exists() {
        return Err("A previous setup may still be running. Finish that setup before retrying.".into());
    }
    let mut files = Vec::new();
    for entry in path.read_dir().map_err(|e| e.to_string())? {
        let p = entry.map_err(|e| e.to_string())?.path();
        if !p.file_name().is_some_and(|name| STAGE_FILES.iter().any(|leaf| name == std::ffi::OsStr::new(leaf)))
            || !p.symlink_metadata().is_ok_and(|meta| regular(&meta)) {
            return Ok(()); // unknown user file: preserve entire directory
        }
        if p != path.join(STAGE_OWNER) && p != lock_path { files.push(p); }
    }
    for p in files { fs::remove_file(p).map_err(|e| format!("Cannot clean abandoned setup download: {e}"))?; }
    drop(lock);
    fs::remove_file(lock_path).map_err(|e| e.to_string())?;
    fs::remove_file(path.join(STAGE_OWNER)).map_err(|e| e.to_string())?;
    fs::remove_dir(path).map_err(|e| e.to_string())?;
    Ok(())
}

pub struct OwnedStage {
    path: PathBuf,
    owner: Option<File>,
}
impl OwnedStage {
    pub fn new(parent: &Path) -> Result<Self, String> {
        check_stages(parent)?;
        let dir = tempfile::Builder::new().prefix(STAGE_PREFIX).tempdir_in(parent)
            .map_err(|e| format!("Cannot stage setup in {}: {e}", parent.display()))?;
        let mut owner = OpenOptions::new().create_new(true).read(true).write(true)
            .open(dir.path().join(STAGE_OWNER)).map_err(|e| e.to_string())?;
        owner.write_all(MAGIC).and_then(|_| owner.sync_all()).map_err(|e| e.to_string())?;
        drop(owner);
        let lock = OpenOptions::new().create_new(true).read(true).write(true)
            .open(dir.path().join(STAGE_LOCK)).map_err(|e| e.to_string())?;
        FileExt::try_lock_exclusive(&lock).map_err(|e| e.to_string())?;
        let path = dir.keep();
        Ok(Self { path, owner: Some(lock) })
    }
    pub fn path(&self) -> &Path { &self.path }
}
impl Drop for OwnedStage {
    fn drop(&mut self) {
        drop(self.owner.take());
        // On an unknown/running external installer, leave the stage and its
        // proof intact. The next launch/update will recheck, not spawn another.
        if let Err(e) = clean_stage(&self.path) { log::warn!("Setup stage kept: {e}"); }
    }
}

#[cfg(windows)]
pub mod child_setup {
    use super::*;
    use std::{ffi::c_void, mem};
    // Obtain the OS boot session's GUID. An ambiguous handoff can safely be
    // discarded after a *different* boot, not merely after an arbitrary timer.
    #[link(name="ntdll")]
    extern "system" {
        fn NtQuerySystemInformation(class:u32, out:*mut c_void, size:u32, used:*mut u32)->i32;
    }
    #[repr(C)]
    struct FileTime { lo:u32, hi:u32 }
    #[link(name="kernel32")]
    extern "system" {
        fn GetProcessId(process:isize)->u32;
        fn GetProcessTimes(process:isize, created:*mut FileTime, exited:*mut FileTime, kernel:*mut FileTime, user:*mut FileTime)->i32;
        fn OpenProcess(access:u32, inherit:i32, pid:u32)->isize;
        fn WaitForSingleObject(process:isize, timeout:u32)->u32;
        fn CloseHandle(process:isize)->i32;
        fn GetLastError()->u32;
    }
    const WAIT_OBJECT_0:u32=0;
    const WAIT_TIMEOUT:u32=258;
    const BLOCKED:&str="A previous Windows game setup may still be running. Wait for setup to finish, then retry. If the launcher was closed while starting setup and the message persists, restart Windows before retrying.";
    fn boot() -> Result<String,String> {
        // SystemBootEnvironmentInformation; the first field is BootIdentifier.
        let mut bytes=[0u64; 8];
        let status=unsafe { NtQuerySystemInformation(90,bytes.as_mut_ptr().cast(),64,std::ptr::null_mut()) };
        if status<0 || (bytes[0]==0 && bytes[1]==0) {
            return Err("Cannot identify the Windows setup session.".into());
        }
        Ok(format!("{:016x}{:016x}",bytes[0],bytes[1]))
    }
    fn created(process:isize)->Option<u64> {
        unsafe {
            let mut c:FileTime=mem::zeroed(); let mut e:FileTime=mem::zeroed();
            let mut k:FileTime=mem::zeroed(); let mut u:FileTime=mem::zeroed();
            (GetProcessTimes(process,&mut c,&mut e,&mut k,&mut u)!=0)
                .then_some((u64::from(c.hi)<<32)|u64::from(c.lo))
        }
    }
    fn record(file:&Path, contents:&str)->Result<(),String> {
        let mut tmp=tempfile::NamedTempFile::new_in(file.parent().ok_or(BLOCKED)?).map_err(|e| e.to_string())?;
        tmp.write_all(contents.as_bytes()).and_then(|_|tmp.as_file().sync_all()).map_err(|e|e.to_string())?;
        tmp.persist(file).map_err(|e|e.to_string())?;
        Ok(())
    }
    // Only use our own installer stage; VC/DX dependencies use other storage.
    pub struct Setup {
        marker: PathBuf,
        boot: String,
    }
    impl Setup {
        pub fn before(exe:&Path)->Result<Option<Self>,String>{
            let Some(stage)=exe.parent() else { return Ok(None); };
            if !owned_stage(stage)? { return Ok(None); }
            let marker=stage.join(STAGE_SETUP);
            let boot=boot()?;
            if marker.try_exists().map_err(|e|e.to_string())? {return Err(BLOCKED.into());}
            record(&marker,&format!("{boot}\n0\n0\n"))?;
            Ok(Some(Self{marker,boot}))
        }
        pub fn started(&self, process:isize)->Result<(),String>{
            let pid=unsafe {GetProcessId(process)};
            let time=created(process).ok_or(BLOCKED)?;
            if pid==0 {return Err(BLOCKED.into());}
            record(&self.marker,&format!("{}\n{pid}\n{time}\n",self.boot))
        }
        // Called only when launch failed (no process) or its handle signalled.
        pub fn finished(&self) -> Result<(),String>{
            fs::remove_file(&self.marker).map_err(|e|e.to_string())
        }
    }
    pub fn check(marker:&Path)->Result<(),String>{
        let meta=match marker.symlink_metadata(){
            Ok(m)=>m,Err(e) if e.kind()==ErrorKind::NotFound=>return Ok(()),
            Err(_)=>return Err(BLOCKED.into()),
        };
        if !regular(&meta) || meta.len()>128 {return Err(BLOCKED.into());}
        let contents=fs::read_to_string(marker).map_err(|_|BLOCKED)?;
        let mut lines=contents.lines();
        let saved_boot=lines.next().filter(|s|s.len()==32&&s.bytes().all(|b|b.is_ascii_hexdigit())).ok_or(BLOCKED)?;
        let pid:u32=lines.next().and_then(|s|s.parse().ok()).ok_or(BLOCKED)?;
        let recorded:u64=lines.next().and_then(|s|s.parse().ok()).ok_or(BLOCKED)?;
        if lines.next().is_some(){return Err(BLOCKED.into());}
        if boot()?!=saved_boot {return Ok(());}
        if pid==0 || recorded==0 {return Err(BLOCKED.into());}
        unsafe {
            let process=OpenProcess(0x00100000|0x1000,0,pid); // SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION
            if process==0 {
                // ERROR_INVALID_PARAMETER means the PID is gone; access-denied is NOT proof.
                return if GetLastError()==87 {Ok(())} else {Err(BLOCKED.into())};
            }
            let harmless=match WaitForSingleObject(process,0){
                WAIT_OBJECT_0=>true,
                WAIT_TIMEOUT=>created(process).is_some_and(|t|t!=recorded),
                _=>false,
            };
            CloseHandle(process);
            if harmless {Ok(())} else {Err(BLOCKED.into())}
        }
    }
}

#[cfg(test)]
mod stage_tests {
    use super::*;
    #[test]
    fn stale_setup_download_is_removed_but_other_dirs_and_beta_slots_are_not() {
        let root=tempfile::tempdir().unwrap();
        let stage=OwnedStage::new(root.path()).unwrap();
        fs::write(stage.path().join("Savage2CEInstall.exe"),b"partial").unwrap();
        assert!(check_stages(root.path()).is_err());
        let path=stage.path().to_owned();
        // Forget the Rust guard but release its OS handle, as a process kill would.
        let mut stage=stage;
        drop(stage.owner.take());
        std::mem::forget(stage);
        fs::create_dir(root.path().join(".tmpOther")).unwrap();
        fs::write(root.path().join(".tmpOther/mine"),b"keep").unwrap();
        fs::create_dir(root.path().join(".s2-update")).unwrap();
        fs::write(root.path().join(".s2-update/verified.new"),b"hash").unwrap();
        check_stages(root.path()).unwrap();
        assert!(!path.exists());
        assert!(root.path().join(".tmpOther/mine").is_file());
        assert!(root.path().join(".s2-update/verified.new").is_file());
    }
    #[test]
    fn stage_with_unknown_file_is_not_recursively_erased() {
        let root=tempfile::tempdir().unwrap();
        let stage=OwnedStage::new(root.path()).unwrap();
        let path=stage.path().to_owned();
        fs::write(path.join("personal.txt"),b"mine").unwrap();
        drop(stage);
        check_stages(root.path()).unwrap();
        assert_eq!(fs::read(path.join("personal.txt")).unwrap(),b"mine");
    }
}


#[cfg(test)]
mod termination_tests {
    use super::*;
    use std::{process::{Child, Command, Stdio}, time::{Duration, Instant}};
    const CHILD_ENV: &str = "S2_LIFECYCLE_TEST_CHILD";

    #[test]
    fn fixture_worker() {
        let Some(folder)=std::env::var_os(CHILD_ENV) else {return;};
        let root=PathBuf::from(folder);
        let mode=std::env::var("S2_LIFECYCLE_TEST_MODE").unwrap();
        let _marker=Recovery::begin(&root,&root).unwrap();
        let _stage=if mode=="stable"{
            let stage=OwnedStage::new(&root).unwrap();
            fs::write(stage.path().join("update.zip"),b"partial archive").unwrap();
            fs::write(root.join("savage2.exe"),b"new-exe").unwrap();
            Some(stage)
        } else {None};
        let _writer=if mode=="beta"{
            fs::create_dir(root.join(".s2-update")).unwrap();
            let f=File::create(root.join(".s2-update/writer.lock")).unwrap();
            FileExt::try_lock_exclusive(&f).unwrap();
            fs::write(root.join(".s2-update/pending.json"),b"journal").unwrap();
            fs::write(root.join(".s2-update/verified.new"),b"verified").unwrap();
            Some(f)
        } else {None};
        fs::write(root.join("worker-ready"),b"ready").unwrap();
        std::thread::sleep(Duration::from_secs(120));
    }

    fn worker(root:&Path,mode:&str)->Child {
        let mut cmd=Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact","lifecycle::termination_tests::fixture_worker","--nocapture"])
            .env(CHILD_ENV,root).env("S2_LIFECYCLE_TEST_MODE",mode)
            .stdout(Stdio::null()).stderr(Stdio::null());
        let mut child=cmd.spawn().unwrap();
        let start=Instant::now();
        while !root.join("worker-ready").exists() {
            if child.try_wait().unwrap().is_some() || start.elapsed()>Duration::from_secs(10) {
                let _=child.kill();let _=child.wait();
                panic!("Fixture did not start");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        child
    }

    #[test]
    fn forced_stop_and_new_process_recovery_preserve_valid_files() {
        for mode in ["stable","beta"] {
            let d=tempfile::tempdir().unwrap();
            let root=d.path();
            fs::write(root.join("savage2.exe"),b"old-exe").unwrap();
            fs::write(root.join("valid-asset"),b"verified").unwrap();
            let mut child=worker(root,mode);
            assert!(interrupted(root,root).unwrap());
            if mode=="beta" {assert!(check_native_writer(root).is_err());}
            else {assert!(check_stages(root).is_err());}
            // Force-stop only our artificial process, not the actual launcher.
            child.kill().unwrap();child.wait().unwrap();
            check_native_writer(root).unwrap();
            check_stages(root).unwrap();
            assert!(interrupted(root,root).unwrap());
            assert_eq!(fs::read(root.join("valid-asset")).unwrap(),b"verified");
            if mode=="beta" {
                // Parent recovery must not destroy the helper's transaction.
                assert_eq!(fs::read(root.join(".s2-update/verified.new")).unwrap(),b"verified");
                fs::remove_file(root.join(".s2-update/pending.json")).unwrap(); // simulated helper rollback
            } else {
                assert!(!root.read_dir().unwrap().any(|e|e.unwrap().file_name().to_string_lossy().starts_with(STAGE_PREFIX)));
            }
            let resumed=Recovery::begin(root,root).unwrap();
            assert!(resumed.was_interrupted);
            resumed.completed().unwrap();
            assert!(!interrupted(root,root).unwrap());
        }
    }

    #[cfg(windows)]
    #[test]
    fn real_child_identity_blocks_stale_setup_until_that_worker_exits() {
        use std::os::windows::io::AsRawHandle;
        let d=tempfile::tempdir().unwrap();
        let root=d.path();
        let stage=OwnedStage::new(root).unwrap();
        let path=stage.path().to_owned();
        let setup=child_setup::Setup::before(&path.join("Savage2CEInstall.exe")).unwrap().unwrap();
        let marker=path.join(STAGE_SETUP);
        assert!(child_setup::check(&marker).is_err()); // unresolved spawn handoff
        let actual=tempfile::tempdir().unwrap();
        let mut child=worker(actual.path(),"stable");
        setup.started(child.as_raw_handle() as isize).unwrap();
        drop(stage); // emulate parent exit while installer still running
        assert!(path.exists());
        assert!(check_stages(root).is_err());
        child.kill().unwrap();child.wait().unwrap();
        check_stages(root).unwrap();
        assert!(!path.exists());
    }
}


#[cfg(test)]
mod transfer_tests {
    use super::*;
    use crate::utils::download;
    use sha2::{Digest, Sha256};
    use std::{io::Read, process::{Command, Stdio}, time::{Duration, Instant}};
    const SIZE:usize=100_000;
    const FIRST:usize=40_000;
    fn server(stall:bool)->(String,std::sync::mpsc::Sender<()>,std::thread::JoinHandle<String>){
        let server=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url=format!("http://{}/Savage2CEInstall.exe",server.local_addr().unwrap());
        let (release,wait)=std::sync::mpsc::channel();
        let worker=std::thread::spawn(move||{
            let (mut stream,_)=server.accept().unwrap();
            let mut request=[0u8;4096];
            let n=stream.read(&mut request).unwrap();
            let raw=String::from_utf8_lossy(&request[..n]).to_ascii_lowercase();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\nConnection: close\r\n\r\n").unwrap();
            stream.write_all(&vec![0x61; if stall{FIRST}else{SIZE}]).unwrap();
            if stall {let _=wait.recv_timeout(Duration::from_secs(10));}
            raw
        });
        (url,release,worker)
    }
    fn wait_partial(path:&Path){
        let start=Instant::now();
        while fs::metadata(path).map_or(0,|m|m.len())!=FIRST as u64 {
            assert!(start.elapsed()<Duration::from_secs(8),"expected 40% setup download");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[test]
    fn tray_pause_at_40_percent_discards_unverified_outer_installer_and_retries_from_zero(){
        let d=tempfile::tempdir().unwrap();
        let root=d.path();
        let marker=Recovery::begin(root,root).unwrap();
        let stage=OwnedStage::new(root).unwrap();
        let file=stage.path().join("Savage2CEInstall.exe");
        let c=Arc::new(Coordinator::new());
        let operation=c.begin(Kind::Write,Some("setup".into())).unwrap();
        let confirmation=Arc::downgrade(&operation);
        let (url,release,server)=server(true);
        let path=file.clone();let click=c.clone();
        let cancel=std::thread::spawn(move||{wait_partial(&path);assert!(click.pause_and_quit(&confirmation));});
        let rt=tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let token=operation.token();
        assert_eq!(rt.block_on(download(None,&url,&file,Some(&token))).unwrap_err(),"CANCELLED");
        cancel.join().unwrap();let _=release.send(());
        assert!(!server.join().unwrap().contains("range:"));
        drop(stage);drop(operation);drop(marker);
        assert!(c.begin(Kind::Exit,None).is_ok());
        assert!(interrupted(root,root).unwrap());
        assert!(!file.exists());
        let next=Recovery::begin(root,root).unwrap();
        assert!(next.was_interrupted);
        let stage=OwnedStage::new(root).unwrap();
        let file=stage.path().join("Savage2CEInstall.exe");
        let (url,_,worker)=self::server(false);
        rt.block_on(download(None,&url,&file,None)).unwrap();
        assert!(!worker.join().unwrap().contains("range:"));
        assert_eq!(Sha256::digest(fs::read(&file).unwrap()),Sha256::digest(vec![0x61;SIZE]));
        next.completed().unwrap();
    }

    #[test]
    fn outer_setup_download_worker(){
        let Some(path)=std::env::var_os("S2_LIFECYCLE_OUTER_CHILD") else{return;};
        let root=PathBuf::from(path);
        let _marker=Recovery::begin(&root,&root).unwrap();
        let stage=OwnedStage::new(&root).unwrap();
        let file=stage.path().join("Savage2CEInstall.exe");
        fs::write(root.join("download-path"),file.to_string_lossy().as_bytes()).unwrap();
        let url=std::env::var("S2_LIFECYCLE_OUTER_URL").unwrap();
        let rt=tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _=rt.block_on(download(None,&url,&file,None));
    }

    #[test]
    fn abrupt_exit_at_40_percent_outer_setup_reclaims_only_owned_partial(){
        let d=tempfile::tempdir().unwrap();
        let root=d.path();
        fs::write(root.join("user-file"),b"leave alone").unwrap();
        let (url,release,worker)=server(true);
        let mut child=Command::new(std::env::current_exe().unwrap())
            .args(["--exact","lifecycle::transfer_tests::outer_setup_download_worker"])
            .env("S2_LIFECYCLE_OUTER_CHILD",root)
            .env("S2_LIFECYCLE_OUTER_URL",url)
            .stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let start=Instant::now();
        let file=loop {
            if let Ok(path)=fs::read_to_string(root.join("download-path")) {if !path.is_empty(){break PathBuf::from(path);}}
            assert!(start.elapsed()<Duration::from_secs(6),"worker start");
            std::thread::sleep(Duration::from_millis(20));
        };
        wait_partial(&file);
        child.kill().unwrap();child.wait().unwrap();let _=release.send(());
        assert!(!worker.join().unwrap().contains("range:"));
        assert_eq!(fs::metadata(&file).unwrap().len(),FIRST as u64);
        check_stages(root).unwrap();
        assert!(!file.exists());assert!(interrupted(root,root).unwrap());
        assert_eq!(fs::read(root.join("user-file")).unwrap(),b"leave alone");
        let next=Recovery::begin(root,root).unwrap();
        let stage=OwnedStage::new(root).unwrap();
        let (url,_,worker)=server(false);
        let rt=tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let file=stage.path().join("Savage2CEInstall.exe");
        rt.block_on(download(None,&url,&file,None)).unwrap();
        assert!(!worker.join().unwrap().contains("range:"));
        assert_eq!(Sha256::digest(fs::read(&file).unwrap()),Sha256::digest(vec![0x61;SIZE]));
        next.completed().unwrap();
    }
}
