//! Repeats the single session delete with interactive sessions, typed into a pseudo console.

use super::{Entry, Sandbox, Snapshot, claude_delete::*, diff, mock, process, snapshot};
use std::{
    fs,
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const REPLY: &str = "Hello from mock.";

/// The only shell command that a test may request, and only `claude_shell_session_delete` does.
const SHELL_COMMAND: &str = "echo maskl-shell-marker";
const SHELL_OUTPUT: &str = "maskl-shell-marker";

/// First-run questions, without whitespace. The sandbox config should prevent them all.
const DIALOGS: [&str; 2] = ["Yes,Itrustthisfolder", "DoyouwanttousethisAPIkey?"];

/// Answers the first-run screens in advance, in the sandbox only.
fn seed_config(sandbox: &Sandbox, folders: [&Path; 2]) {
    let trusted: Vec<_> = folders
        .iter()
        .flat_map(|folder| {
            let native = folder.to_str().unwrap().to_owned();
            [native.replace('\\', "/"), native]
        })
        .map(|path| {
            format!(
                r#"{path:?}:{{"hasTrustDialogAccepted":true,"hasCompletedProjectOnboarding":true}}"#
            )
        })
        .collect();
    fs::write(
        sandbox.root().join("claude/.claude.json"),
        format!(
            r#"{{"hasCompletedOnboarding":true,"theme":"dark","customApiKeyResponses":{{"approved":["mock-key"],"rejected":[]}},"projects":{{{}}}}}"#,
            trusted.join(",")
        ),
    )
    .unwrap();
}

/// Counts the mock's final answers in all main transcripts. A file in use counts as empty.
fn replies(root: &Path) -> usize {
    let list = |dir: PathBuf| {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries.map(|entry| entry.path())
    };
    list(root.join("claude/projects"))
        .flat_map(list)
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .map(|path| {
            let text = fs::read_to_string(path).unwrap_or_default();
            text.lines()
                .filter(|line| line.contains(r#""type":"assistant""#) && line.contains(REPLY))
                .count()
        })
        .sum()
}

/// Whether `text` holds `token` with no letter or digit next to it.
fn has_token(text: &str, token: &str) -> bool {
    text.match_indices(token).any(|(at, _)| {
        let edge = |c: Option<char>| !c.is_some_and(|c| c.is_ascii_alphanumeric());
        edge(text[..at].chars().next_back()) && edge(text[at + token.len()..].chars().next())
    })
}

/// A path, where it mentions the number, and the session IDs in its name, on a line with the number,
/// and anywhere in its content.
type Mention = (PathBuf, &'static str, [Vec<String>; 3]);

/// Every path outside `temp/claude/s/<number>` that mentions the number. Returns no other content.
fn number_mentions(root: &Path, files: &Snapshot, folder: &Path, ids: &[String]) -> Vec<Mention> {
    let number = folder.file_name().unwrap().to_str().unwrap();
    let within = |text: &str| -> Vec<String> {
        let found = ids.iter().filter(|id| text.contains(id.as_str()));
        found.cloned().collect()
    };
    let mut found = Vec::new();
    for (path, state) in files.iter().filter(|(path, _)| !path.starts_with(folder)) {
        let name = path.to_string_lossy();
        let mut content = String::new();
        if let Entry::File { .. } = state {
            match fs::read(root.join(path)) {
                Ok(bytes) => content = String::from_utf8_lossy(&bytes).into_owned(),
                Err(_) => found.push((path.clone(), "unreadable", Default::default())),
            }
        }
        let place = match (has_token(&name, number), has_token(&content, number)) {
            (false, false) => continue,
            (true, false) => "name",
            (false, true) => "content",
            (true, true) => "name and content",
        };
        let lines: String = content
            .lines()
            .filter(|line| has_token(line, number))
            .collect();
        found.push((
            path.clone(),
            place,
            [within(&name), within(&lines), within(&content)],
        ));
    }
    found
}

/// Reports whether anything links the folders in `temp/claude/s` to a session.
fn print_numbers(title: &str, root: &Path, files: &Snapshot) {
    let ids: Vec<_> = files
        .keys()
        .filter(|path| path.starts_with("claude/projects") && path.components().count() == 4)
        .filter_map(|path| path.file_name()?.to_str()?.strip_suffix(".jsonl"))
        .map(str::to_owned)
        .collect();
    let folders: Vec<_> = files
        .keys()
        .filter(|path| path.parent() == Some(Path::new("temp/claude/s")))
        .collect();
    print_list(&format!("{title}: scratchpad numbers"), &folders);
    for folder in folders {
        let inside = files.keys().filter(|path| path.starts_with(folder));
        print_list(&format!("{title}: paths in {}", folder.display()), inside);
        print_list(
            &format!(
                "{title}: mentions of {} (path, place, session IDs in: name, same line, content)",
                folder.display()
            ),
            number_mentions(root, files, folder, &ids),
        );
    }
}

#[test]
fn number_mentions_reports_session_links() {
    let sandbox = Sandbox::new().unwrap();
    let root = sandbox.root();
    let id = "00000000-0000-4000-8000-00000000000a".to_owned();
    let folder = Path::new("temp/claude/s/123");
    fs::create_dir_all(root.join(folder).join("scratchpad")).unwrap();
    fs::write(root.join("claude/linked"), format!("x\n{id} s\\123\\\n")).unwrap();
    fs::write(root.join("claude/apart"), format!("{id}\n\"123\"")).unwrap();
    fs::write(root.join("claude/longer"), format!("{id} 1234 0123")).unwrap();
    let files = snapshot(root).unwrap();
    let one = || vec![id.clone()];
    assert_eq!(
        number_mentions(root, &files, folder, &one()),
        [
            ("claude/apart".into(), "content", [vec![], vec![], one()]),
            ("claude/linked".into(), "content", [vec![], one(), one()]),
        ]
    );
}

/// Types `prompt` into an interactive session, waits for the answer and leaves with `/exit`.
/// `shell` offers the Bash tool, which may run `SHELL_COMMAND` only.
/// Returns the sandbox as it was after the answer, while the session was still open.
fn interactive(
    sandbox: &Sandbox,
    folder: &Path,
    url: &str,
    before: &[&str],
    prompt: &str,
    shell: bool,
) -> Snapshot {
    let root = sandbox.root();
    let rule = format!("Bash({SHELL_COMMAND})");
    let tools = format!("{TOOLS},Bash");
    let mut args = before.to_vec();
    if shell {
        args.extend(["--allowedTools", &rule]);
    }
    args.extend([
        "--debug",
        "--setting-sources",
        "user",
        "--strict-mcp-config",
        "--model",
        "claude-sonnet-4-6",
        "--permission-mode",
        "acceptEdits",
        "--tools",
        if shell { &tools } else { TOOLS },
    ]);
    println!(
        "\ninteractive: claude {args:?}\nin: {}\ntyped: {prompt}",
        folder.display()
    );
    let mut env = crate::claude_env(url);
    let bash;
    if shell {
        bash = process::git_bash().unwrap();
        println!("{}: {bash}", process::GIT_BASH);
        env.push((process::GIT_BASH, &bash));
    }
    let earlier = replies(root);
    let mut dialogs = DIALOGS.to_vec();
    let mut live = None;
    let (mut stage, mut mark, mut since, mut retries) = (0, 0, Instant::now(), 0);
    let output = process::run_terminal(
        sandbox,
        folder,
        "claude",
        &args,
        Duration::from_secs(120),
        &env,
        |screen| {
            let waited = |seconds| since.elapsed() >= Duration::from_secs(seconds);
            // Enter is sent alone, once the text shows, so that it is not taken for a paste.
            let echoed = |line: &str| {
                let line = line.replace(' ', "");
                waited(3) || screen.get(mark..).is_some_and(|new| new.contains(&line))
            };
            let keys = match stage {
                0 => {
                    if let Some(n) = dialogs.iter().position(|text| screen.contains(text)) {
                        println!("first-run screen: {}", dialogs.remove(n));
                        return Some("1".into());
                    }
                    let ready = ["accepteditson", "?forshortcuts"];
                    ready
                        .iter()
                        .any(|text| screen.contains(text))
                        .then_some(prompt)
                }
                1 => echoed(prompt).then_some("\r"),
                2 if replies(root) > earlier => Some(""),
                // Enter can be lost, and `/exit` must not join the prompt.
                2 if waited(5 * (retries + 1)) => {
                    retries += 1;
                    return Some("\r".into());
                }
                // Let the turn finish.
                3 if waited(2) => match snapshot(root) {
                    Ok(files) => {
                        print_numbers("open session", root, &files);
                        live = Some(files);
                        Some("/exit")
                    }
                    // The session may hold or remove a file just now.
                    Err(error) if waited(12) => panic!("no snapshot of the open session: {error}"),
                    Err(_) => None,
                },
                4 => echoed("/exit").then_some("\r"),
                // The first Enter may only have picked the command from the menu.
                5 if waited(5) => Some("\r"),
                _ => None,
            }?;
            (stage, mark, since) = (stage + 1, screen.len(), Instant::now());
            Some(keys.to_owned())
        },
    )
    .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let words: Vec<_> = text.split_whitespace().collect();
    let shown = words.join(" ");
    let skip = shown.chars().count().saturating_sub(6000);
    println!(
        "exit: {} (timeout: {}, stage: {stage})\nend of the terminal output:\n{}",
        output.status,
        output.timed_out,
        shown.chars().skip(skip).collect::<String>()
    );
    assert!(!output.timed_out, "stopped in stage {stage}");
    assert!(output.status.success());
    live.expect("the session ended before its answer")
}

/// Prints each `history.jsonl` line with A's ID or marker. The prompts are the test's own.
fn print_history(title: &str, root: &Path, a: [&str; 2]) {
    let text = fs::read_to_string(root.join("claude/history.jsonl")).unwrap_or_default();
    println!("\nhistory.jsonl {title}: {} line(s)", text.lines().count());
    print_list(
        "history.jsonl lines of A (number, has ID, has marker, line)",
        text.lines()
            .enumerate()
            .map(|(n, line)| (n + 1, line.contains(a[0]), line.contains(a[1]), line))
            .filter(|(_, id, marker, _)| *id || *marker),
    );
}

/// Where A's ID or marker, given as `a`, is still found outside the places known to keep it.
/// `resumed` also allows the debug log that a failed resume of A writes.
fn unknown_leftovers(
    root: &Path,
    files: &Snapshot,
    a: [&str; 2],
    resumed: bool,
) -> Vec<(PathBuf, &'static str)> {
    let [id, marker] = a;
    let claude = Path::new("claude");
    let log = claude.join("debug").join(format!("{id}.txt"));
    let prompts =
        |path: &Path, place: &str| path == claude.join("history.jsonl") && place == "content";
    let mut found = mentions(root, files, id);
    found.retain(|(path, place)| {
        !(prompts(path, place)
            || *path == claude.join(".claude.json") && *place == "content"
            || *path == claude.join("debug/latest") && *place == "link target"
            || resumed && *path == log)
    });
    let marked = mentions(root, files, marker).into_iter();
    found.extend(marked.filter(|(path, place)| !prompts(path, place)));
    found
}

#[test]
fn unknown_leftovers_allows_only_the_known_places() {
    let sandbox = Sandbox::new().unwrap();
    let root = sandbox.root();
    let (id, marker) = ("00000000-0000-4000-8000-00000000000a", "marker-A-1");
    let log = format!("claude/debug/{id}.txt");
    fs::create_dir(root.join("claude/debug")).unwrap();
    fs::write(root.join("claude/history.jsonl"), format!("{id} {marker}")).unwrap();
    fs::write(root.join("claude/.claude.json"), id).unwrap();
    // The link outlives its target, as after a delete.
    let target = root.join("project").join(id);
    fs::create_dir(&target).unwrap();
    let latest = root.join("claude").join("debug").join("latest");
    crate::create_junction(&sandbox, &latest, &target);
    fs::remove_dir(target).unwrap();
    fs::write(root.join(&log), id).unwrap();
    let check = |resumed| {
        let files = snapshot(root).unwrap();
        unknown_leftovers(root, &files, [id, marker], resumed)
    };
    assert_eq!(check(true), []);
    let log = PathBuf::from(log);
    assert_eq!(check(false), [(log.clone(), "name"), (log, "content")]);
    // The prompt is known only in the history, and the ID only in the listed files.
    fs::write(root.join("claude/.claude.json"), marker).unwrap();
    fs::write(root.join("claude/other"), id).unwrap();
    assert_eq!(
        check(true),
        [
            ("claude/other".into(), "content"),
            ("claude/.claude.json".into(), "content"),
        ]
    );
}

/// Lists everything in the places that only a session with a shell may use.
fn print_shell_paths(title: &str, files: &Snapshot) {
    for place in [
        "claude/session-env",
        "claude/shell-snapshots",
        "temp/claude/s",
    ] {
        let paths = files.keys().filter(|path| path.starts_with(place));
        print_list(&format!("{title}: {place}"), paths);
    }
}

#[test]
#[ignore]
fn claude_interactive_session_delete() {
    delete_interactive_session(false);
}

/// The one test with a shell tool: A and B run `SHELL_COMMAND`, and C is only offered the tool.
#[test]
#[ignore]
fn claude_shell_session_delete() {
    delete_interactive_session(true);
}

fn delete_interactive_session(shell: bool) {
    crate::version("claude");
    let sandbox = Sandbox::new().unwrap();
    let root = sandbox.root();
    let shared = root.join("project").join("shared");
    let other = root.join("project").join("other");
    for folder in [&shared, &other] {
        fs::create_dir(folder).unwrap();
    }
    fs::write(shared.join("notes.txt"), "alpha\nbeta\n").unwrap();
    let large: String = (0..600)
        .map(|n| format!("needle {n:04} {}\n", "x".repeat(80)))
        .collect();
    fs::write(shared.join("large.txt"), large).unwrap();
    seed_config(&sandbox, [&shared, &other]);

    // A comes last, so shared files that name the latest session name A.
    let plan = [
        ("B", &shared, "beta"),
        ("C", &other, ""),
        ("A", &shared, "alpha"),
    ]
    .map(|(label, folder, word)| {
        let marker = format!("marker-{label}-{:016x}", RandomState::new().hash_one(root));
        let mut steps = if word.is_empty() {
            Vec::new()
        } else {
            script(&sandbox, folder, label, word, &marker)
        };
        if shell && !steps.is_empty() {
            let input =
                format!(r#"{{"command":"{SHELL_COMMAND}","description":"Print a marker"}}"#);
            steps.push(("Bash", input));
        }
        (label, folder, marker, steps)
    });
    let (mock, bodies) = scripted_mock(
        plan.each_ref()
            .map(|(_, _, marker, steps)| (marker.clone(), steps.clone())),
    );
    let url = mock.url();

    // 1. Create the sessions.
    let mut files = snapshot(root).unwrap();
    let mut sessions = Vec::new();
    for (label, folder, marker, steps) in &plan {
        let live = interactive(&sandbox, folder, &url, &[], &main_prompt(marker), shell);
        let after = snapshot(root).unwrap();
        print_diff(&format!("session {label}"), &files, &after);
        print_list(
            &format!("session {label}: gone after /exit"),
            diff(&live, &after).removed,
        );
        let session = new_session(label, root, &files, &after);
        if let Some(n) = steps.iter().position(|(name, _)| *name == "Bash") {
            let call = format!(r#""tool_use_id":"toolu_{marker}_{n}""#);
            let text = fs::read_to_string(root.join(session.transcript())).unwrap();
            let log = root
                .join("claude/debug")
                .join(format!("{}.txt", session.id));
            print_list(
                &format!("session {label}: debug lines about the shell"),
                fs::read_to_string(log)
                    .unwrap()
                    .lines()
                    .filter(|line| line.to_lowercase().contains("bash"))
                    .map(|line| line.chars().take(300).collect::<String>())
                    .take(40),
            );
            assert!(
                text.lines().any(|line| line.contains(&call)
                    && line.contains(SHELL_OUTPUT)
                    && !line.contains(r#""is_error":true"#)),
                "the shell command of {label} did not run"
            );
        }
        sessions.push(session);
        files = after;
    }
    println!("\nmock requests: {:?}", mock.requests());
    crate::assert_isolated(&sandbox, &files, &[]);
    let [b, c, a] = sessions.as_slice() else {
        unreachable!()
    };
    let marker_a = &plan[2].2;

    // 2. Report who owns what.
    print_candidates(&sessions, &files);
    print_shell_paths("before the delete", &files);
    let owned = owned_paths(a, [b, c], &files);
    assert_produced(a, &files, &owned);
    if shell {
        let env = std::path::Path::new("claude/session-env").join(&a.id);
        assert!(owned.contains(&env), "A has no {env:?}");
    }
    for needle in [&a.id, marker_a] {
        print_list(
            &format!("other paths that mention {needle}, before the delete"),
            mentions(root, &files, needle)
                .into_iter()
                .filter(|(path, _)| !owned.contains(path)),
        );
    }
    print_history("before the delete", root, [&a.id, marker_a]);
    print_numbers("before the delete", root, &files);

    // 3. Delete A. Only its paths are gone.
    let deleted = delete_owned(&sandbox, &files, &owned, &a.id);
    print_list(
        "leftovers that mention A's ID",
        mentions(root, &deleted, &a.id),
    );
    print_list(
        "leftovers that contain A's marker",
        mentions(root, &deleted, marker_a),
    );
    print_history("after the delete", root, [&a.id, marker_a]);
    print_numbers("after the delete", root, &deleted);
    print_shell_paths("after the delete", &deleted);
    // Checked at the end, so that an unknown leftover does not hide the resumes.
    let unknown = unknown_leftovers(root, &deleted, [&a.id, marker_a], false);

    // 4. B and C still resume, and A does not.
    let mut before = deleted;
    for (session, (_, folder, marker, _)) in [(b, &plan[0]), (c, &plan[1]), (a, &plan[2])] {
        bodies.lock().unwrap().clear();
        let resume = ["--resume", session.id.as_str()];
        if session.id == a.id {
            // Print mode fails with an exit code, where an open screen could wait for a choice.
            let output = claude(&sandbox, folder, &url, &resume, "Continue.");
            assert!(!output.status.success(), "the deleted session resumed");
        } else {
            interactive(&sandbox, folder, &url, &resume, "Continue.", shell);
        }
        let after = snapshot(root).unwrap();
        print_diff(&format!("resume {}", session.label), &before, &after);
        let sent = bodies.lock().unwrap();
        assert!(
            !sent.iter().any(|body| body.contains(marker_a.as_str())),
            "deleted conversation was sent"
        );
        let transcript = session.transcript();
        if session.id == a.id {
            assert!(!after.contains_key(&transcript), "A's transcript came back");
        } else {
            assert!(
                sent.iter().any(|body| body.contains(&main_prompt(marker))),
                "the earlier conversation was not loaded"
            );
            assert_ne!(before[&transcript], after[&transcript]);
        }
        before = after;
    }

    // 5. Nothing reached the real home. A's transcript is gone, so its ID is passed.
    crate::assert_isolated(&sandbox, &before, &[&a.id]);
    for needle in [&a.id, marker_a] {
        print_list(
            &format!("paths that mention {needle} after all resumes"),
            mentions(root, &before, needle),
        );
    }
    assert_eq!(unknown, [], "unknown leftovers after the delete");
    assert_eq!(
        unknown_leftovers(root, &before, [&a.id, marker_a], true),
        [],
        "unknown leftovers after all resumes"
    );
}

/// An interactive Claude Code is killed while it waits for an answer. MASKL deletes its session.
#[test]
#[ignore]
fn claude_executor_deletes_a_crashed_interactive_session() {
    crate::version("claude");
    let sandbox = Sandbox::new().unwrap();
    let root = sandbox.root();
    let folder = root.join("project").join("shared");
    fs::create_dir(&folder).unwrap();
    seed_config(&sandbox, [&folder, &folder]);
    let marker = |label| format!("marker-{label}-{:016x}", RandomState::new().hash_one(root));
    let (kept, crashed) = (marker("B"), marker("A"));
    let prompt = main_prompt(&crashed);

    let held = Arc::new(AtomicBool::new(false));
    let (hold, held_prompt) = (Arc::clone(&held), prompt.clone());
    let mock = mock::Mock::start_with(move |body| {
        // Side requests, such as titles, carry no tools.
        if body.contains(&held_prompt) && body.contains(r#""name":"Read""#) {
            hold.store(true, Ordering::Relaxed);
            let start = Instant::now();
            while hold.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(60) {
                thread::sleep(Duration::from_millis(50));
            }
        }
        None
    })
    .unwrap();
    let url = mock.url();
    let before = snapshot(root).unwrap();
    interactive(&sandbox, &folder, &url, &[], &main_prompt(&kept), false);
    let files = snapshot(root).unwrap();
    let b = new_session("B", root, &before, &files);

    let (mut typed, mut since) = (false, Instant::now());
    let output = process::run_terminal(
        &sandbox,
        &folder,
        "claude",
        &[
            "--debug",
            "--setting-sources",
            "user",
            "--strict-mcp-config",
            "--model",
            "claude-sonnet-4-6",
            "--permission-mode",
            "acceptEdits",
            "--tools",
            TOOLS,
        ],
        Duration::from_secs(25),
        &crate::claude_env(&url),
        |screen| {
            let keys = if !typed {
                screen.contains("accepteditson").then_some(prompt.as_str())
            } else {
                // Enter can be lost.
                let due = since.elapsed() >= Duration::from_secs(3);
                (due && !held.load(Ordering::Relaxed)).then_some("\r")
            }?;
            (typed, since) = (true, Instant::now());
            Some(keys.to_owned())
        },
    )
    .unwrap();
    let reached = held.swap(false, Ordering::Relaxed);
    assert!(output.timed_out, "Claude Code ended by itself");
    assert!(reached, "the prompt was not sent");
    let killed = snapshot(root).unwrap();
    print_diff("crash A", &files, &killed);
    let a = new_session("A", root, &files, &killed);
    print_end(&root.join(a.transcript()));
    let after = execute_delete(&sandbox, &url, &a, [&b, &b]);
    for needle in [&a.id, &crashed] {
        print_list(
            &format!("paths that mention {needle} after the delete"),
            mentions(root, &after, needle),
        );
    }
    let unknown = unknown_leftovers(root, &after, [&a.id, &crashed], false);
    print_list("unknown leftovers", &unknown);
    // The record of the killed process, which the next start of Claude Code removes.
    let record = |path: &Path| {
        path.parent() == Some(Path::new("claude/sessions"))
            && path.extension().is_some_and(|ext| ext == "json")
    };
    assert!(
        unknown
            .iter()
            .all(|(path, place)| record(path) && *place == "content")
    );

    interactive(
        &sandbox,
        &folder,
        &url,
        &["--resume", &b.id],
        "Continue.",
        false,
    );
    let files = snapshot(root).unwrap();
    print_diff("resume B", &after, &files);
    assert_eq!(
        unknown_leftovers(root, &files, [&a.id, &crashed], false),
        []
    );
    crate::assert_isolated(&sandbox, &files, &[&a.id]);
}
