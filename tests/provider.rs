mod common;

use common::{Guard, Sandbox, diff, snapshot};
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
    let home =
        PathBuf::from(env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap());
    for path in [home.clone(), home.join(".codex"), home.join(".claude")] {
        assert!(real_guard.check(&path).is_err());
    }
    assert!(real_guard.check(sandbox.root()).is_ok());
    assert!(sandbox.guard().check(sandbox.root()).is_ok());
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
    let guard = Guard::new(env::temp_dir(), vec![protected]);
    assert!(guard.check(&junction).is_err());
    assert!(
        snapshot(&sandbox.root().join("project"))
            .unwrap()
            .is_empty()
    );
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
    let before = snapshot(&project).unwrap();
    fs::write(project.join("changed"), b"new").unwrap();
    fs::remove_file(project.join("removed")).unwrap();
    fs::write(project.join("added"), b"data").unwrap();
    let result = diff(&before, &snapshot(&project).unwrap());
    assert_eq!(result.added, vec![PathBuf::from("added")]);
    assert_eq!(result.removed, vec![PathBuf::from("removed")]);
    assert_eq!(result.changed, vec![PathBuf::from("changed")]);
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
    let marker = project.join("late-marker");
    let timeout = Duration::from_secs(5);
    let start = Instant::now();
    // The parent waits for a child that publishes its PID before attempting a delayed write.
    let script = "& (Join-Path $PSHOME 'powershell.exe') -NoProfile -NonInteractive -Command 'Set-Content -LiteralPath descendant.pid -Value $PID; Start-Sleep -Seconds 15; Set-Content -LiteralPath late-marker -Value late'";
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
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(start.elapsed() < timeout, "descendant never started");
            thread::sleep(Duration::from_millis(20));
        };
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
        assert_eq!(
            unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) },
            WAIT_OBJECT_0
        );
        assert_eq!(
            fs::symlink_metadata(&marker).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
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
