use super::{Entry, FOLDERS, Sandbox, contains, home_mention, refused, resolve, snapshot};
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::windows::{io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
    System::{Diagnostics::ToolHelp::*, JobObjects::*, Threading::*},
};

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn job() -> io::Result<Handle> {
    // Closing this job terminates every process assigned to it, including descendants.
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = Handle(handle);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

fn resume(pid: u32) -> io::Result<()> {
    // A newly created suspended process has one primary thread.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Handle(snapshot);
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut found = unsafe { Thread32First(snapshot.0, &mut entry) };
    while found != 0 {
        if entry.th32OwnerProcessID == pid {
            let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let handle = Handle(handle);
            if unsafe { ResumeThread(handle.0) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        found = unsafe { Thread32Next(snapshot.0, &mut entry) };
    }
    Err(io::Error::last_os_error())
}

fn search_path(current: &Path, project: &Path) -> io::Result<Vec<PathBuf>> {
    let path = env::var_os("PATH").ok_or_else(refused)?;
    Ok(env::split_paths(&path)
        .filter_map(|p| resolve(&p).ok())
        .filter(|p| {
            p.is_dir()
                && !(contains(p, current) && contains(current, p))
                && !(contains(p, project) && contains(project, p))
        })
        .collect())
}

fn program(name: &str, dirs: &[PathBuf], forbidden: &[&Path]) -> io::Result<PathBuf> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(refused());
    }
    for dir in dirs {
        for extension in ["exe", "cmd", "bat", "com"] {
            let candidate = dir.join(format!("{name}.{extension}"));
            if candidate.is_file() {
                let executable = resolve(&candidate)?;
                if forbidden.iter().any(|root| contains(root, &executable)) {
                    return Err(refused());
                }
                return Ok(executable);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "program not found on PATH",
    ))
}

const STOP_GRACE: Duration = Duration::from_secs(2);
const LOCK_WAIT: Duration = Duration::from_secs(60);

fn wait_for_exit(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if start.elapsed() >= timeout {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn stop_job(job: &Handle, child: &mut Child) -> io::Result<ExitStatus> {
    // Terminate any remaining descendants, even when the original process exited normally.
    if unsafe { TerminateJobObject(job.0, 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let start = Instant::now();
    loop {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        if unsafe {
            QueryInformationJobObject(
                job.0,
                JobObjectBasicAccountingInformation,
                (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&accounting) as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if accounting.ActiveProcesses == 0
            && let Some(status) = child.try_wait()?
        {
            return Ok(status);
        }
        if start.elapsed() >= STOP_GRACE {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "process tree did not stop",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn read_capture(mut file: File) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    let length = file.metadata()?.len();
    file.take(length).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Refuses a sandbox from which a provider could walk up into the user's own settings.
fn isolated(root: &Path, home: &Path) -> io::Result<()> {
    let refuse = |what: String| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{what}; set TEMP and TMP to a folder outside the user profile whose ancestors \
                 hold no .claude, .codex, CLAUDE.md, CLAUDE.local.md or AGENTS.md"
            ),
        ))
    };
    if contains(home, root) {
        return refuse("sandbox is inside the user profile".into());
    }
    for folder in root.ancestors() {
        for name in [
            ".claude",
            ".codex",
            "CLAUDE.md",
            "CLAUDE.local.md",
            "AGENTS.md",
        ] {
            let path = folder.join(name);
            match fs::symlink_metadata(&path) {
                Ok(_) => return refuse(format!("found {}", path.display())),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

/// Fails if the output or a sandbox file names the real home's provider folders.
fn unmentioned(home: &Path, root: &Path, stdout: &[u8], stderr: &[u8]) -> io::Result<()> {
    let check = |name: &str, content: &[u8]| match home_mention(home, content) {
        Some(found) => Err(io::Error::other(format!("{name} mentions {found}"))),
        None => Ok(()),
    };
    check("stdout", stdout)?;
    check("stderr", stderr)?;
    for (path, state) in snapshot(root)? {
        if matches!(state, Entry::File { .. }) {
            check(&path.to_string_lossy(), &fs::read(root.join(&path))?)?;
        }
    }
    Ok(())
}

pub struct RunOutput {
    pub program: PathBuf,
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

pub fn run(
    sandbox: &Sandbox,
    name: &str,
    args: &[&str],
    timeout: Duration,
) -> io::Result<RunOutput> {
    run_with_env(sandbox, name, args, timeout, &[])
}

pub fn run_with_env(
    sandbox: &Sandbox,
    name: &str,
    args: &[&str],
    timeout: Duration,
    extra: &[(&str, &str)],
) -> io::Result<RunOutput> {
    let project = sandbox.root().join("project");
    run_in(sandbox, &project, name, args, timeout, extra)
}

/// Runs in `project`, which must be a folder inside the sandbox.
pub fn run_in(
    sandbox: &Sandbox,
    project: &Path,
    name: &str,
    args: &[&str],
    timeout: Duration,
    extra: &[(&str, &str)],
) -> io::Result<RunOutput> {
    for (key, _) in extra {
        if ![
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_API_KEY",
            "MASKL_MOCK_API_KEY",
            "DISABLE_TELEMETRY",
            "DISABLE_AUTOUPDATER",
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING",
        ]
        .contains(key)
        {
            return Err(refused());
        }
    }
    let root = sandbox.guard().check(sandbox.root())?;
    for folder in FOLDERS
        .iter()
        .map(|folder| sandbox.root().join(folder))
        .chain([project.to_owned()])
    {
        let path = sandbox.guard().check(&folder)?;
        if !contains(&root, &path) || contains(&path, &root) || !path.is_dir() {
            return Err(refused());
        }
    }
    // Anything but these two is treated as a provider.
    let provider = !["cmd", "powershell"].contains(&name);
    let home = PathBuf::from(env::var_os("USERPROFILE").ok_or_else(refused)?);
    if provider {
        isolated(&root, &resolve(&home)?)?;
    }
    let current = resolve(&env::current_dir()?)?;
    let temp = resolve(&env::temp_dir())?;
    let dirs = search_path(&current, &resolve(project)?)?;
    let executable = program(name, &dirs, &[&root, &current, &temp])?;
    // Regular temporary files avoid pipe readers hanging on inherited handles.
    let stdout = tempfile::tempfile_in(sandbox.root().join("temp"))?;
    let stderr = tempfile::tempfile_in(sandbox.root().join("temp"))?;
    let mut command = Command::new(&executable);
    command
        .args(args)
        .env_clear()
        .current_dir(project)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .creation_flags(CREATE_SUSPENDED);
    for key in ["SystemRoot", "ComSpec", "PATHEXT"] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    command.env("PATH", env::join_paths(dirs).map_err(io::Error::other)?);
    for (key, folder) in [
        ("CODEX_HOME", "codex"),
        ("CODEX_SQLITE_HOME", "sqlite"),
        ("CLAUDE_CONFIG_DIR", "claude"),
        ("USERPROFILE", "profile"),
        ("HOME", "profile"),
        ("APPDATA", "appdata"),
        ("LOCALAPPDATA", "localappdata"),
        ("TEMP", "temp"),
        ("TMP", "temp"),
    ] {
        command.env(key, sandbox.root().join(folder));
    }
    command
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1,localhost");
    command.envs(extra.iter().copied());

    let job = job()?;
    let mut child = command.spawn()?;
    drop(command);
    // Assign before any provider code can execute or spawn children.
    if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
        let error = io::Error::last_os_error();
        child.kill()?;
        if wait_for_exit(&mut child, STOP_GRACE)?.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "suspended process did not stop",
            ));
        }
        return Err(error);
    }
    if let Err(error) = resume(child.id()) {
        stop_job(&job, &mut child)?;
        return Err(error);
    }
    let status = wait_for_exit(&mut child, timeout)?;
    let exit = stop_job(&job, &mut child)?;
    let (stdout, stderr) = (read_capture(stdout)?, read_capture(stderr)?);
    if provider {
        // Another provider run in this sandbox can hold or remove files. Wait for it to finish.
        let start = Instant::now();
        loop {
            match unmentioned(&home, sandbox.root(), &stdout, &stderr) {
                Err(error) if error.raw_os_error().is_some() && start.elapsed() < LOCK_WAIT => {
                    thread::sleep(Duration::from_millis(100));
                }
                result => break result?,
            }
        }
    }
    Ok(RunOutput {
        program: executable,
        timed_out: status.is_none(),
        status: status.unwrap_or(exit),
        stdout,
        stderr,
    })
}

#[test]
fn providers_are_refused_near_user_settings() {
    let sandbox = Sandbox::new().unwrap();
    let root = resolve(sandbox.root()).unwrap();
    let project = root.join("project");
    let refusal = |result: io::Result<()>| {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        error.to_string()
    };
    assert!(refusal(isolated(&project, &root)).contains("inside the user profile"));
    for name in [
        ".claude",
        ".codex",
        "CLAUDE.md",
        "CLAUDE.local.md",
        "AGENTS.md",
    ] {
        let marker = project.join(name);
        fs::create_dir(&marker).unwrap();
        let message = refusal(isolated(&project, &root.join("profile")));
        assert!(message.contains(&format!("found {}", marker.display())));
        fs::remove_dir(marker).unwrap();
    }
    // The marker keeps this refused even when TEMP is outside the profile.
    fs::write(root.join("CLAUDE.md"), b"fixture").unwrap();
    for name in ["claude", "codex"] {
        let result = run(&sandbox, name, &["--version"], Duration::ZERO).map(drop);
        assert!(refusal(result).contains("set TEMP and TMP"));
    }
}

#[test]
fn provider_output_and_files_must_not_name_the_real_home() {
    let sandbox = Sandbox::new().unwrap();
    let home = Path::new(r"C:\Users\Someone");
    let leak = br"C:\Users\Someone\.claude\CLAUDE.md";
    let check = |stdout: &[u8], stderr: &[u8]| unmentioned(home, sandbox.root(), stdout, stderr);
    check(b"clean", b"").unwrap();
    assert!(
        check(leak, b"")
            .unwrap_err()
            .to_string()
            .starts_with("stdout ")
    );
    assert!(
        check(b"", leak)
            .unwrap_err()
            .to_string()
            .starts_with("stderr ")
    );
    fs::write(sandbox.root().join("claude/debug.txt"), leak).unwrap();
    let message = check(b"", b"").unwrap_err().to_string();
    assert_eq!(message, r"claude\debug.txt mentions /users/someone/.claude");
}

#[test]
fn run_in_rejects_folders_outside_the_sandbox() {
    let sandbox = Sandbox::new().unwrap();
    let other = Sandbox::new().unwrap();
    for folder in [
        sandbox.root().to_owned(),
        other.root().join("project"),
        env::current_dir().unwrap(),
    ] {
        let result = run_in(&sandbox, &folder, "cmd", &[], Duration::ZERO, &[]);
        assert!(
            matches!(result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied),
            "accepted {folder:?}"
        );
    }
}

#[test]
fn program_rejects_untrusted_locations() {
    let sandbox = Sandbox::new().unwrap();
    let project = sandbox.root().join("project");
    let bin = project.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("fixture.cmd"), b"@echo fixture").unwrap();
    let dirs = [resolve(&bin).unwrap()];
    for root in [sandbox.root(), project.as_path(), env::temp_dir().as_path()] {
        let root = resolve(root).unwrap();
        let error = program("fixture", &dirs, &[&root]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
