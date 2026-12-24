use super::{
    Entry, FOLDERS, Sandbox, contains, executor, home_mention, refused, resolve, snapshot,
};
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::{
        ffi::OsStrExt,
        io::AsRawHandle,
        process::{CommandExt, ExitStatusExt},
    },
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{Console::*, Diagnostics::ToolHelp::*, JobObjects::*, Threading::*},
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

pub const GIT_BASH: &str = "CLAUDE_CODE_GIT_BASH_PATH";

/// Git for Windows' `bash.exe`, for `GIT_BASH`. Claude Code does not find it in the sandbox, where
/// `PATH` holds resolved `\\?\` paths, so this one stays as `PATH` spells it.
pub fn git_bash() -> io::Result<String> {
    let path = env::var_os("PATH").ok_or_else(refused)?;
    env::split_paths(&path)
        .filter(|dir| dir.ends_with("cmd") && dir.join("git.exe").is_file())
        .map(|dir| dir.with_file_name("bin").join("bash.exe"))
        .find(|bash| bash.is_file())
        .and_then(|bash| bash.to_str().map(str::to_owned))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Git for Windows not on PATH"))
}

fn trusted(candidate: &Path, forbidden: &[&Path]) -> io::Result<PathBuf> {
    let executable = resolve(candidate)?;
    if forbidden.iter().any(|root| contains(root, &executable)) {
        return Err(refused());
    }
    Ok(executable)
}

/// The program that npm's `codex.cmd` starts, because a pseudo console cannot run a script.
/// Any other program is returned as it is.
fn native(program: PathBuf, forbidden: &[&Path]) -> io::Result<PathBuf> {
    if program.file_name().is_none_or(|name| name != "codex.cmd") {
        return Ok(program);
    }
    // shortcut: npm's nested x64 package only, extend it when another layout is in use.
    let package = "node_modules/@openai/codex/node_modules/@openai/codex-win32-x64";
    let executable = "vendor/x86_64-pc-windows-msvc/bin/codex.exe";
    trusted(&program.with_file_name(package).join(executable), forbidden)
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
                return trusted(&candidate, forbidden);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("{name} not found on PATH"),
    ))
}

const STOP_GRACE: Duration = Duration::from_secs(2);
const LOCK_WAIT: Duration = Duration::from_secs(60);

fn exited(process: HANDLE) -> io::Result<Option<ExitStatus>> {
    match unsafe { WaitForSingleObject(process, 0) } {
        WAIT_OBJECT_0 => {}
        WAIT_TIMEOUT => return Ok(None),
        _ => return Err(io::Error::last_os_error()),
    }
    let mut code = 0;
    if unsafe { GetExitCodeProcess(process, &mut code) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(ExitStatus::from_raw(code)))
}

fn wait_for_exit(process: HANDLE, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let start = Instant::now();
    loop {
        if let Some(status) = exited(process)? {
            return Ok(Some(status));
        }
        if start.elapsed() >= timeout {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn stop_job(job: &Handle, process: HANDLE) -> io::Result<ExitStatus> {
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
            && let Some(status) = exited(process)?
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

/// Puts a suspended process in the job, then lets it run.
fn confine(job: &Handle, process: HANDLE, pid: u32) -> io::Result<()> {
    // Assign before any provider code can execute or spawn children.
    if unsafe { AssignProcessToJobObject(job.0, process) } == 0 {
        let error = io::Error::last_os_error();
        if unsafe { TerminateProcess(process, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if wait_for_exit(process, STOP_GRACE)?.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "suspended process did not stop",
            ));
        }
        return Err(error);
    }
    if let Err(error) = resume(pid) {
        stop_job(job, process)?;
        return Err(error);
    }
    Ok(())
}

fn read_capture(mut file: File) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    let length = file.metadata()?.len();
    file.take(length).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Refuses a sandbox from which a provider could walk up into the user's own settings.
pub(super) fn isolated(root: &Path, home: &Path) -> io::Result<()> {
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

/// Applies `unmentioned` to a finished provider run. `home` is `None` for other programs.
fn verify(home: Option<&Path>, sandbox: &Sandbox, stdout: &[u8], stderr: &[u8]) -> io::Result<()> {
    let Some(home) = home else { return Ok(()) };
    // Another provider run in this sandbox can hold or remove files. Wait for it to finish.
    let start = Instant::now();
    loop {
        match unmentioned(home, sandbox.root(), stdout, stderr) {
            Err(error) if error.raw_os_error().is_some() && start.elapsed() < LOCK_WAIT => {
                thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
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

/// Checks the sandbox and builds the isolated command, still without its standard streams.
/// Also returns the real home when the program is a provider, for `verify`.
/// `terminal` asks for a program that can run in a pseudo console.
fn prepare(
    sandbox: &Sandbox,
    project: &Path,
    name: &str,
    args: &[&str],
    extra: &[(&str, &str)],
    terminal: bool,
) -> io::Result<(Command, Option<PathBuf>)> {
    for (key, value) in extra {
        // Unset, so that Claude Code uses its default home in the sandbox's profile.
        if (*key, *value) == ("CLAUDE_CONFIG_DIR", "") {
            continue;
        }
        // Only another spelling of the same folder.
        let claude = sandbox.root().join("claude");
        if *key == "CLAUDE_CONFIG_DIR"
            && resolve(Path::new(value)).is_ok_and(|path| resolve(&claude).is_ok_and(|c| c == path))
        {
            continue;
        }
        if ![
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_API_KEY",
            "MASKL_MOCK_API_KEY",
            "DISABLE_TELEMETRY",
            "DISABLE_AUTOUPDATER",
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL",
            "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING",
            GIT_BASH,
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
    // MASKL's dump can run while a provider holds files open. Its output is filtered by UUID
    // by the calling test, and isolation is checked after the provider exits.
    let dump = name == "maskl" && args == ["--dump"] && !terminal;
    // This test binary again. It starts providers, so it is checked like one.
    let own = name == "maskl-executor" && !terminal;
    let provider = !["cmd", "powershell"].contains(&name) && !dump;
    let home = PathBuf::from(env::var_os("USERPROFILE").ok_or_else(refused)?);
    if provider || dump {
        isolated(&root, &resolve(&home)?)?;
    }
    let current = resolve(&env::current_dir()?)?;
    let temp = resolve(&env::temp_dir())?;
    let dirs = search_path(&current, &resolve(project)?)?;
    let forbidden = [root.as_path(), &current, &temp];
    for (_, path) in extra.iter().filter(|(key, _)| *key == GIT_BASH) {
        trusted(Path::new(path), &forbidden)?;
    }
    let mut executable = if dump {
        PathBuf::from(env!("CARGO_BIN_EXE_maskl"))
    } else if own {
        env::current_exe()?
    } else {
        program(name, &dirs, &forbidden)?
    };
    if terminal {
        executable = native(executable, &forbidden)?;
    }
    let mut command = Command::new(executable);
    command.args(args).env_clear().current_dir(project);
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
    if extra.contains(&("CLAUDE_CONFIG_DIR", "")) {
        command.env_remove("CLAUDE_CONFIG_DIR");
    }
    if own {
        let request = sandbox.root().join(executor::REQUEST_FILE);
        command.env(executor::REQUEST, request);
    }
    Ok((command, provider.then_some(home)))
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
    run_watched(sandbox, project, name, args, timeout, extra, |_| {})
}

/// `run_in`, calling `watch` with the program's process ID once it runs.
pub fn run_watched(
    sandbox: &Sandbox,
    project: &Path,
    name: &str,
    args: &[&str],
    timeout: Duration,
    extra: &[(&str, &str)],
    watch: impl FnOnce(u32),
) -> io::Result<RunOutput> {
    let (mut command, home) = prepare(sandbox, project, name, args, extra, false)?;
    let executable = PathBuf::from(command.get_program());
    // Regular temporary files avoid pipe readers hanging on inherited handles.
    let stdout = tempfile::tempfile_in(sandbox.root().join("temp"))?;
    let stderr = tempfile::tempfile_in(sandbox.root().join("temp"))?;
    command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .creation_flags(CREATE_SUSPENDED);

    let job = job()?;
    let child = command.spawn()?;
    drop(command);
    let process = child.as_raw_handle();
    confine(&job, process, child.id())?;
    // If it panics, closing the job stops the program.
    watch(child.id());
    let status = wait_for_exit(process, timeout)?;
    let exit = stop_job(&job, process)?;
    let (stdout, stderr) = (read_capture(stdout)?, read_capture(stderr)?);
    verify(home.as_deref(), sandbox, &stdout, &stderr)?;
    Ok(RunOutput {
        program: executable,
        timed_out: status.is_none(),
        status: status.unwrap_or(exit),
        stdout,
        stderr,
    })
}

struct PseudoConsole(HPCON);

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        unsafe { ClosePseudoConsole(self.0) };
    }
}

fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

/// Starts `command` suspended, attached to `console`. Returns its process handle and PID.
fn spawn_in_console(command: &Command, console: &PseudoConsole) -> io::Result<(Handle, u32)> {
    let program = Path::new(command.get_program());
    if program.extension().is_none_or(|ext| ext != "exe") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "only an .exe can run in the pseudo console",
        ));
    }
    let mut line = format!("\"{}\"", program.display());
    for arg in command.get_args().map(|arg| arg.to_string_lossy()) {
        // shortcut: no escaping, add it when a test needs a quote or a trailing backslash.
        if arg.contains('"') || arg.ends_with('\\') {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "argument needs escaping",
            ));
        }
        line += &if arg.is_empty() || arg.contains([' ', '\t']) {
            format!(" \"{arg}\"")
        } else {
            format!(" {arg}")
        };
    }
    let mut environment = Vec::new();
    for (key, value) in command.get_envs() {
        environment.extend(key.encode_wide().chain(['=' as u16]));
        environment.extend(wide(value.unwrap_or_default()));
    }
    environment.push(0);
    let folder = wide(command.get_current_dir().ok_or_else(refused)?.as_os_str());

    let mut size = 0;
    // The first call only reports the size.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
    let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
    let attributes = buffer.as_mut_ptr().cast();
    if unsafe { InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut startup = STARTUPINFOEXW {
        lpAttributeList: attributes,
        ..Default::default()
    };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // Without this the child would write to our own redirected streams, not to the console.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    let mut process = PROCESS_INFORMATION::default();
    // Every buffer outlives both calls. The attribute takes the console handle itself.
    let created = unsafe {
        UpdateProcThreadAttribute(
            attributes,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            console.0 as *const _,
            size_of::<HPCON>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        ) != 0
            && CreateProcessW(
                wide(program.as_os_str()).as_ptr(),
                wide(line.as_ref()).as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_ptr().cast(),
                folder.as_ptr(),
                &startup.StartupInfo,
                &mut process,
            ) != 0
    };
    let error = io::Error::last_os_error();
    unsafe { DeleteProcThreadAttributeList(attributes) };
    if !created {
        return Err(error);
    }
    drop(Handle(process.hThread));
    Ok((Handle(process.hProcess), process.dwProcessId))
}

/// Terminal output without its escape sequences. Everything but colors becomes a space, because
/// programs move the cursor instead of printing blanks.
fn visible(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let mut chars = text.chars();
    let mut plain = String::new();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            plain.push(if c.is_control() && c != '\n' { ' ' } else { c });
            continue;
        }
        match chars.next() {
            Some('[') => {
                if chars
                    .find(|c| ('@'..='~').contains(c))
                    .is_some_and(|end| end != 'm')
                {
                    plain.push(' ');
                }
            }
            // Strings, such as window titles, end with BEL or ESC \.
            Some(']' | 'P' | 'X' | '^' | '_') => {
                if chars.find(|c| ['\x07', '\x1b'].contains(c)) == Some('\x1b') {
                    chars.next();
                }
            }
            Some(' '..='/') => {
                chars.next();
            }
            _ => {}
        }
    }
    plain
}

/// Like `run_in`, but in a Windows pseudo console. `drive` is polled with all text shown so far,
/// without whitespace, and returns the keys to type. `stdout` of the result is the shown text.
pub fn run_terminal(
    sandbox: &Sandbox,
    project: &Path,
    name: &str,
    args: &[&str],
    timeout: Duration,
    extra: &[(&str, &str)],
    mut drive: impl FnMut(&str) -> Option<String>,
) -> io::Result<RunOutput> {
    let (command, home) = prepare(sandbox, project, name, args, extra, true)?;
    let (console_input, mut keys) = io::pipe()?;
    let (mut screen, console_output) = io::pipe()?;
    let mut handle = 0;
    let result = unsafe {
        CreatePseudoConsole(
            COORD { X: 200, Y: 50 },
            console_input.as_raw_handle(),
            console_output.as_raw_handle(),
            0,
            &mut handle,
        )
    };
    if result < 0 {
        return Err(io::Error::from_raw_os_error(result));
    }
    let console = PseudoConsole(handle);
    let output = Arc::new(Mutex::new(Vec::new()));
    let shown = Arc::clone(&output);
    let reader = thread::spawn(move || {
        let mut buffer = [0; 8192];
        while let Ok(count @ 1..) = screen.read(&mut buffer) {
            shown.lock().unwrap().extend_from_slice(&buffer[..count]);
        }
    });

    let job = job()?;
    let (process, pid) = spawn_in_console(&command, &console)?;
    // The console has its own copies. The reader ends only when ours are closed.
    drop((console_input, console_output));
    confine(&job, process.0, pid)?;
    let start = Instant::now();
    // A driver can assert while the provider is still holding sandbox files open.
    let status = catch_unwind(AssertUnwindSafe(|| -> io::Result<Option<ExitStatus>> {
        loop {
            if let Some(status) = exited(process.0)? {
                break Ok(Some(status));
            }
            if start.elapsed() >= timeout {
                break Ok(None);
            }
            let mut text = visible(&output.lock().unwrap());
            text.retain(|c| !c.is_whitespace());
            if let Some(text) = drive(&text) {
                keys.write_all(text.as_bytes())?;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }));
    let exit = stop_job(&job, process.0)?;
    // Closing the console flushes the last output and ends the reader.
    drop(console);
    reader.join().unwrap();
    let status = match status {
        Ok(result) => result?,
        Err(panic) => resume_unwind(panic),
    };
    let raw = std::mem::take(&mut *output.lock().unwrap());
    let stdout = visible(&raw).into_bytes();
    // A terminal has no stderr, so its place in the check takes the raw output.
    verify(home.as_deref(), sandbox, &stdout, &raw)?;
    Ok(RunOutput {
        program: command.get_program().into(),
        timed_out: status.is_none(),
        status: status.unwrap_or(exit),
        stdout,
        stderr: Vec::new(),
    })
}

#[test]
fn terminal_types_and_reads() {
    let sandbox = Sandbox::new().unwrap();
    let project = sandbox.root().join("project");
    let mut lines = ["echo [%CLAUDE_CONFIG_DIR%]\r", "set /a 40+2\r", "exit 7\r"].into_iter();
    let mut prompts = 0;
    let output = run_terminal(
        &sandbox,
        &project,
        "cmd",
        &["/d", "/k", "prompt READY$G"],
        Duration::from_secs(20),
        &[],
        |screen| {
            // One line per new prompt.
            let seen = screen.matches("READY>").count();
            (seen > prompts).then(|| {
                prompts = seen;
                lines.next().unwrap_or_default().to_owned()
            })
        },
    )
    .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!output.timed_out, "{text}");
    assert_eq!(output.status.code(), Some(7), "{text}");
    let config = sandbox.root().join("claude");
    assert!(text.contains(&format!("[{}]", config.display())), "{text}");
    assert!(text.contains("42"), "{text}");
}

#[test]
fn terminal_stops_at_the_timeout() {
    let sandbox = Sandbox::new().unwrap();
    let project = sandbox.root().join("project");
    let run = |project: &Path, extra: &[(&str, &str)]| {
        let timeout = Duration::from_secs(1);
        run_terminal(&sandbox, project, "cmd", &["/d"], timeout, extra, |_| None)
    };
    let start = Instant::now();
    assert!(run(&project, &[]).unwrap().timed_out);
    assert!(start.elapsed() < Duration::from_secs(10));
    for result in [
        run(sandbox.root(), &[]),
        run(&project, &[("CLAUDE_CONFIG_DIR", "invalid")]),
        run(&project, &[(GIT_BASH, project.to_str().unwrap())]),
    ] {
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::PermissionDenied));
    }
}

#[test]
fn visible_drops_escape_sequences() {
    let raw =
        b"\x1b]0;title\x07\x1b[1mHel\x1b[0mlo\x1b[3Cfrom\x1b(B\x1b]8;;x\x1b\\ mock\x1b[?25l\x1b[";
    assert_eq!(visible(raw), "Hello from mock ");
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

#[test]
fn native_resolves_only_the_npm_shim() {
    let sandbox = Sandbox::new().unwrap();
    let bin = resolve(&sandbox.root().join("project")).unwrap();
    let shim = bin.join("codex.cmd");
    let error = native(shim.clone(), &[]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    let folder = bin
        .join("node_modules/@openai/codex/node_modules/@openai/codex-win32-x64")
        .join("vendor/x86_64-pc-windows-msvc/bin");
    fs::create_dir_all(&folder).unwrap();
    let executable = folder.join("codex.exe");
    fs::write(&executable, b"fixture").unwrap();
    assert_eq!(native(shim.clone(), &[]).unwrap(), executable);
    let error = native(shim, &[&bin]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    let other = bin.join("claude.exe");
    assert_eq!(native(other.clone(), &[]).unwrap(), other);
}
