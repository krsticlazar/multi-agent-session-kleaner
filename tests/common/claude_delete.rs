//! Deletes one Claude Code session by hand and proves that nothing else changes.

use super::{
    Entry, Sandbox, Snapshot, contains, diff,
    executor::{self, Driver, Mode},
    link, mock, process, refused, snapshot,
};
use crate::{
    model::{self, Inventory, RunState},
    proc::{LiveRecord, Processes},
};
use std::{
    fs,
    hash::{BuildHasher, RandomState},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(super) const TOOLS: &str = "Read,Write,Edit,Grep,Agent,TaskCreate";

pub(super) fn is_session_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Whether a component of `path` is `id`, or `id` followed by an extension.
fn carries(path: &Path, id: &str) -> bool {
    path.components().any(|part| {
        part.as_os_str()
            .to_string_lossy()
            .strip_prefix(id)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// Resolves `path`, relative to the sandbox, and refuses links and anything outside it.
pub(super) fn inside(sandbox: &Sandbox, path: &Path) -> io::Result<(PathBuf, fs::Metadata)> {
    let full = sandbox.root().join(path);
    let root = sandbox.guard().check(sandbox.root())?;
    let resolved = sandbox.guard().check(&full)?;
    let metadata = fs::symlink_metadata(&full)?;
    // A link anywhere on the way would resolve to a different path.
    if link(&metadata) || !contains(&root, &resolved) || resolved != root.join(path) {
        return Err(refused());
    }
    Ok((full, metadata))
}

/// Removes one file or one empty folder of session `id`. `path` is relative to the sandbox.
fn remove_owned(sandbox: &Sandbox, path: &Path, id: &str) -> io::Result<()> {
    if !is_session_id(id) || !carries(path, id) {
        return Err(refused());
    }
    let (full, metadata) = inside(sandbox, path)?;
    if metadata.is_dir() {
        fs::remove_dir(full)
    } else {
        fs::remove_file(full)
    }
}

#[test]
fn remove_owned_refuses_other_paths() {
    let sandbox = Sandbox::new().unwrap();
    let other = Sandbox::new().unwrap();
    let id = "00000000-0000-4000-8000-00000000000a";
    let owned = PathBuf::from("claude").join(id);
    let folder = sandbox.root().join(&owned);
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("file"), b"data").unwrap();
    fs::write(sandbox.root().join("project/keep"), b"data").unwrap();
    let foreign = other.root().join("project").join(id);
    fs::write(&foreign, b"data").unwrap();
    let junction = Path::new("claude").join(format!("{id}.link"));
    crate::create_junction(
        &sandbox,
        &sandbox.root().join(&junction),
        &sandbox.root().join("project"),
    );
    let before = snapshot(sandbox.root()).unwrap();
    for path in [
        Path::new("project/keep"),
        &foreign,
        &junction,
        &junction.join("keep"),
    ] {
        assert_eq!(
            remove_owned(&sandbox, path, id).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
            "accepted {path:?}"
        );
    }
    assert!(remove_owned(&sandbox, &owned.join("file"), "").is_err());
    assert!(
        remove_owned(&sandbox, &owned, id).is_err(),
        "removed a full folder"
    );
    assert_eq!(snapshot(sandbox.root()).unwrap(), before);
    assert!(foreign.exists());

    remove_owned(&sandbox, &owned.join("file"), id).unwrap();
    remove_owned(&sandbox, &owned, id).unwrap();
    let result = diff(&before, &snapshot(sandbox.root()).unwrap());
    assert_eq!(result.removed, [owned.clone(), owned.join("file")]);
    assert!(result.added.is_empty() && result.changed.is_empty());
}

pub(super) struct Session {
    pub(super) label: &'static str,
    pub(super) id: String,
    /// `claude/projects/<project>`, relative to the sandbox.
    project: PathBuf,
}

impl Session {
    pub(super) fn transcript(&self) -> PathBuf {
        self.project.join(format!("{}.jsonl", self.id))
    }
}

/// The session whose transcript is the only one that `after` adds.
pub(super) fn new_session(
    label: &'static str,
    root: &Path,
    before: &Snapshot,
    after: &Snapshot,
) -> Session {
    let transcripts: Vec<_> = diff(before, after)
        .added
        .into_iter()
        .filter(|path| {
            path.starts_with("claude/projects")
                && path.components().count() == 4
                && path.extension().is_some_and(|ext| ext == "jsonl")
        })
        .collect();
    let [transcript] = transcripts.as_slice() else {
        panic!("expected one new transcript, found {transcripts:?}");
    };
    let id = transcript.file_stem().unwrap().to_str().unwrap().to_owned();
    assert!(is_session_id(&id), "unexpected session ID {id}");
    println!("\nsession {label}: {id}");
    let failed = fs::read_to_string(root.join(transcript))
        .unwrap()
        .lines()
        .filter(|line| line.contains(r#""is_error":true"#))
        .map(|line| line.chars().take(1500).collect::<String>())
        .collect::<Vec<_>>();
    print_list(&format!("session {label}: failed tool calls"), failed);
    Session {
        label,
        id,
        project: transcript.parent().unwrap().to_owned(),
    }
}

#[test]
fn candidates_take_only_the_exact_temp_folder() {
    let session = Session {
        label: "A",
        id: "00000000-0000-4000-8000-00000000000a".to_owned(),
        project: PathBuf::from("claude/projects/p"),
    };
    let id = &session.id;
    let owned = PathBuf::from(format!("temp/claude/hash/{id}"));
    let files: Snapshot = [
        owned.clone(),
        format!("temp/claude/{id}").into(),
        format!("temp/claude/hash/{id}.other").into(),
        format!("temp/claude/hash/deeper/{id}").into(),
        format!("temp/other/hash/{id}").into(),
    ]
    .map(|path| (path, Entry::Dir))
    .into();
    let found: Vec<_> = candidates(&session, &files)
        .into_iter()
        .filter(|path| path.starts_with("temp"))
        .collect();
    assert_eq!(found, [owned]);
}

/// The plan's candidate paths for one session, relative to the sandbox. They may not exist.
fn candidates(session: &Session, files: &Snapshot) -> Vec<PathBuf> {
    let Session { id, project, .. } = session;
    let claude = Path::new("claude");
    let mut paths = vec![project.join(format!("{id}.jsonl")), project.join(id)];
    paths.extend(
        files
            .keys()
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                path.parent() == Some(project)
                    && (name.starts_with(&format!("{id}.jsonl.superseded-"))
                        || name.starts_with(&format!("{id}.orphaned-")) && name.ends_with(".jsonl"))
            })
            .cloned(),
    );
    for folder in [
        "file-history",
        "session-env",
        "uploads",
        "image-cache",
        "dev-mods",
        "tasks",
    ] {
        paths.push(claude.join(folder).join(id));
    }
    paths.push(claude.join("debug").join(format!("{id}.txt")));
    // Task output lives in `temp/claude/<hash>/<id>`.
    paths.extend(
        files
            .iter()
            .filter(|(path, state)| {
                **state == Entry::Dir
                    && path.file_name().is_some_and(|name| name == id.as_str())
                    && path.parent().and_then(Path::parent) == Some(Path::new("temp/claude"))
            })
            .map(|(path, _)| path.clone()),
    );
    paths
}

/// Every existing path in A's candidates, each checked to carry A's ID and no other session's.
pub(super) fn owned_paths(a: &Session, others: [&Session; 2], files: &Snapshot) -> Vec<PathBuf> {
    let list = candidates(a, files);
    let owned: Vec<_> = files
        .keys()
        .filter(|path| list.iter().any(|candidate| path.starts_with(candidate)))
        .cloned()
        .collect();
    print_list(&format!("delete list for {}", a.label), &owned);
    for path in &owned {
        assert!(carries(path, &a.id), "{path:?} does not carry A's ID");
        assert!(!others.iter().any(|other| carries(path, &other.id)));
        assert!(!matches!(files[path], Entry::Link(_)), "{path:?} is a link");
    }
    owned
}

/// Fails unless `owned` has a file of every kind that a session with tools leaves.
pub(super) fn assert_produced(a: &Session, files: &Snapshot, owned: &[PathBuf]) {
    let list = candidates(a, files);
    let folder = a.project.join(&a.id);
    let temp = list.iter().find(|path| path.starts_with("temp"));
    for path in [
        &a.transcript(),
        &folder.join("subagents"),
        &folder.join("tool-results"),
        &Path::new("claude/file-history").join(&a.id),
        &Path::new("claude/tasks").join(&a.id),
        &Path::new("claude/debug").join(format!("{}.txt", a.id)),
        temp.expect("A produced no temp folder"),
    ] {
        assert!(
            owned
                .iter()
                .any(|p| p.starts_with(path) && matches!(files[p], Entry::File { .. })),
            "A produced no file in {path:?}"
        );
    }
}

/// Deletes `owned`: files first, then the folders that this emptied, children before parents.
/// Proves that nothing else changed.
pub(super) fn delete_owned(
    sandbox: &Sandbox,
    files: &Snapshot,
    owned: &[PathBuf],
    id: &str,
) -> Snapshot {
    let (folders, plain): (Vec<_>, Vec<_>) =
        owned.iter().partition(|path| files[*path] == Entry::Dir);
    for path in plain.into_iter().chain(folders.into_iter().rev()) {
        remove_owned(sandbox, path, id).unwrap_or_else(|error| panic!("{path:?}: {error}"));
    }
    let deleted = snapshot(sandbox.root()).unwrap();
    print_diff("delete", files, &deleted);
    let result = diff(files, &deleted);
    assert_eq!(result.removed, owned);
    assert_eq!(result.added, Vec::<PathBuf>::new());
    assert_eq!(result.changed, Vec::<PathBuf>::new());
    deleted
}

pub(super) fn print_candidates(sessions: &[Session], files: &Snapshot) {
    for session in sessions {
        println!("\n== candidates of session {}", session.label);
        let mut paths = candidates(session, files);
        for part in ["subagents", "tool-results"] {
            paths.push(session.project.join(&session.id).join(part));
        }
        for path in paths {
            let count = files
                .iter()
                .filter(|(p, state)| p.starts_with(&path) && matches!(state, Entry::File { .. }))
                .count();
            let state = match (files.contains_key(&path), count) {
                (false, _) => "not produced".to_owned(),
                (true, count) => format!("produced, {count} file(s)"),
            };
            println!("  {}: {state}", path.display());
        }
    }
}

/// Lists where `needle` appears, without printing any content.
pub(super) fn mentions(
    root: &Path,
    files: &Snapshot,
    needle: &str,
) -> Vec<(PathBuf, &'static str)> {
    let mut found = Vec::new();
    for (path, state) in files {
        if path.to_string_lossy().contains(needle) {
            found.push((path.clone(), "name"));
        }
        match state {
            Entry::Link(target) if target.to_string_lossy().contains(needle) => {
                found.push((path.clone(), "link target"));
            }
            Entry::File { .. }
                if String::from_utf8_lossy(&fs::read(root.join(path)).unwrap())
                    .contains(needle) =>
            {
                found.push((path.clone(), "content"));
            }
            _ => {}
        }
    }
    found
}

pub(super) fn print_list<T: std::fmt::Debug>(title: &str, items: impl IntoIterator<Item = T>) {
    println!("\n== {title}");
    let mut empty = true;
    for item in items {
        println!("  {item:?}");
        empty = false;
    }
    if empty {
        println!("  (none)");
    }
}

/// Prints each path still in `files`, with where it carries A's ID and where A's marker.
fn print_marked(title: &str, root: &Path, files: &Snapshot, paths: &[PathBuf], a: [&str; 2]) {
    let found = a.map(|needle| mentions(root, files, needle));
    print_list(
        &format!("{title} (path, A's ID in, A's marker in)"),
        paths
            .iter()
            .filter(|path| files.contains_key(*path))
            .map(|path| {
                let [id, marker] = found.each_ref().map(|found| {
                    let places = found.iter().filter(|(p, _)| p == path);
                    places.map(|(_, place)| *place).collect::<Vec<_>>()
                });
                (path, id, marker)
            }),
    );
}

pub(super) fn print_diff(title: &str, before: &Snapshot, after: &Snapshot) {
    let result = diff(before, after);
    print_list(&format!("{title}: added"), result.added);
    print_list(&format!("{title}: changed"), result.changed);
    print_list(&format!("{title}: removed"), result.removed);
}

pub(super) fn main_prompt(marker: &str) -> String {
    format!("Session {marker}")
}

/// The tool calls the mock asks for: only the tools in `TOOLS`, only paths in the sandbox.
pub(super) fn script(
    sandbox: &Sandbox,
    folder: &Path,
    label: &str,
    word: &str,
    marker: &str,
) -> Vec<(&'static str, String)> {
    let folder_path = sandbox.guard().check(folder).unwrap();
    let root = sandbox.guard().check(sandbox.root()).unwrap();
    assert!(contains(&root, &folder_path));
    let json = |name: &str| format!("{:?}", folder.join(name).to_str().unwrap());
    let (created, notes, large) = (
        json(&format!("created-{label}.txt")),
        json("notes.txt"),
        json("large.txt"),
    );
    vec![
        (
            "Write",
            format!(r#"{{"file_path":{created},"content":"first\n"}}"#),
        ),
        (
            "Edit",
            format!(r#"{{"file_path":{created},"old_string":"first","new_string":"second"}}"#),
        ),
        ("Read", format!(r#"{{"file_path":{notes}}}"#)),
        // The file existed before the session, so its old content needs a backup.
        (
            "Edit",
            format!(
                r#"{{"file_path":{notes},"old_string":"{word}","new_string":"{word} by {label}"}}"#
            ),
        ),
        (
            "Grep",
            format!(
                r#"{{"pattern":"needle","path":{large},"output_mode":"content","head_limit":0}}"#
            ),
        ),
        (
            "TaskCreate",
            format!(r#"{{"subject":"Task of {marker}","description":"Disposable task"}}"#),
        ),
        (
            "Agent",
            format!(
                r#"{{"description":"Disposable subagent","prompt":"Subagent of {marker}","subagent_type":"general-purpose","run_in_background":false}}"#
            ),
        ),
    ]
}

/// Starts a mock that plays each script to the conversation with its marker, and logs all bodies.
pub(super) fn scripted_mock(
    scripts: [(String, Vec<(&'static str, String)>); 3],
) -> (mock::Mock, Arc<Mutex<Vec<String>>>) {
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&bodies);
    let mock = mock::Mock::start_with(move |body| {
        log.lock().unwrap().push(body.to_owned());
        // Side requests, such as titles, carry no tools. A subagent lacks the main prompt.
        let (marker, steps) = scripts.iter().find(|(marker, _)| {
            body.contains(&main_prompt(marker)) && body.contains(r#""name":"Write""#)
        })?;
        steps.iter().enumerate().find_map(|(n, (name, input))| {
            let id = format!("toolu_{marker}_{n}");
            (!body.contains(&format!(r#""tool_use_id":"{id}""#)))
                .then(|| mock::tool_call(&id, name, input))
        })
    })
    .unwrap();
    (mock, bodies)
}

pub(super) fn claude(
    sandbox: &Sandbox,
    folder: &Path,
    url: &str,
    before: &[&str],
    prompt: &str,
) -> process::RunOutput {
    let timeout = Duration::from_secs(90);
    let output = claude_watched(sandbox, folder, url, before, prompt, timeout, |_| {});
    assert!(!output.timed_out);
    output
}

/// `claude`, calling `watch` once it runs. It is killed `timeout` after `watch` returns.
fn claude_watched(
    sandbox: &Sandbox,
    folder: &Path,
    url: &str,
    before: &[&str],
    prompt: &str,
    timeout: Duration,
    watch: impl FnOnce(u32),
) -> process::RunOutput {
    let mut args = before.to_vec();
    args.extend([
        "--debug",
        "-p",
        "--setting-sources",
        "user",
        "--strict-mcp-config",
        "--model",
        "claude-sonnet-4-6",
        "--permission-mode",
        "acceptEdits",
        "--tools",
        TOOLS,
        "--max-turns",
        "20",
        prompt,
    ]);
    println!("\ncommand: claude {args:?}\nin: {}", folder.display());
    let mut env = crate::claude_env(url);
    // Print mode keeps no file history without this.
    env.push(("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING", "1"));
    let output =
        process::run_watched(sandbox, folder, "claude", &args, timeout, &env, watch).unwrap();
    println!(
        "exit: {} (timeout: {})\nstdout:\n{}\nstderr:\n{}",
        output.status,
        output.timed_out,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn assert_answered(output: &process::RunOutput) {
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Hello from mock."));
}

/// Sessions A and B with tool calls in one project, and C in another with a similar name.
struct Trio {
    mock: mock::Mock,
    bodies: Arc<Mutex<Vec<String>>>,
    sessions: Vec<Session>,
    /// The project folder and the marker of each session.
    places: [(PathBuf, String); 3],
    files: Snapshot,
}

fn trio(sandbox: &Sandbox) -> Trio {
    crate::version("claude");
    let root = sandbox.root();
    let shared = root.join("project").join("my_app");
    let similar = root.join("project").join("my-app");
    for folder in [&shared, &similar] {
        fs::create_dir(folder).unwrap();
    }
    fs::write(shared.join("notes.txt"), "alpha\nbeta\n").unwrap();
    let large: String = (0..600)
        .map(|n| format!("needle {n:04} {}\n", "x".repeat(80)))
        .collect();
    fs::write(shared.join("large.txt"), large).unwrap();

    let plan = [
        ("A", &shared, "alpha"),
        ("B", &shared, "beta"),
        ("C", &similar, ""),
    ]
    .map(|(label, folder, word)| {
        let marker = format!("marker-{label}-{:016x}", RandomState::new().hash_one(root));
        let steps = if word.is_empty() {
            Vec::new()
        } else {
            script(sandbox, folder, label, word, &marker)
        };
        (label, folder, marker, steps)
    });

    let (mock, bodies) = scripted_mock(
        plan.each_ref()
            .map(|(_, _, marker, steps)| (marker.clone(), steps.clone())),
    );
    let url = mock.url();

    let mut files = snapshot(root).unwrap();
    let mut sessions = Vec::new();
    for (label, folder, marker, _) in &plan {
        let output = claude(sandbox, folder, &url, &[], &main_prompt(marker));
        assert_answered(&output);
        let after = snapshot(root).unwrap();
        print_diff(&format!("session {label}"), &files, &after);
        sessions.push(new_session(label, root, &files, &after));
        files = after;
    }
    println!("\nmock requests: {:?}", mock.requests());
    crate::assert_isolated(sandbox, &files, &[]);
    Trio {
        mock,
        bodies,
        sessions,
        places: plan.map(|(_, folder, marker, _)| (folder.clone(), marker)),
        files,
    }
}

#[test]
#[ignore]
fn claude_executor_deletes_one_session() {
    deletes_one_session(Driver::Executor);
}

#[test]
#[ignore]
fn claude_gui_deletes_one_session() {
    deletes_one_session(Driver::Window);
}

fn deletes_one_session(driver: Driver) {
    let sandbox = Sandbox::new().unwrap();
    let Trio {
        mock,
        bodies,
        sessions,
        places,
        files,
    } = trio(&sandbox);
    let [a, b, c] = sessions.as_slice() else {
        unreachable!()
    };
    let mut owned = owned_paths(a, [b, c], &files);
    assert_produced(a, &files, &owned);
    // The executor deletes A and C in one plan, from two project folders. B shares A's and stays.
    let mut targets = vec![a.id.as_str()];
    if driver == Driver::Executor {
        targets.push(&c.id);
        owned.extend(owned_paths(c, [a, b], &files));
        owned.sort();
    }
    let url = mock.url();
    let env = crate::claude_env(&url);
    let answer = executor::run(&sandbox, driver, "claude", &targets, Mode::Execute, &env);
    let after = snapshot(sandbox.root()).unwrap();
    print_diff("executor", &files, &after);
    answer.assert_deleted(targets.len());
    let result = diff(&files, &after);
    assert_eq!(result.removed, owned);
    assert_eq!(result.added, Vec::<PathBuf>::new());
    assert_eq!(result.changed, Vec::<PathBuf>::new());

    // B first: it survives. Every deleted session fails to resume.
    for (session, (folder, marker)) in [(b, &places[1]), (c, &places[2]), (a, &places[0])] {
        bodies.lock().unwrap().clear();
        let resume = ["--resume", session.id.as_str()];
        let output = claude(&sandbox, folder, &url, &resume, "Continue.");
        let sent = bodies.lock().unwrap();
        let deleted = targets.contains(&session.id.as_str());
        // No request carries the prompt of a deleted session.
        for (other, (_, gone)) in sessions.iter().zip(&places) {
            if targets.contains(&other.id.as_str()) {
                assert!(!sent.iter().any(|body| body.contains(gone.as_str())));
            }
        }
        if deleted {
            assert!(!output.status.success(), "the deleted session resumed");
        } else {
            assert_answered(&output);
            assert!(sent.iter().any(|body| body.contains(&main_prompt(marker))));
        }
    }
    let files = snapshot(sandbox.root()).unwrap();
    crate::assert_isolated(&sandbox, &files, &targets);
}

/// A subagent spawns a subagent of its own; deleting the session takes the files of both levels.
#[test]
#[ignore]
fn claude_executor_deletes_nested_subagents() {
    let sandbox = Sandbox::new().unwrap();
    crate::version("claude");
    let root = sandbox.root();
    let folder = root.join("project").join("nested");
    fs::create_dir(&folder).unwrap();
    let marker = format!("marker-A-{:016x}", RandomState::new().hash_one(root));
    let kept = format!("marker-B-{:016x}", RandomState::new().hash_one(root));
    // Each prompt is what tells the three conversations apart.
    let prompts = [
        main_prompt(&marker),
        format!("Subagent of {marker}"),
        format!("Nested subagent of {marker}"),
    ];

    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let (log, levels) = (Arc::clone(&bodies), prompts.clone());
    let mock = mock::Mock::start_with(move |body| {
        log.lock().unwrap().push(body.to_owned());
        // Side requests, such as titles, carry no tools.
        if !body.contains(r#""name":"Read""#) {
            return None;
        }
        // A conversation also quotes the prompt it gave its child, never its parent's.
        let level = levels.iter().position(|prompt| body.contains(prompt))?;
        let prompt = levels.get(level + 1)?;
        let id = format!("toolu_level_{level}");
        (!body.contains(&format!(r#""tool_use_id":"{id}""#))).then(|| {
            let input = format!(
                r#"{{"description":"Disposable subagent","prompt":"{prompt}","subagent_type":"general-purpose","run_in_background":false}}"#
            );
            mock::tool_call(&id, "Agent", &input)
        })
    })
    .unwrap();
    let url = mock.url();

    let mut files = snapshot(root).unwrap();
    let mut sessions = Vec::new();
    for (label, prompt) in [("A", prompts[0].clone()), ("B", main_prompt(&kept))] {
        assert_answered(&claude(&sandbox, &folder, &url, &[], &prompt));
        let after = snapshot(root).unwrap();
        print_diff(&format!("session {label}"), &files, &after);
        sessions.push(new_session(label, root, &files, &after));
        files = after;
    }
    crate::assert_isolated(&sandbox, &files, &[]);
    let [a, b] = sessions.as_slice() else {
        unreachable!()
    };

    // The nested subagent ran and its parent got an answer, not a refusal.
    let sent = std::mem::take(&mut *bodies.lock().unwrap());
    assert!(
        sent.iter()
            .any(|body| body.contains(&prompts[2]) && !body.contains(&prompts[1])),
        "no nested subagent ran"
    );
    let owned = owned_paths(a, [b, b], &files);
    let subagents = a.project.join(&a.id).join("subagents");
    for prompt in &prompts[1..] {
        let transcripts: Vec<_> = owned
            .iter()
            .filter(|path| {
                path.starts_with(&subagents)
                    && path.extension().is_some_and(|ext| ext == "jsonl")
                    && fs::read_to_string(root.join(path))
                        .unwrap()
                        .lines()
                        .next()
                        .is_some_and(|line| line.contains(prompt.as_str()))
            })
            .collect();
        assert_eq!(transcripts.len(), 1, "transcript of {prompt:?}");
        let meta = transcripts[0].with_extension("meta.json");
        let text = fs::read_to_string(root.join(&meta)).unwrap();
        println!("\n{}\n{}\n{text}", transcripts[0].display(), meta.display());
    }

    let env = crate::claude_env(&url);
    let answer = executor::run(
        &sandbox,
        Driver::Executor,
        "claude",
        &[&a.id],
        Mode::Execute,
        &env,
    );
    let after = snapshot(root).unwrap();
    print_diff("executor", &files, &after);
    answer.assert_deleted(1);
    let result = diff(&files, &after);
    assert_eq!(result.removed, owned);
    assert_eq!(result.added, Vec::<PathBuf>::new());
    assert_eq!(result.changed, Vec::<PathBuf>::new());
    for needle in [&a.id, &marker] {
        let left = mentions(root, &after, needle);
        assert!(left.is_empty(), "A is still in {left:?}");
    }

    for (session, resumes) in [(b, true), (a, false)] {
        bodies.lock().unwrap().clear();
        let output = claude(
            &sandbox,
            &folder,
            &url,
            &["--resume", &session.id],
            "Continue.",
        );
        let sent = bodies.lock().unwrap();
        assert!(!sent.iter().any(|body| body.contains(&marker)));
        if resumes {
            assert_answered(&output);
            assert!(sent.iter().any(|body| body.contains(&main_prompt(&kept))));
        } else {
            assert!(!output.status.success(), "the deleted session resumed");
        }
    }
    crate::assert_isolated(&sandbox, &snapshot(root).unwrap(), &[&a.id]);
}

fn can_link(root: &Path) -> bool {
    let probe = root.join("link-probe");
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_file("target", &probe);
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink("target", &probe);
    let linked = made.is_ok();
    if linked {
        fs::remove_file(&probe).unwrap();
    }
    linked
}

#[test]
#[ignore]
fn claude_single_session_delete() {
    // 1. Create the sessions.
    let sandbox = Sandbox::new().unwrap();
    let root = sandbox.root();
    // Claude makes debug/latest only where Windows lets this process create a file symlink.
    let links = can_link(root);
    let Trio {
        mock,
        bodies,
        sessions,
        places,
        mut files,
    } = trio(&sandbox);
    let url = mock.url();
    let shared = &places[0].0;
    let [a, b, c] = sessions.as_slice() else {
        unreachable!()
    };
    let marker_a = &places[0].1;
    let transcript_a = a.transcript();

    // 2. Resume A, which makes it the most recently used session.
    bodies.lock().unwrap().clear();
    let output = claude(&sandbox, shared, &url, &["--resume", &a.id], "Continue.");
    assert_answered(&output);
    assert!(
        bodies
            .lock()
            .unwrap()
            .iter()
            .any(|body| body.contains(&main_prompt(marker_a))),
        "the earlier conversation was not loaded"
    );
    let after = snapshot(root).unwrap();
    print_diff("resume A before the delete", &files, &after);
    assert_ne!(files[&transcript_a], after[&transcript_a]);
    let resumed = diff(&files, &after).added;
    files = after;
    print_marked(
        "created by the resume of A",
        root,
        &files,
        &resumed,
        [&a.id, marker_a],
    );
    let debug = Path::new("claude/debug");
    let store = Path::new("claude/plugins/store");
    let latest = debug.join("latest");
    let log_a = debug.join(format!("{}.txt", a.id));
    let newest = if links {
        let Some(Entry::Link(target)) = files.get(&latest) else {
            panic!("debug/latest is not a link");
        };
        println!("\ndebug/latest before the delete: {}", target.display());
        // The resume logs under A's ID and under a second ID; the link may name either log.
        let newest = debug.join(target.file_name().unwrap());
        assert!(
            newest == log_a || resumed.contains(&newest),
            "debug/latest does not point to A's resume"
        );
        Some(newest)
    } else {
        assert!(
            !files.contains_key(&latest),
            "debug/latest without symlinks"
        );
        None
    };
    // 3. Report who owns what.
    print_candidates(&sessions, &files);
    let owned = owned_paths(a, [b, c], &files);
    print_list(
        "other paths that mention A's ID, before the delete",
        mentions(root, &files, &a.id)
            .into_iter()
            .filter(|(path, _)| !owned.contains(path)),
    );
    assert_produced(a, &files, &owned);
    for path in &owned {
        assert!(!path.starts_with(store), "{path:?} is a shared plugin file");
    }

    // 4. Delete A.
    let deleted = delete_owned(&sandbox, &files, &owned, &a.id);

    // 5. What is left of A.
    print_list(
        "leftovers that mention A's ID",
        mentions(root, &deleted, &a.id),
    );
    print_list(
        "leftovers that contain A's marker",
        mentions(root, &deleted, marker_a),
    );
    print_marked(
        "leftovers created by the resume of A",
        root,
        &deleted,
        &resumed,
        [&a.id, marker_a],
    );
    if let Some(newest) = &newest {
        let Entry::Link(target) = &deleted[&latest] else {
            unreachable!("the delete changed nothing else")
        };
        println!(
            "\ndebug/latest after the delete: {} (target exists: {})",
            target.display(),
            deleted.contains_key(newest)
        );
    } else {
        assert!(!deleted.contains_key(&latest));
    }
    // A built-in plugin's shared file records the last session's ID, never its conversation.
    let known = |path: &Path, place: &str, needle: &str| {
        place == "content" && path.parent() == Some(store) && needle == a.id
    };
    let unexpected: Vec<_> = [a.id.as_str(), marker_a]
        .into_iter()
        .flat_map(|needle| {
            let found = mentions(root, &deleted, needle).into_iter();
            found.filter(move |(path, place)| !known(path, place, needle))
        })
        .collect();
    assert!(unexpected.is_empty(), "A is still in {unexpected:?}");
    println!("\n== paths the plan keeps");
    for name in [
        ".claude.json",
        "history.jsonl",
        "paste-cache",
        "plans",
        "shell-snapshots",
        "backups",
    ] {
        let present = deleted.contains_key(&Path::new("claude").join(name));
        println!(
            "  {name}: {}",
            if present { "present" } else { "not produced" }
        );
    }

    // 6. B and C still resume, and A does not.
    let mut before = deleted;
    for (session, (folder, marker)) in [(b, &places[1]), (c, &places[2]), (a, &places[0])] {
        bodies.lock().unwrap().clear();
        let output = claude(
            &sandbox,
            folder,
            &url,
            &["--resume", &session.id],
            "Continue.",
        );
        let after = snapshot(root).unwrap();
        print_diff(&format!("resume {}", session.label), &before, &after);
        let returned = after
            .keys()
            .filter(|path| carries(path, &a.id) && !before.contains_key(*path));
        print_list(
            &format!("A's files back after resume {}", session.label),
            returned,
        );
        let sent = bodies.lock().unwrap();
        assert!(
            !sent.iter().any(|body| body.contains(marker_a.as_str())),
            "deleted conversation was sent"
        );
        let transcript = session.transcript();
        if session.id == a.id {
            assert!(!output.status.success(), "the deleted session resumed");
            assert!(!after.contains_key(&transcript), "A's transcript came back");
        } else {
            assert_answered(&output);
            assert!(
                sent.iter().any(|body| body.contains(&main_prompt(marker))),
                "the earlier conversation was not loaded"
            );
            assert_ne!(before[&transcript], after[&transcript]);
        }
        before = after;
    }

    // 7. Nothing reached the real home. A's transcript is gone, so its ID is passed.
    crate::assert_isolated(&sandbox, &before, &[&a.id]);
    print_list(
        "paths that mention A's ID after all resumes",
        mentions(root, &before, &a.id),
    );
    print_list(
        "paths that contain A's marker after all resumes",
        mentions(root, &before, marker_a),
    );
}

/// A's project folder is gone. MASKL deletes A alone; B and the project memory stay.
#[test]
#[ignore]
fn claude_executor_deletes_a_session_without_its_folder() {
    let sandbox = Sandbox::new().unwrap();
    let Trio {
        mock,
        bodies,
        sessions,
        places,
        files,
    } = trio(&sandbox);
    let [a, b, c] = sessions.as_slice() else {
        unreachable!()
    };
    assert_eq!(a.project, b.project);
    let memory = a.project.join("memory");
    fs::create_dir_all(sandbox.root().join(&memory)).unwrap();
    let memory = memory.join("MEMORY.md");
    fs::write(sandbox.root().join(&memory), "Disposable memory.\n").unwrap();
    let folder = &places[0].0;
    fs::remove_dir_all(sandbox.guard().check(folder).unwrap()).unwrap();

    let before = snapshot(sandbox.root()).unwrap();
    let owned = owned_paths(a, [b, c], &before);
    assert_produced(a, &files, &owned);
    let url = mock.url();
    let env = crate::claude_env(&url);
    let answer = executor::run(
        &sandbox,
        Driver::Executor,
        "claude",
        &[&a.id],
        Mode::Execute,
        &env,
    );
    let after = snapshot(sandbox.root()).unwrap();
    print_diff("executor", &before, &after);
    answer.assert_deleted(1);
    let result = diff(&before, &after);
    assert_eq!(result.removed, owned);
    assert_eq!(result.added, Vec::<PathBuf>::new());
    assert_eq!(result.changed, Vec::<PathBuf>::new());
    assert!(after.contains_key(&memory), "the project memory is gone");

    // Only to resume: Claude Code finds a session by the folder it starts in.
    fs::create_dir(folder).unwrap();
    for (session, resumes) in [(b, true), (a, false)] {
        bodies.lock().unwrap().clear();
        let resume = ["--resume", session.id.as_str()];
        let output = claude(&sandbox, folder, &url, &resume, "Continue.");
        let sent = bodies.lock().unwrap();
        assert!(!sent.iter().any(|body| body.contains(&places[0].1)));
        if resumes {
            assert_answered(&output);
            assert!(
                sent.iter()
                    .any(|body| body.contains(&main_prompt(&places[1].1)))
            );
        } else {
            assert!(!output.status.success(), "the deleted session resumed");
        }
    }
    let files = snapshot(sandbox.root()).unwrap();
    crate::assert_isolated(&sandbox, &files, &[&a.id]);
}

/// Reads the real process list while a sandbox Claude Code waits for its answer. The user's own
/// Claude Code may be running, so the entry of this very process ID must count as Claude.
#[test]
#[ignore]
fn claude_running_process_is_recognised() {
    let sandbox = Sandbox::new().unwrap();
    crate::version("claude");
    let asked = Arc::new(AtomicBool::new(false));
    let asking = Arc::clone(&asked);
    let mock = mock::Mock::start_with(move |body| {
        if body.contains(r#""name":"Read""#) && !asking.swap(true, Ordering::Relaxed) {
            thread::sleep(Duration::from_secs(15));
        }
        None
    })
    .unwrap();
    let url = mock.url();
    let mut pid = None;
    let output = process::run_watched(
        &sandbox,
        &sandbox.root().join("project"),
        "claude",
        &[
            "-p",
            "--setting-sources",
            "user",
            "--strict-mcp-config",
            "--model",
            "claude-sonnet-4-6",
            "--max-turns",
            "1",
            "Say hello.",
        ],
        Duration::from_secs(90),
        &crate::claude_env(&url),
        |id| {
            let start = Instant::now();
            while !asked.load(Ordering::Relaxed) {
                assert!(start.elapsed() < Duration::from_secs(60), "no request");
                thread::sleep(Duration::from_millis(50));
            }
            assert!(counts_as_claude(id), "PID {id} is not seen as Claude");
            pid = Some(id);
        },
    )
    .unwrap();
    assert!(
        output.program.ends_with("claude.exe"),
        "{:?}",
        output.program
    );
    assert_answered(&output);
    let pid = pid.unwrap();
    assert!(!counts_as_claude(pid), "PID {pid} still counts");
    println!("PID {pid} counted as Claude while it ran, and not after");
    let files = snapshot(sandbox.root()).unwrap();
    crate::assert_isolated(&sandbox, &files, &[]);
}

/// Whether the process list holds `pid` as a Claude process. MASKL tells this
/// only through the state of a session with a live record, so one is made up for `pid`.
fn counts_as_claude(pid: u32) -> bool {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let record: LiveRecord = serde_json::from_value(serde_json::json!({
        "pid": pid,
        "sessionId": "probe",
        "startedAt": millis,
    }))
    .unwrap();
    let mut inventory = Inventory {
        sessions: vec![model::Session::new("probe".into())],
        ..Inventory::default()
    };
    Processes::read().set_claude_states(&[record], &mut inventory);
    inventory.sessions[0].state == RunState::Alive
}

/// Deletes `gone` through the executor and proves that only its own files are removed.
pub(super) fn execute_delete(
    sandbox: &Sandbox,
    url: &str,
    gone: &Session,
    others: [&Session; 2],
) -> Snapshot {
    let before = snapshot(sandbox.root()).unwrap();
    let owned = owned_paths(gone, others, &before);
    let env = crate::claude_env(url);
    let answer = executor::run(
        sandbox,
        Driver::Executor,
        "claude",
        &[&gone.id],
        Mode::Execute,
        &env,
    );
    let after = snapshot(sandbox.root()).unwrap();
    print_diff(&format!("delete {}", gone.label), &before, &after);
    answer.assert_deleted(1);
    let result = diff(&before, &after);
    assert_eq!(result.removed, owned);
    assert_eq!(result.added, Vec::<PathBuf>::new());
    assert_eq!(result.changed, Vec::<PathBuf>::new());
    after
}

/// The tool results in the conversation that a request sends.
fn tool_results(body: &str) -> Vec<serde_json::Value> {
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let blocks = messages.iter().filter_map(|m| m["content"].as_array());
    blocks
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .map(|block| block["content"].clone())
        .collect()
}

/// F and G are forks of A, which has a subagent and tool results. H is a fork of C, which has none.
/// Deleting a fork leaves its source and the other fork. A fork of a deleted source still resumes,
/// but the files of the source's large tool results are gone.
#[test]
#[ignore]
fn claude_executor_deletes_forks_and_their_sources() {
    let sandbox = Sandbox::new().unwrap();
    let root = sandbox.root();
    let Trio {
        mock,
        bodies,
        sessions,
        places,
        ..
    } = trio(&sandbox);
    let [a, b, c] = sessions.as_slice() else {
        unreachable!()
    };
    let url = mock.url();
    let resume = |session: &Session, folder: &Path, marker: &str, extra: &[&str]| {
        bodies.lock().unwrap().clear();
        let mut args = vec!["--resume", session.id.as_str()];
        args.extend(extra);
        assert_answered(&claude(&sandbox, folder, &url, &args, "Continue."));
        let sent = bodies.lock().unwrap();
        assert!(
            sent.iter().any(|body| body.contains(&main_prompt(marker))),
            "the earlier conversation was not loaded"
        );
        let sent = sent.iter().find(|body| body.contains(r#""name":"Write""#));
        tool_results(sent.expect("no request of the main conversation"))
    };
    let fork = |label, source: &Session, (folder, marker): &(PathBuf, String)| {
        let before = snapshot(root).unwrap();
        resume(source, folder, marker, &["--fork-session"]);
        let after = snapshot(root).unwrap();
        print_diff(&format!("fork {label}"), &before, &after);
        assert_eq!(before[&source.transcript()], after[&source.transcript()]);
        new_session(label, root, &before, &after)
    };
    let f = fork("F", a, &places[0]);
    let g = fork("G", a, &places[0]);
    let h = fork("H", c, &places[2]);

    execute_delete(&sandbox, &url, &f, [a, &g]);
    resume(a, &places[0].0, &places[0].1, &[]);
    resume(&g, &places[0].0, &places[0].1, &[]);
    for (source, fork, place) in [(a, &g, &places[0]), (c, &h, &places[2])] {
        let results = resume(fork, &place.0, &place.1, &[]);
        let before = snapshot(root).unwrap();
        // A large tool result is a file in the source's folder, and the fork only names it.
        let text = fs::read_to_string(root.join(fork.transcript())).unwrap();
        let named: Vec<_> = owned_paths(source, [fork, b], &before)
            .into_iter()
            .filter(|path| matches!(before[path], Entry::File { .. }))
            .filter(|path| {
                let full = format!("{:?}", root.join(path).to_str().unwrap());
                let escaped = format!("{full:?}");
                [full.trim_matches('"'), escaped.trim_matches(['"', '\\'])]
                    .iter()
                    .any(|path| text.contains(path))
            })
            .collect();
        print_list(
            &format!("files of {} that {} names", source.label, fork.label),
            &named,
        );
        let shared = source.project.join(&source.id).join("tool-results");
        assert!(named.iter().all(|path| path.starts_with(&shared)));
        assert_eq!(named.is_empty(), source.id == c.id);
        let after = execute_delete(&sandbox, &url, source, [fork, b]);
        print_list(
            &format!("paths that mention {} after its delete", source.label),
            mentions(root, &after, &source.id),
        );
        // The fork sends the same as before, so it loses only the files named above.
        assert_eq!(resume(fork, &place.0, &place.1, &[]), results);
    }
    resume(b, &places[1].0, &places[1].1, &[]);
    let files = snapshot(root).unwrap();
    crate::assert_isolated(&sandbox, &files, &[&f.id, &a.id, &c.id]);
}

/// Prints how the file ends, without its content.
pub(super) fn print_end(path: &Path) {
    let bytes = fs::read(path).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    let last = text.lines().last().unwrap_or_default();
    let kind = serde_json::from_str::<serde_json::Value>(last).map(|v| v["type"].to_string());
    println!(
        "\n{}: {} line(s), ends with a newline: {}, type of the last record: {kind:?}",
        path.display(),
        text.lines().count(),
        bytes.ends_with(b"\n")
    );
}

/// Claude Code is killed in the middle of a turn: right after the prompt, while it waits for the
/// first answer, after tool calls, and while a subagent waits. MASKL deletes each session, except
/// one that was killed before its transcript named the project folder. B stays.
#[test]
#[ignore]
fn claude_executor_deletes_crashed_sessions() {
    let sandbox = Sandbox::new().unwrap();
    crate::version("claude");
    let root = sandbox.root();
    let folder = root.join("project").join("crash");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("notes.txt"), "alpha\nbeta\n").unwrap();
    let large: String = (0..600)
        .map(|n| format!("needle {n:04} {}\n", "x".repeat(80)))
        .collect();
    fs::write(folder.join("large.txt"), large).unwrap();
    let marker = |label| format!("marker-{label}-{:016x}", RandomState::new().hash_one(root));
    let kept = marker("B");
    let [early, first, tools, agent] = ["early", "first", "tools", "agent"].map(marker);
    let scripts = [
        (early.clone(), Vec::new()),
        (first.clone(), Vec::new()),
        (
            tools.clone(),
            script(&sandbox, &folder, "tools", "alpha", &tools),
        ),
        (
            agent.clone(),
            script(&sandbox, &folder, "agent", "beta", &agent),
        ),
    ];

    let held = Arc::new(AtomicBool::new(false));
    let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let (hold, log) = (Arc::clone(&held), Arc::clone(&bodies));
    let subagent = format!("Subagent of {agent}");
    let mock = mock::Mock::start_with(move |body| {
        log.lock().unwrap().push(body.to_owned());
        // Side requests, such as titles, carry no tools.
        if !body.contains(r#""name":"Read""#) {
            return None;
        }
        let script = scripts
            .iter()
            .find(|(marker, _)| body.contains(&main_prompt(marker)));
        if let Some((marker, steps)) = script {
            let next = steps.iter().enumerate().find_map(|(n, (name, input))| {
                let id = format!("toolu_{marker}_{n}");
                (!body.contains(&format!(r#""tool_use_id":"{id}""#)))
                    .then(|| mock::tool_call(&id, name, input))
            });
            if next.is_some() {
                return next;
            }
        } else if !body.contains(&subagent) {
            return None;
        }
        hold.store(true, Ordering::Relaxed);
        let start = Instant::now();
        while hold.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(60) {
            thread::sleep(Duration::from_millis(50));
        }
        None
    })
    .unwrap();
    let url = mock.url();

    let before = snapshot(root).unwrap();
    assert_answered(&claude(&sandbox, &folder, &url, &[], &main_prompt(&kept)));
    let b = new_session("B", root, &before, &snapshot(root).unwrap());
    let mut ids = Vec::new();
    for (label, marker) in [
        ("early", &early),
        ("first", &first),
        ("tools", &tools),
        ("agent", &agent),
    ] {
        let before = snapshot(root).unwrap();
        let output = claude_watched(
            &sandbox,
            &folder,
            &url,
            &[],
            &main_prompt(marker),
            Duration::ZERO,
            |_| {
                let start = Instant::now();
                while !held.load(Ordering::Relaxed) {
                    assert!(start.elapsed() < Duration::from_secs(60), "no request");
                    thread::sleep(Duration::from_millis(5));
                }
                // Claude Code writes the transcript in the background.
                if label != "early" {
                    thread::sleep(Duration::from_secs(2));
                }
            },
        );
        held.store(false, Ordering::Relaxed);
        assert!(output.timed_out, "Claude Code ended by itself");
        let files = snapshot(root).unwrap();
        print_diff(&format!("crash {label}"), &before, &files);
        let crashed = new_session(label, root, &before, &files);
        for path in owned_paths(&crashed, [&b, &b], &files) {
            if path.extension().is_some_and(|ext| ext == "jsonl") {
                print_end(&root.join(path));
            }
        }
        ids.push(crashed.id.clone());
        let text = fs::read_to_string(root.join(crashed.transcript())).unwrap();
        // How much an early kill leaves depends on timing.
        if label == "early" && !text.contains(r#""cwd":"#) {
            let env = crate::claude_env(&url);
            let answer = executor::run(
                &sandbox,
                Driver::Executor,
                "claude",
                &[&crashed.id],
                Mode::Execute,
                &env,
            );
            assert_eq!(
                answer.blocked,
                ["its transcript does not name a project folder"]
            );
            assert_eq!(snapshot(root).unwrap(), files);
            continue;
        }
        let after = execute_delete(&sandbox, &url, &crashed, [&b, &b]);
        print_list(
            &format!("paths that mention {label} after its delete"),
            mentions(root, &after, &crashed.id),
        );
        assert_eq!(mentions(root, &after, marker), []);
    }
    bodies.lock().unwrap().clear();
    let resume = ["--resume", b.id.as_str()];
    assert_answered(&claude(&sandbox, &folder, &url, &resume, "Continue."));
    assert!(
        bodies
            .lock()
            .unwrap()
            .iter()
            .any(|body| body.contains(&main_prompt(&kept)))
    );
    let files = snapshot(root).unwrap();
    let ids: Vec<_> = ids.iter().map(String::as_str).collect();
    crate::assert_isolated(&sandbox, &files, &ids);
}
