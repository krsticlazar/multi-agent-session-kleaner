//! Windows side of the update: the per-exe locks for an update and for jobs, closing the other MASKL processes of this
//! exact exe path, the rename swap with rollback, the relaunch handshake and cleanup.
//!
//! Contract with the version that is replaced:
//! - File names next to the exe: `<file name>.update-new` (staging) and `<file name>.update-old`.
//! - The relaunched process gets `--updated` and writes one line
//!   `maskl-update-started` to stdout once its window exists.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER,
        GetLastError, HANDLE, HWND, LPARAM, WAIT_OBJECT_0,
    },
    Storage::FileSystem::SYNCHRONIZE,
    System::Threading::{
        CreateMutexW, OpenMutexW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    },
    UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    },
};

use super::{CURRENT, Progress, Version};

const STARTED_LINE: &str = "maskl-update-started";
const CLOSE_WAIT: Duration = Duration::from_secs(15);
const START_WAIT: Duration = Duration::from_secs(30);

pub fn staging_path(exe: &Path) -> PathBuf {
    sibling(exe, "update-new")
}

pub fn old_path(exe: &Path) -> PathBuf {
    sibling(exe, "update-old")
}

fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_owned();
    name.push(".");
    name.push(suffix);
    exe.with_file_name(name)
}

/// The version in `maskl-<version>-windows-x86_64.exe`; `None` for any other name.
fn named_version(exe: &Path) -> Option<Version> {
    let name = exe.file_name()?.to_str()?;
    Version::parse(
        name.strip_prefix("maskl-")?
            .strip_suffix("-windows-x86_64.exe")?,
    )
}

/// `maskl-<other version>-windows-x86_64.exe` renamed to this version; `None` for any other name,
/// because a name the user chose stays.
fn versioned(exe: &Path) -> Option<PathBuf> {
    (named_version(exe)? != Version::current())
        .then(|| exe.with_file_name(format!("maskl-{CURRENT}-windows-x86_64.exe")))
}

/// Where `exe` is now: Windows keeps reporting the path a process was started from, also after
/// `confirm_started` renamed the file.
pub fn renamed(exe: PathBuf) -> PathBuf {
    match versioned(&exe) {
        Some(new) if !exe.exists() && new.exists() => new,
        _ => exe,
    }
}

/// A Win32 handle closed on drop. Mutex and process handles may be closed from any thread.
struct Handle(HANDLE);

unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// The kinds of lock. Each is a named object of Windows that exists while a process holds it, so
/// Windows itself releases the lock of a process that dies.
const UPDATE: &str = "update";
const JOB: &str = "job";

/// Held for the whole update or job; dropping it releases it.
pub struct Lock(#[allow(dead_code)] Handle);

fn mutex_name(exe: &Path, kind: &str) -> Vec<u16> {
    // An update changes the version in a release file name, so all versions share one lock.
    let exe = match named_version(exe) {
        Some(_) => exe.with_file_name("maskl-windows-x86_64.exe"),
        None => exe.to_path_buf(),
    };
    let digest = Sha256::digest(path_key(&exe).as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("Local\\maskl-{kind}-{hex}")
        .encode_utf16()
        .chain([0])
        .collect()
}

/// The lock, and whether another window already held it.
fn create(exe: &Path, kind: &str) -> Result<(Lock, bool), String> {
    let name = mutex_name(exe, kind);
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if handle.is_null() {
        return Err("MASKL could not check what its other windows do.".to_owned());
    }
    Ok((Lock(Handle(handle)), existed))
}

/// Whether some window holds this lock. Also `true` if that cannot be known.
fn exists(exe: &Path, kind: &str) -> bool {
    let name = mutex_name(exe, kind);
    let handle = unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) };
    if handle.is_null() {
        return unsafe { GetLastError() } != ERROR_FILE_NOT_FOUND;
    }
    drop(Handle(handle));
    true
}

// An update and a job each take their own lock first and look for the other one second. So of two
// that start at the same moment, at least one sees the other and stops.

/// For an update of `exe`. Only one can run, and none while a window archives or deletes.
pub fn lock_update(exe: &Path) -> Result<Lock, String> {
    let (lock, existed) = create(exe, UPDATE)?;
    if existed {
        return Err("Another MASKL window is already updating this copy of MASKL.".to_owned());
    }
    if exists(exe, JOB) {
        return Err(
            "A MASKL window is archiving or deleting. Wait until it has finished, then try again."
                .to_owned(),
        );
    }
    Ok(lock)
}

/// For an archive, a deletion or a purge. Several windows can hold it, but none during an update.
pub fn lock_job(exe: &Path) -> Result<Lock, String> {
    let (lock, _) = create(exe, JOB)?;
    if exists(exe, UPDATE) {
        return Err(
            "MASKL is being updated, so nothing was started. Try again after the update."
                .to_owned(),
        );
    }
    Ok(lock)
}

/// After `staging` is verified: closes the other MASKL processes of `exe`, swaps `staging` into
/// place, relaunches with `--updated`, waits for the start line and rolls back on failure.
pub fn apply(exe: &Path, staging: &Path, progress: &dyn Fn(Progress)) -> Result<(), String> {
    progress(Progress::PreparingRestart);
    close_others(exe)?;

    progress(Progress::Updating);
    let old = old_path(exe);
    swap(exe, staging, &old)?;

    let mut command = Command::new(exe);
    command
        .arg("--updated")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(rolled_back(
                exe,
                staging,
                &old,
                &format!("The new version could not be started ({error})"),
            ));
        }
    };

    let (sender, receiver) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        thread::spawn(move || {
            let started = BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .any(|line| line.trim() == STARTED_LINE);
            if started {
                let _ = sender.send(());
            }
        });
    }
    // Err is a timeout, or EOF because the child exited without confirming.
    if receiver.recv_timeout(START_WAIT).is_ok() {
        return Ok(());
    }
    // Only this child, which this process started.
    let _ = child.kill();
    let _ = child.wait();
    Err(rolled_back(
        exe,
        staging,
        &old,
        "The new version did not start",
    ))
}

fn rolled_back(exe: &Path, staging: &Path, old: &Path, reason: &str) -> String {
    match rollback(exe, staging, old) {
        Ok(()) => format!("{reason}, so MASKL kept version {CURRENT}."),
        Err(error) => format!(
            "{reason}, and the previous version could not be restored ({error}). \
             It is saved as {}.",
            old.display()
        ),
    }
}

/// Swaps `staging` into place at `exe`, keeping the running exe as `old`. The two renames are not
/// atomic: between them no file exists at `exe`. The update mutex keeps other MASKL copies from
/// starting meanwhile, and a failure of the second rename puts the old exe back.
fn swap(exe: &Path, staging: &Path, old: &Path) -> Result<(), String> {
    if old.exists() {
        fs::remove_file(old).map_err(|error| {
            format!(
                "Could not remove the previous update file {} ({error}).",
                old.display()
            )
        })?;
    }
    fs::rename(exe, old)
        .map_err(|error| format!("Could not move the running MASKL aside ({error})."))?;
    if let Err(error) = fs::rename(staging, exe) {
        let restored = fs::rename(old, exe);
        return Err(match restored {
            Ok(()) => format!("Could not put the new version in place ({error})."),
            Err(back) => format!(
                "Could not put the new version in place ({error}), and the previous version \
                 could not be restored ({back}). It is saved as {}.",
                old.display()
            ),
        });
    }
    Ok(())
}

/// Undoes `swap` after the new exe was stopped: new exe back to staging (then deleted), old exe
/// back in place.
fn rollback(exe: &Path, staging: &Path, old: &Path) -> std::io::Result<()> {
    fs::rename(exe, staging)?;
    let _ = fs::remove_file(staging);
    fs::rename(old, exe)
}

/// Asks the other processes running this exact exe to close their windows and waits for them.
fn close_others(exe: &Path) -> Result<(), String> {
    let mut pids = Vec::new();
    let mut handles = Vec::new();
    for pid in other_pids(exe)? {
        // Opened before any message is sent: the handle pins this process against PID reuse.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            if unsafe { GetLastError() } == ERROR_INVALID_PARAMETER {
                continue; // exited since the scan
            }
            return Err("Could not check the other MASKL windows.".to_owned());
        }
        pids.push(pid);
        handles.push(Handle(handle));
    }
    if handles.is_empty() {
        return Ok(());
    }
    unsafe { EnumWindows(Some(close_window), &raw const pids as LPARAM) };
    let deadline = Instant::now() + CLOSE_WAIT;
    for handle in &handles {
        let left = deadline.saturating_duration_since(Instant::now());
        if unsafe { WaitForSingleObject(handle.0, left.as_millis() as u32) } != WAIT_OBJECT_0 {
            return Err(
                "Another MASKL window did not close. Close it and choose Update & restart again."
                    .to_owned(),
            );
        }
    }
    Ok(())
}

unsafe extern "system" fn close_window(window: HWND, pids: LPARAM) -> i32 {
    let pids = unsafe { &*(pids as *const Vec<u32>) };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    if pids.contains(&pid) && unsafe { IsWindowVisible(window) } != 0 {
        unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
    }
    1
}

/// PIDs of the other processes whose image is exactly `exe`; never matched by process name.
fn other_pids(exe: &Path) -> Result<Vec<u32>, String> {
    let scan_failed = || "Could not check the other MASKL windows.".to_owned();
    let mut system = System::new().map_err(|_| scan_failed())?;
    let kind = ProcessRefreshKind::nothing()
        .without_tasks()
        .with_exe(UpdateKind::OnlyIfNotSet);
    if system.refresh_processes_specifics(ProcessesToUpdate::All, true, kind) == 0 {
        return Err(scan_failed());
    }
    let wanted = path_key(exe);
    let me = std::process::id();
    Ok(system
        .processes()
        .values()
        .filter(|process| process.pid().as_u32() != me)
        .filter(|process| {
            process
                .exe()
                .is_some_and(|path| path_key(&renamed(path.to_path_buf())) == wanted)
        })
        .map(|process| process.pid().as_u32())
        .collect())
}

/// Case-insensitive comparison key; resolves short names and links. A file that is missing, as
/// during the swap, is resolved by its folder.
fn path_key(path: &Path) -> String {
    let path = fs::canonicalize(path)
        .or_else(|error| match (path.parent(), path.file_name()) {
            (Some(folder), Some(name)) => Ok(fs::canonicalize(folder)?.join(name)),
            _ => Err(error),
        })
        .unwrap_or_else(|_| path.to_path_buf());
    let text = path.to_string_lossy().to_lowercase();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}

/// Called first in `main` for a GUI start. Err(message) when an update of this exe is in progress
/// and this new instance must not start.
pub fn startup(updated: bool) -> Result<(), String> {
    if updated {
        return Ok(()); // the old process still holds the lock; it is waiting for this start
    }
    let Ok(exe) = super::current_exe() else {
        return Ok(());
    };
    if exists(&exe, UPDATE) {
        return Err("MASKL is being updated. Start it again in a few seconds.".to_owned());
    }
    Ok(())
}

/// Called once the window exists, in a process started without `--updated`: removes leftover update
/// files of this exe, unless an update that needs them has started meanwhile.
pub fn clean_up(exe: &Path) {
    if !exists(exe, UPDATE) {
        remove_leftovers(exe);
    }
}

/// Removes `<exe>.update-new` and `<exe>.update-old`, one attempt each. True if one is left.
fn remove_leftovers(exe: &Path) -> bool {
    [staging_path(exe), old_path(exe)]
        .iter()
        .fold(false, |left, path| {
            let _ = fs::remove_file(path);
            left || path.exists()
        })
}

/// Called once the window exists, only in a process started with `--updated`: confirms the start
/// to the old process, then, on a short-lived thread and once it can, removes the old exe and gives
/// an exe with a release file name the name of this version.
pub fn confirm_started() {
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{STARTED_LINE}");
    let _ = out.flush();
    let Ok(exe) = super::current_exe() else {
        return;
    };
    // The old process keeps its image locked until it exits.
    thread::spawn(move || {
        for _ in 0..240 {
            if !remove_leftovers(&exe) {
                // The old process is gone, so nothing can roll back to the old name any more.
                if let Some(new) = versioned(&exe).filter(|new| !new.exists()) {
                    let _ = fs::rename(&exe, new);
                }
                break;
            }
            thread::sleep(Duration::from_millis(250));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh temp folder whose name has spaces and non-ASCII characters; removed on drop.
    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "maskl update test {tag} {} Ağent Монитор",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str, content: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, content).unwrap();
            path
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sibling_names_keep_the_exe_file_name() {
        for name in ["maskl.exe", "Agent Monitor.exe", "Ağent Монитор.exe"] {
            let exe = Path::new(r"C:\Program Files\Ağent Монитор dir").join(name);
            let dir = exe.parent().unwrap();
            assert_eq!(staging_path(&exe), dir.join(format!("{name}.update-new")));
            assert_eq!(old_path(&exe), dir.join(format!("{name}.update-old")));
        }
    }

    #[test]
    fn only_a_release_file_name_follows_the_version() {
        let dir = Dir::new("versioned");
        let current = dir.file(&format!("maskl-{CURRENT}-windows-x86_64.exe"), "new");
        let old = current.with_file_name("maskl-0.0.1-windows-x86_64.exe");
        assert_eq!(versioned(&old).as_ref(), Some(&current));
        for name in [
            "maskl.exe",
            "Agent Monitor.exe",
            "maskl-0.0.1-windows-x86_64 (1).exe",
        ] {
            assert_eq!(versioned(&current.with_file_name(name)), None);
        }
        assert_eq!(versioned(&current), None);
        // A process started under the old name finds the renamed file.
        assert_eq!(renamed(old.clone()), current);
        fs::write(&old, "old").unwrap();
        assert_eq!(renamed(old.clone()), old);
    }

    #[test]
    fn swap_replaces_the_exe_and_keeps_the_old_one() {
        let dir = Dir::new("swap");
        let exe = dir.file("Ağent Монитор.exe", "old");
        let staging = dir.file("Ağent Монитор.exe.update-new", "new");
        let old = old_path(&exe);
        fs::write(&old, "stale").unwrap();
        swap(&exe, &staging, &old).unwrap();
        assert_eq!(fs::read_to_string(&exe).unwrap(), "new");
        assert_eq!(fs::read_to_string(&old).unwrap(), "old");
        assert!(!staging.exists());

        rollback(&exe, &staging, &old).unwrap();
        assert_eq!(fs::read_to_string(&exe).unwrap(), "old");
        assert!(!staging.exists() && !old.exists());
    }

    #[test]
    fn swap_without_staging_leaves_the_exe_unchanged() {
        let dir = Dir::new("missing");
        let exe = dir.file("maskl.exe", "old");
        let old = old_path(&exe);
        let error = swap(&exe, &staging_path(&exe), &old).unwrap_err();
        assert!(error.contains("new version"), "{error}");
        assert_eq!(fs::read_to_string(&exe).unwrap(), "old");
        assert!(!old.exists());
    }

    #[test]
    fn locks_follow_the_exe_and_not_its_spelling() {
        let dir = Dir::new("lock");
        let exe = dir.file("maskl.exe", "");
        let other = dir.file("other.exe", "");
        let first = lock_update(&exe).unwrap();
        assert!(
            lock_update(&exe)
                .err()
                .unwrap()
                .contains("already updating")
        );
        let upper = PathBuf::from(exe.to_string_lossy().to_uppercase());
        assert!(lock_update(&upper).is_err() && lock_job(&upper).is_err());
        // Another exe is independent.
        assert!(lock_update(&other).is_ok());
        // The same lock while the swap has moved the file away.
        fs::rename(&exe, old_path(&exe)).unwrap();
        assert!(lock_job(&exe).is_err());
        drop(first);
        // Two windows can work at once.
        let jobs = [lock_job(&exe).unwrap(), lock_job(&exe).unwrap()];
        assert!(lock_update(&exe).is_err());
        drop(jobs);
        drop(lock_update(&exe).unwrap());

        // The name of a release file changes with an update, its lock does not.
        let release = |version| exe.with_file_name(format!("maskl-{version}-windows-x86_64.exe"));
        let _job = lock_job(&release("0.1.0")).unwrap();
        assert!(lock_update(&release("0.2.0")).is_err());
    }

    /// The other process of the next test: takes a lock, says how that went and holds it.
    #[test]
    fn lock_holder() {
        let Some(exe) = std::env::var_os("MASKL_TEST_LOCK_EXE") else {
            return;
        };
        let exe = Path::new(&exe);
        let _lock = match std::env::var("MASKL_TEST_LOCK").as_deref() {
            Ok(UPDATE) => lock_update(exe),
            _ => lock_job(exe),
        }
        .unwrap();
        println!("\nholding");
        thread::sleep(Duration::from_secs(60));
    }

    #[test]
    fn an_update_and_a_job_in_two_processes_exclude_each_other_until_one_dies() {
        let dir = Dir::new("processes");
        let exe = dir.file("maskl.exe", "");
        for held in [JOB, UPDATE] {
            let mut holder = Command::new(std::env::current_exe().unwrap())
                .args(["update::windows::tests::lock_holder", "--exact"])
                .arg("--nocapture")
                .env("MASKL_TEST_LOCK_EXE", &exe)
                .env("MASKL_TEST_LOCK", held)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let lines = BufReader::new(holder.stdout.take().unwrap()).lines();
            let holds = lines.map_while(Result::ok).any(|line| line == "holding");
            let update = lock_update(&exe).map(drop);
            let job = lock_job(&exe).map(drop);
            // It dies while it holds the lock, and can clean nothing up.
            holder.kill().unwrap();
            holder.wait().unwrap();
            assert!(holds, "{held}");
            assert!(update.is_err(), "{held}");
            assert_eq!(job.is_ok(), held == JOB, "{job:?}");
            drop(lock_update(&exe).unwrap());
            drop(lock_job(&exe).unwrap());
        }
    }

    #[test]
    fn only_leftover_files_are_removed_and_none_during_an_update() {
        let dir = Dir::new("leftover");
        let exe = dir.file("maskl.exe", "keep");
        dir.file("maskl.exe.update-new", "x");
        dir.file("maskl.exe.update-old", "x");
        let update = lock_update(&exe).unwrap();
        clean_up(&exe);
        assert!(staging_path(&exe).exists() && old_path(&exe).exists());
        drop(update);
        clean_up(&exe);
        assert!(!staging_path(&exe).exists() && !old_path(&exe).exists());
        assert_eq!(fs::read_to_string(&exe).unwrap(), "keep");
    }

    #[test]
    fn only_processes_of_the_exact_exe_path_match() {
        let dir = Dir::new("pids");
        let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap();
        let ping = system.join("System32").join("PING.EXE");
        let running = dir.0.join("copy a.exe");
        let other = dir.0.join("copy b.exe");
        fs::copy(&ping, &running).unwrap();
        fs::copy(&ping, &other).unwrap();
        let mut child = Command::new(&running)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let found = other_pids(&running);
        let found_other = other_pids(&other);
        let upper = other_pids(Path::new(&running.to_string_lossy().to_uppercase()));
        let _ = child.kill();
        let _ = child.wait();
        assert!(found.unwrap().contains(&child.id()));
        assert!(!found_other.unwrap().contains(&child.id()));
        assert!(upper.unwrap().contains(&child.id()));
    }

    #[test]
    fn a_new_version_that_does_not_start_is_rolled_back() {
        let dir = Dir::new("rollback");
        let exe = dir.file("maskl.exe", "old");
        let staging = staging_path(&exe);
        let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap();
        // Exits at once without the start line.
        fs::copy(system.join("System32").join("where.exe"), &staging).unwrap();
        let error = apply(&exe, &staging, &|_| {}).unwrap_err();
        assert!(
            error.contains("did not start, so MASKL kept version"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&exe).unwrap(), "old");
        assert!(!staging.exists() && !old_path(&exe).exists());
    }
}
