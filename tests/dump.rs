//! Runs the real program with `--dump` and `--plan` on disposable homes.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
const C: &str = "cccccccc-0000-4000-8000-000000000003";
const SECRET: &str = "SECRET-sk-ant-12345";
const PROMPT: &str = "PROMPT-please-fix-my-code";

fn write(root: &Path, name: &str, text: &str) -> u64 {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    text.len() as u64
}

/// Nothing is inherited, so the program cannot find the real provider homes.
fn maskl(root: &Path, arguments: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_maskl"));
    command.args(arguments).env_clear();
    if let Some(folder) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", folder);
    }
    for (name, folder) in [
        ("USERPROFILE", "profile"),
        ("HOME", "profile"),
        ("CODEX_HOME", "codex"),
        ("CODEX_SQLITE_HOME", "codex"),
        ("CLAUDE_CONFIG_DIR", "claude-home"),
        ("TEMP", "temp"),
        ("TMP", "temp"),
        ("PATH", "bin"),
    ] {
        command.env(name, root.join(folder));
    }
    command.output().unwrap()
}

#[test]
fn dump_shows_the_inventory_without_secrets_or_prompts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("temp/claude")).unwrap();
    let cwd = root.join("gone č");

    // Codex: a session, and one that only the database knows. Its name is the first prompt.
    let header = serde_json::json!({"type": "session_meta", "payload":
        {"id": A, "cwd": cwd, "agent_nickname": PROMPT, "instructions": SECRET}});
    let prompt = serde_json::json!({"type": "user", "message": PROMPT, "key": SECRET});
    let name = format!("codex/sessions/2026/12/13/rollout-2026-12-13T12-00-00-{A}.jsonl");
    let codex = write(root, &name, &format!("{header}\n{prompt}\n"));
    let names = [A, B].map(|id| serde_json::json!({"id": id, "thread_name": PROMPT}).to_string());
    write(
        root,
        "codex/session_index.jsonl",
        &(names.join("\n") + "\n"),
    );
    for name in ["codex/history.jsonl", "codex/auth.json"] {
        write(root, name, &format!("{SECRET} {PROMPT}"));
    }
    let database = rusqlite::Connection::open(root.join("codex/state_5.sqlite")).unwrap();
    database
        .execute_batch(&format!(
            "CREATE TABLE threads (id TEXT, rollout_path TEXT, cwd TEXT, title TEXT,
                archived INTEGER, attached_thread_parent_id TEXT);
             CREATE TABLE thread_spawn_edges (parent_thread_id TEXT, child_thread_id TEXT);
             INSERT INTO threads VALUES ('{B}', 'gone.jsonl', 'C:\\', '{PROMPT}', 1, NULL);"
        ))
        .unwrap();
    drop(database);

    // Claude Code: a session with a subagent and every kind of title.
    let rows = [
        serde_json::json!({"type": "user", "sessionId": C, "cwd": cwd, "message": PROMPT}),
        serde_json::json!({"type": "ai-title", "aiTitle": PROMPT}),
        serde_json::json!({"type": "custom-title", "customTitle": SECRET}),
    ];
    let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
    let project = "claude-home/projects/x";
    let mut claude = write(root, &format!("{project}/{C}.jsonl"), &text);
    let agent = serde_json::json!({"type": "user", "sessionId": C, "agentId": "a1", "x": PROMPT});
    let folder = format!("{project}/{C}/subagents");
    claude += write(
        root,
        &format!("{folder}/agent-a1.jsonl"),
        &format!("{agent}\n"),
    );
    let meta = serde_json::json!({"description": PROMPT}).to_string();
    claude += write(root, &format!("{folder}/agent-a1.meta.json"), &meta);
    let memory = write(root, &format!("{project}/memory/MEMORY.md"), SECRET);
    let live = serde_json::json!({"pid": 1, "sessionId": C, "peerToken": SECRET, "name": PROMPT});
    write(root, "claude-home/sessions/1.json", &live.to_string());
    write(root, "claude-home/sessions/1.ab.key", SECRET);
    write(root, "claude-home/.credentials.json", SECRET);
    write(
        root,
        "claude-home/settings.json",
        &format!(r#"{{"env":{{"KEY":"{SECRET}"}}}}"#),
    );

    let output = maskl(root, &["--dump"]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    for hidden in [SECRET, PROMPT, "sk-ant", "please-fix"] {
        assert!(!text.contains(hidden), "{text}");
    }
    let total = claude + memory;
    for expected in [
        format!("project: {} (folder is missing)", cwd.display()),
        format!("session {A}: "),
        format!("1 files, {codex} bytes\n"),
        format!("session {B}: "),
        "0 files, 0 bytes, no session file, only database rows, archived".into(),
        format!("session {C}: "),
        format!("session {C}/a1: "),
        format!("subagent of {C}"),
        format!("total: 2 sessions and subagents, 1 files, {codex} bytes"),
        format!(
            "total: 2 sessions and subagents, 3 files, {total} bytes ({claude} in sessions, {memory} kept), 0 entries"
        ),
    ] {
        assert!(text.contains(&expected), "missing {expected:?} in:\n{text}");
    }
}

/// Every file below the folder with its content.
fn listing(folder: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(listing(&path));
            found.push((path, Vec::new()));
        } else {
            let content = fs::read(&path).unwrap();
            found.push((path, content));
        }
    }
    found.sort();
    found
}

/// Writes its arguments down, and answers only `--version`.
#[cfg(windows)]
const FAKE: &str = r#"
use std::{env, fs, io::Write};
fn main() {
    let program = env::current_exe().unwrap();
    let args: Vec<String> = env::args().skip(1).collect();
    let log = program.with_extension("log");
    let mut log = fs::File::options().append(true).create(true).open(log).unwrap();
    writeln!(log, "{}", args.join(" ")).unwrap();
    match program.file_stem().unwrap().to_str() {
        Some("codex") => println!("codex-cli 0.179.0"),
        _ => println!("2.1.355 (Claude Code)"),
    }
}
"#;

#[cfg(windows)]
#[test]
fn no_flag_can_do_more_than_plan() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for folder in ["bin", "home", "temp/claude"] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    write(root, "fake.rs", FAKE);
    let status = Command::new(option_env!("RUSTC").unwrap_or("rustc"))
        .args(["--edition", "2024", "-o"])
        .args([root.join("bin/codex.exe"), root.join("fake.rs")])
        .status()
        .unwrap();
    assert!(status.success());
    fs::copy(root.join("bin/codex.exe"), root.join("bin/claude.exe")).unwrap();

    let cwd = root.join("project");
    let header = serde_json::json!({"type": "session_meta", "payload": {"id": A, "cwd": cwd}});
    let name = format!("codex/sessions/2026/12/13/rollout-2026-12-13T12-00-00-{A}.jsonl");
    write(root, &name, &format!("{header}\n"));
    let rollout = name
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part));
    let database = rusqlite::Connection::open(root.join("codex/state_5.sqlite")).unwrap();
    database
        .execute_batch(
            "CREATE TABLE threads (id TEXT, rollout_path TEXT, cwd TEXT, archived INTEGER,
                attached_thread_parent_id TEXT);
             CREATE TABLE thread_spawn_edges (parent_thread_id TEXT, child_thread_id TEXT);",
        )
        .unwrap();
    let values = (A, rollout.to_str(), cwd.to_str());
    let sql = "INSERT INTO threads VALUES (?1, ?2, ?3, 0, NULL)";
    database.execute(sql, values).unwrap();
    drop(database);
    let row = serde_json::json!({"type": "user", "sessionId": C, "cwd": cwd, "message": PROMPT});
    write(
        root,
        &format!("claude-home/projects/x/{C}.jsonl"),
        &format!("{row}\n"),
    );

    let before = ["codex", "claude-home", "temp"].map(|folder| listing(&root.join(folder)));
    let project = cwd.to_str().unwrap();
    let plan = |arguments: &[&str]| {
        let output = maskl(root, arguments);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains(PROMPT));
        (output.status.success(), text)
    };
    for (arguments, expected) in [
        (
            ["codex", "delete", A],
            format!("codex --disable=plugins --no-daemon delete --force {A}"),
        ),
        (
            ["codex", "archive", A],
            format!("codex --disable=plugins --no-daemon archive {A}"),
        ),
        (["codex", "unarchive", A], "it is not archived".into()),
        (
            ["codex", "delete-project", project],
            format!("operation: {A}"),
        ),
        (["claude", "delete", C], format!("{C}.jsonl, ")),
        (
            ["claude", "delete-project", project],
            format!("operation: {C}"),
        ),
        (["claude", "archive", C], "no command to archive".into()),
        (["claude", "delete", "--all"], "blocked: --all: ".into()),
    ] {
        let (success, text) = plan(&[&["--plan"][..], &arguments].concat());
        assert!(
            success && text.contains("Nothing was archived or deleted"),
            "{text}"
        );
        // The PC that runs this can have a provider open, which only blocks the session.
        let open = text.contains("blocked: ") && text.contains("close");
        let app = text.contains("quit the app");
        assert!(
            open || app || text.contains(&expected),
            "{expected}: {text}"
        );
    }
    // Nothing like a confirmation is understood.
    for arguments in [
        &["--plan"][..],
        &["--plan", "codex", "delete"],
        &["--plan", "codex", "execute", A],
        &["--plan", "claude", "purge", project],
        &["--yes", "--plan", "codex", "delete", A],
        &["codex", "delete", A, "--plan"],
    ] {
        let (success, text) = plan(arguments);
        assert!(!success && text.contains("Usage"), "{arguments:?}: {text}");
    }
    for flag in ["--yes", "--force", "--execute"] {
        let (_, text) = plan(&["--plan", "codex", "delete", A, flag]);
        assert!(text.contains(&format!("blocked: {flag}: ")), "{text}");
    }

    let after = ["codex", "claude-home", "temp"].map(|folder| listing(&root.join(folder)));
    assert!(before == after, "a plan changed a file");
    for program in ["codex", "claude"] {
        let log = fs::read_to_string(root.join(format!("bin/{program}.log"))).unwrap();
        assert!(log.lines().all(|line| line == "--version"), "{log}");
    }
}

/// `execute` takes only a confirmed plan, and what handles the flags cannot confirm one.
#[test]
fn no_flag_reaches_the_executor() {
    for (name, source) in [
        ("main.rs", include_str!("../src/main.rs")),
        ("preview.rs", include_str!("../src/preview.rs")),
        ("dump.rs", include_str!("../src/dump.rs")),
    ] {
        for forbidden in ["execute::", ".confirm(", "ConfirmedPlan", "remove_file"] {
            assert!(!source.contains(forbidden), "{forbidden} in {name}");
        }
    }
}
