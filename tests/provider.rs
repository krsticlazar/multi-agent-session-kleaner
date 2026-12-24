mod common;
// MASKL has no library, so the executor's tests compile its modules again.
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/claude.rs"]
mod claude;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/codex.rs"]
mod codex;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/execute.rs"]
mod execute;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/inventory.rs"]
mod inventory;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/model.rs"]
mod model;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/plan.rs"]
mod plan;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/proc.rs"]
mod proc;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/run.rs"]
mod run;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/store.rs"]
mod store;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/ui/mod.rs"]
mod ui;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/update/mod.rs"]
mod update;

use common::{Entry, Guard, Sandbox, diff, snapshot};
use std::{env, fs, path::PathBuf};

#[test]
fn guard_rejects_unsafe_paths() {
    let sandbox = Sandbox::new().unwrap();
    let profile = sandbox.root().join("profile");
    let claude = profile.join(".claude");
    let codex = profile.join(".codex");
    fs::create_dir_all(claude.join("sessions")).unwrap();
    fs::create_dir_all(codex.join("sessions")).unwrap();
    let guard = Guard::new(env::temp_dir(), vec![claude.clone(), codex.clone()]);
    for path in [
        claude.clone(),
        codex.clone(),
        profile,
        claude.join("sessions"),
        codex.join("sessions"),
        env::temp_dir(),
        env::current_dir().unwrap(),
        sandbox.root().join("project/../project"),
        PathBuf::from("project"),
        sandbox.root().join("missing"),
        sandbox.root().to_owned(),
    ] {
        assert!(guard.check(&path).is_err(), "accepted {path:?}");
    }
    assert!(guard.check(&sandbox.root().join("project")).is_ok());

    let real_guard = Guard::inherited().unwrap();
    let home = real_home();
    for path in [home.clone(), home.join(".codex"), home.join(".claude")] {
        assert!(real_guard.check(&path).is_err());
    }
    assert!(real_guard.check(sandbox.root()).is_ok());
    assert!(sandbox.guard().check(sandbox.root()).is_ok());
}

#[test]
fn guard_protects_missing_folders() {
    let sandbox = Sandbox::new().unwrap();
    let profile = sandbox.root().join("profile");
    let project = sandbox.root().join("project");
    let guard = Guard::new(env::temp_dir(), vec![profile.join(".claude")]);
    assert!(guard.check(&project).is_ok());
    assert!(guard.check(&profile).is_err(), "accepted the parent");
    // A missing parent is still an error, so the guard refuses everything.
    let guard = Guard::new(env::temp_dir(), vec![profile.join("missing/.claude")]);
    assert!(guard.check(&project).is_err());
}

#[test]
fn guard_rejects_configured_homes() {
    let sandbox = Sandbox::new().unwrap();
    let home = sandbox.root().join("profile");
    fs::create_dir(home.join(".codex")).unwrap();
    fs::create_dir(home.join(".claude")).unwrap();
    let configured = [
        ("CODEX_HOME", sandbox.root().join("codex")),
        ("CODEX_SQLITE_HOME", sandbox.root().join("sqlite")),
        ("CLAUDE_CONFIG_DIR", sandbox.root().join("claude")),
    ];
    let guard = Guard::from_lookup(env::temp_dir(), |key| {
        if key == "USERPROFILE" || key == "HOME" {
            Some(home.as_os_str().to_owned())
        } else {
            configured
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, path)| path.as_os_str().to_owned())
        }
    })
    .unwrap();
    for (key, path) in configured {
        let child = path.join("sessions");
        fs::create_dir(&child).unwrap();
        assert!(guard.check(&path).is_err(), "accepted {key}");
        assert!(guard.check(&child).is_err(), "accepted child of {key}");
    }
    assert!(guard.check(&sandbox.root().join("project")).is_ok());
}

#[cfg(windows)]
#[test]
fn guard_rejects_path_aliases() {
    let sandbox = Sandbox::new().unwrap();
    let profile = sandbox.root().join("profile");
    let protected = profile.join(".CoDeX");
    fs::create_dir_all(protected.join("Sessions")).unwrap();
    let varied = profile.join(".codex").join("SESSIONS");
    let verbatim = protected.canonicalize().unwrap();
    assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
    let guard = Guard::new(env::temp_dir(), vec![protected.clone()]);
    for path in [&varied, &verbatim, &verbatim.join("Sessions")] {
        assert!(path.canonicalize().is_ok());
        assert_eq!(
            guard.check(path).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
    let guard = Guard::new(env::temp_dir(), vec![verbatim]);
    assert_eq!(
        guard.check(&protected).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
}

#[cfg(windows)]
fn create_junction(sandbox: &Sandbox, junction: &std::path::Path, target: &std::path::Path) {
    let output = common::process::run(
        sandbox,
        "cmd",
        &[
            "/d",
            "/c",
            "mklink",
            "/J",
            junction.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        std::time::Duration::from_secs(10),
    )
    .unwrap();
    assert!(
        !output.timed_out && output.status.success(),
        "junction creation failed"
    );
}

#[cfg(windows)]
#[test]
fn guard_rejects_junction() {
    let sandbox = Sandbox::new().unwrap();
    let protected = sandbox.root().join("profile");
    fs::write(protected.join("marker"), b"fake data").unwrap();
    let junction = sandbox.root().join("project").join("junction");
    create_junction(&sandbox, &junction, &protected);
    let guard_target = protected.canonicalize().unwrap();
    let guard = Guard::new(env::temp_dir(), vec![protected]);
    assert!(guard.check(&junction).is_err());
    assert_eq!(
        snapshot(&sandbox.root().join("project")).unwrap(),
        [(
            PathBuf::from("junction"),
            Entry::Link(fs::read_link(&junction).unwrap())
        )]
        .into()
    );
    let target = fs::read_link(&junction).unwrap().canonicalize().unwrap();
    assert_eq!(target, guard_target);
    assert!(snapshot(&junction).is_err(), "accepted a link as root");
    sandbox.guard().check(sandbox.root()).unwrap();
    fs::remove_dir(junction).unwrap();
}

#[cfg(windows)]
#[test]
fn cleanup_preserves_junction_target() {
    let target = Sandbox::new().unwrap();
    let protected = target.root().join("profile");
    let marker = protected.join("marker");
    fs::write(&marker, b"fake protected data").unwrap();
    let sandbox = Sandbox::with_extra_protected([protected.clone()]).unwrap();
    let root = sandbox.root().to_owned();
    let junction = root.join("project").join("junction");
    create_junction(&sandbox, &junction, &protected);
    assert!(sandbox.guard().check(&junction).is_err());
    drop(sandbox);
    assert_eq!(
        fs::symlink_metadata(&root).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(fs::read(&marker).unwrap(), b"fake protected data");
    let target_root = target.root().to_owned();
    drop(target);
    assert_eq!(
        fs::symlink_metadata(&target_root).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn snapshot_detects_changes() {
    let sandbox = Sandbox::new().unwrap();
    let project = sandbox.root().join("project");
    fs::write(project.join("changed"), b"old").unwrap();
    fs::write(project.join("removed"), b"data").unwrap();
    fs::write(project.join("unchanged"), b"data").unwrap();
    fs::create_dir(project.join("removed_dir")).unwrap();
    #[cfg(windows)]
    let junction = project.join("junction");
    #[cfg(windows)]
    create_junction(&sandbox, &junction, &sandbox.root().join("profile"));
    let before = snapshot(&project).unwrap();
    #[cfg(windows)]
    fs::remove_dir(junction).unwrap();
    fs::remove_dir(project.join("removed_dir")).unwrap();
    fs::create_dir(project.join("added_dir")).unwrap();
    fs::write(project.join("changed"), b"new").unwrap();
    fs::remove_file(project.join("removed")).unwrap();
    fs::write(project.join("added"), b"data").unwrap();
    let result = diff(&before, &snapshot(&project).unwrap());
    assert_eq!(result.added, ["added", "added_dir"].map(PathBuf::from));
    let mut removed = vec!["removed", "removed_dir"];
    if cfg!(windows) {
        removed.insert(0, "junction");
    }
    assert_eq!(
        result.removed,
        removed.into_iter().map(PathBuf::from).collect::<Vec<_>>()
    );
    assert_eq!(result.changed, vec![PathBuf::from("changed")]);
}

/// A Codex server leaves a Unix socket in its home.
#[cfg(windows)]
#[test]
fn snapshot_records_a_unix_socket() {
    #[link(name = "ws2_32", kind = "raw-dylib")]
    unsafe extern "system" {
        fn socket(family: i32, kind: i32, protocol: i32) -> usize;
        fn bind(socket: usize, address: *const u8, length: i32) -> i32;
        fn closesocket(socket: usize) -> i32;
    }
    let sandbox = Sandbox::new().unwrap();
    let project = sandbox.root().join("project");
    let path = project.join("s");
    // `sockaddr_un`: the family AF_UNIX (1), then the path.
    let mut address = [0u8; 110];
    address[0] = 1;
    let bytes = path.to_str().unwrap().as_bytes();
    address[2..2 + bytes.len()].copy_from_slice(bytes);
    // Makes the standard library start Winsock.
    let _winsock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    // The address outlives the call.
    unsafe {
        let server = socket(1, 1, 0);
        let length = address.len() as i32;
        assert_eq!(bind(server, address.as_ptr(), length), 0);
        assert_eq!(closesocket(server), 0);
    }
    assert_eq!(
        snapshot(&project).unwrap(),
        [(PathBuf::from("s"), Entry::Link(PathBuf::new()))].into()
    );
}
#[cfg(windows)]
#[test]
fn harness_environment() {
    let sandbox = Sandbox::new().unwrap();
    let output = common::process::run(
        &sandbox,
        "cmd",
        &["/d", "/c", "set"],
        std::time::Duration::from_secs(10),
    )
    .unwrap();
    assert!(!output.timed_out && output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    let variables: std::collections::BTreeMap<_, _> = text
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_ascii_uppercase(), value))
        .collect();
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
        assert_eq!(
            variables.get(key).copied(),
            sandbox.root().join(folder).to_str()
        );
    }
    for (key, value) in [
        ("HTTP_PROXY", "http://127.0.0.1:1"),
        ("HTTPS_PROXY", "http://127.0.0.1:1"),
        ("NO_PROXY", "127.0.0.1,localhost"),
    ] {
        assert_eq!(variables.get(key).copied(), Some(value));
    }
    for key in variables.keys() {
        assert!(
            [
                "SYSTEMROOT",
                "COMSPEC",
                "PATHEXT",
                "PATH",
                "CODEX_HOME",
                "CODEX_SQLITE_HOME",
                "CLAUDE_CONFIG_DIR",
                "USERPROFILE",
                "HOME",
                "APPDATA",
                "LOCALAPPDATA",
                "TEMP",
                "TMP",
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "NO_PROXY",
                "PROMPT"
            ]
            .contains(&key.as_str()),
            "unexpected variable {key}"
        );
    }
}

#[cfg(windows)]
#[test]
fn timeout_kills_live_descendant() {
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        thread,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };

    let sandbox = Sandbox::new().unwrap();
    let project = sandbox.root().join("project");
    let pid_file = project.join("descendant.pid");
    let timeout = Duration::from_secs(15);
    // The parent waits for a child that publishes its PID and would outlive the test.
    let script = "& (Join-Path $PSHOME 'powershell.exe') -NoProfile -NonInteractive -Command 'Set-Content -LiteralPath descendant.pid -Value $PID; Start-Sleep -Seconds 60'";
    thread::scope(|scope| {
        let run = scope.spawn(|| {
            common::process::run(
                &sandbox,
                "powershell",
                &["-NoProfile", "-NonInteractive", "-Command", script],
                timeout,
            )
        });
        let pid = loop {
            if let Ok(text) = fs::read_to_string(&pid_file)
                && text.ends_with('\n')
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(!run.is_finished(), "descendant never started");
            thread::sleep(Duration::from_millis(20));
        };
        // Not from the launch, which can take seconds while other tests start programs.
        let start = Instant::now();
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        assert!(!handle.is_null(), "could not open live descendant");
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        assert_eq!(
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );

        let output = run.join().unwrap().unwrap();
        assert!(output.timed_out);
        assert!(start.elapsed() < timeout + Duration::from_secs(3));
        // The job stops counting a killed process shortly before Windows signals its handle.
        assert_eq!(
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 2000) },
            WAIT_OBJECT_0
        );
    });
}

#[cfg(windows)]
fn version(name: &str) {
    let sandbox = Sandbox::new().unwrap();
    let output = common::process::run(
        &sandbox,
        name,
        &["--version"],
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    println!(
        "program: {}\nversion:\n{}{}",
        output.program.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.timed_out && output.status.success());
    assert!(!output.stdout.is_empty() || !output.stderr.is_empty());
}

#[cfg(windows)]
#[test]
#[ignore]
fn codex_version() {
    version("codex");
}

#[cfg(windows)]
#[test]
#[ignore]
fn claude_version() {
    version("claude");
}

fn real_home() -> PathBuf {
    PathBuf::from(env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap())
}

/// Fails if the sandbox names the real home's provider folders, or they name one of its sessions.
/// `deleted` lists session IDs that `files` no longer shows.
#[cfg(windows)]
fn assert_isolated(sandbox: &Sandbox, files: &common::Snapshot, deleted: &[&str]) {
    let home = real_home();
    let mut ids: Vec<_> = deleted.iter().map(|id| id.to_string()).collect();
    for (path, state) in files {
        if !matches!(state, Entry::File { .. }) {
            continue;
        }
        let content = fs::read(sandbox.root().join(path)).unwrap();
        if let Some(found) = common::home_mention(&home, &content) {
            panic!("{} mentions {found}", path.display());
        }
        if (path.starts_with("claude/projects") || path.starts_with("codex/sessions"))
            && path.extension().is_some_and(|ext| ext == "jsonl")
        {
            // Codex names rollouts `rollout-<time>-<uuid>`; Claude uses the bare UUID.
            let stem = path.file_stem().unwrap().to_string_lossy();
            let id = match stem.strip_prefix("rollout-") {
                Some(rest) => &rest[rest.len().saturating_sub(36)..],
                None => &stem,
            };
            ids.push(id.to_owned());
        }
    }
    let traces = common::traces(&home, &ids).unwrap();
    assert!(traces.is_empty(), "found in the real home: {traces:?}");
    println!(
        "isolation checked: {} sandbox entries, {} session IDs, no real-home traces",
        files.len(),
        ids.len()
    );
}

#[test]
fn home_mention_matches_every_spelling() {
    let home = PathBuf::from(if cfg!(windows) {
        r"C:\Users\Some One"
    } else {
        "/Users/Some One"
    });
    for text in [
        r"C:\Users\Some One\.claude\CLAUDE.md",
        r#"{"path":"C:\\Users\\Some One\\.codex"}"#,
        r#""{\"path\":\"C:\\\\Users\\\\Some One\\\\.claude\"}""#,
        "c:/users/some one/.CLAUDE/rules",
        r"\\?\C:\USERS\SOME ONE\.codex",
        "/c/Users/Some One/.claude",
    ] {
        assert!(
            common::home_mention(&home, text.as_bytes()).is_some(),
            "missed {text}"
        );
    }
    for text in [
        r"C:\Users\Some One\AppData\Local\Temp\x\profile\.claude",
        r"C:\Users\Other\.claude",
        ".claude",
    ] {
        assert_eq!(common::home_mention(&home, text.as_bytes()), None);
    }
}

#[test]
fn traces_matches_names_only() {
    let sandbox = Sandbox::new().unwrap();
    let home = sandbox.root().join("profile");
    assert!(common::traces(&home, &[]).unwrap().is_empty());
    let sessions = home.join(".codex/sessions");
    let project = home.join(".claude/projects/C--Temp-MASKL-provider-x");
    fs::create_dir_all(&sessions).unwrap();
    fs::create_dir_all(&project).unwrap();
    let rollout = sessions.join("rollout-time-ABC-123.jsonl");
    fs::write(&rollout, b"").unwrap();
    fs::write(sessions.join("other"), b"abc-123 maskl-provider-").unwrap();
    // A link's own name counts; what it points to does not.
    #[cfg(windows)]
    {
        let outside = sandbox.root().join("project");
        fs::write(outside.join("abc-123"), b"").unwrap();
        create_junction(&sandbox, &home.join(".claude").join("link"), &outside);
    }
    let mut found = common::traces(&home, &["abc-123".to_owned()]).unwrap();
    found.sort();
    assert_eq!(found, [project, rollout]);
}

#[cfg(windows)]
fn model_turn(
    sandbox: &Sandbox,
    mock: &common::mock::Mock,
    name: &str,
    args: &[&str],
    extra: &[(&str, &str)],
) -> common::Snapshot {
    version(name);
    println!("command: {name} {args:?}");
    let output = common::process::run_with_env(
        sandbox,
        name,
        args,
        std::time::Duration::from_secs(90),
        extra,
    )
    .unwrap();
    println!(
        "exit: {} (timeout: {})\nstdout:\n{}\nstderr:\n{}",
        output.status,
        output.timed_out,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("mock requests: {:?}", mock.requests());
    let files = snapshot(sandbox.root()).unwrap();
    assert_isolated(sandbox, &files, &[]);
    for (path, state) in &files {
        match state {
            Entry::File { size, .. } => println!("{} ({size} bytes)", path.display()),
            _ => println!("{} ({state:?})", path.display()),
        }
    }
    assert!(!output.timed_out && output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Hello from mock."));
    files
}

#[cfg(windows)]
fn claude_env(url: &str) -> Vec<(&str, &str)> {
    vec![
        ("ANTHROPIC_BASE_URL", url),
        ("ANTHROPIC_API_KEY", "mock-key"),
        ("DISABLE_TELEMETRY", "1"),
        ("DISABLE_AUTOUPDATER", "1"),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
        // Not covered by the line above.
        ("CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL", "1"),
        ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
    ]
}

#[cfg(windows)]
#[test]
#[ignore]
fn claude_creates_session() {
    let sandbox = Sandbox::new().unwrap();
    let mock = common::mock::Mock::start().unwrap();
    let files = model_turn(
        &sandbox,
        &mock,
        "claude",
        &[
            "--debug",
            "-p",
            "--setting-sources",
            "user",
            "--model",
            "claude-sonnet-4-6",
            "--max-turns",
            "1",
            "Say hello.",
        ],
        &claude_env(&mock.url()),
    );
    assert!(mock.requests().contains(&"POST /v1/messages".to_owned()));
    assert!(files.iter().any(|(path, state)| {
        path.starts_with("claude/projects")
            && path.extension().is_some_and(|ext| ext == "jsonl")
            && matches!(state, Entry::File { size, .. } if *size > 0)
    }));
}

#[cfg(windows)]
fn configure_codex_mock(sandbox: &Sandbox, mock: &common::mock::Mock) {
    fs::write(
        sandbox.root().join("codex/config.toml"),
        format!(
            r#"model = "gpt-5"
model_provider = "mock"
approval_policy = "never"
check_for_update_on_startup = false
cli_auth_credentials_store = "file"

[analytics]
enabled = false

# Else Codex fetches its plugin marketplace at startup and leaves files of that in its home.
[features]
plugins = false

[model_providers.mock]
name = "Disposable mock"
base_url = "{}/v1"
env_key = "MASKL_MOCK_API_KEY"
wire_api = "responses"
supports_websockets = false
requires_openai_auth = false
"#,
            mock.url()
        ),
    )
    .unwrap();
}

#[cfg(windows)]
#[test]
#[ignore]
fn codex_creates_session() {
    let sandbox = Sandbox::new().unwrap();
    let mock = common::mock::Mock::start().unwrap();
    configure_codex_mock(&sandbox, &mock);
    let files = model_turn(
        &sandbox,
        &mock,
        "codex",
        &[
            "exec",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "Say hello.",
        ],
        &[("MASKL_MOCK_API_KEY", "mock-key")],
    );
    assert!(mock.requests().contains(&"POST /v1/responses".to_owned()));
    assert!(files.iter().any(|(path, state)| {
        path.starts_with("codex/sessions")
            && path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("rollout-"))
            && path.extension().is_some_and(|ext| ext == "jsonl")
            && matches!(state, Entry::File { size, .. } if *size > 0)
    }));
}

#[cfg(windows)]
#[test]
fn harness_rejects_isolation_overrides() {
    let sandbox = Sandbox::new().unwrap();
    for key in [
        "HOME",
        "codex_home",
        "CLAUDE_CONFIG_DIR",
        "PATH",
        "HTTPS_PROXY",
    ] {
        let result = common::process::run_with_env(
            &sandbox,
            "cmd",
            &[],
            std::time::Duration::ZERO,
            &[(key, "invalid")],
        );
        assert!(
            matches!(result, Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied)
        );
    }
}
