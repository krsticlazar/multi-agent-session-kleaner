//! Runs the real program with `--dump` on disposable homes.

use std::{
    fs,
    path::Path,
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
fn dump(root: &Path) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_maskl"));
    command.arg("--dump").env_clear();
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

    let output = dump(root);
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
