//! Runs `claude purge` on sandbox projects and proves that its dry run names exactly what it removes.
//!
//! Sessions are real. Auto memory files, `.claude.json` project entries and `history.jsonl` lines
//! are fixtures: auto memory is off in the sessions, and print mode writes no prompt history.

use super::{Entry, Sandbox};
use super::{
    Snapshot,
    claude_delete::*,
    diff,
    executor::{self, Driver, Mode},
    mock::Mock,
    process, snapshot,
};
use std::{
    collections::BTreeMap,
    fs,
    hash::{BuildHasher, RandomState},
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const CONFIG: &str = "claude/.claude.json";
/// Claude Code holds this folder for a moment whenever it writes its config file.
const CONFIG_LOCK: &str = "claude/.claude.json.lock";
const HISTORY: &str = "claude/history.jsonl";
const BACKUP: &str = "claude/backups/.claude.json.backup.";
/// Purge adds this folder, with files named by a SHA-256.
const TOMBSTONES: &str = "claude/state/deleted-transcripts";

/// No entries of other projects.
const NONE: [&str; 0] = [];

/// Forward slashes only, so that native, JSON-escaped and `.claude.json` spellings are equal.
pub(super) fn slashes(text: &str) -> String {
    let mut text = text.replace('\\', "/");
    while text.contains("//") {
        text = text.replace("//", "/");
    }
    text
}

/// Every drive path in `text` that is not `root` or below it.
pub(super) fn outside(text: &str, root: &Path) -> Vec<String> {
    let text = slashes(text).to_lowercase();
    let root = slashes(root.to_str().unwrap()).to_lowercase();
    text.match_indices(":/")
        .filter_map(|(at, _)| {
            let mut before = text[..at].chars().rev();
            let drive = before.next().is_some_and(|c| c.is_ascii_alphabetic());
            // `https:/` is not a drive.
            if !drive || before.next().is_some_and(|c| c.is_ascii_alphanumeric()) {
                return None;
            }
            let path = &text[at - 1..];
            let inside = path
                .strip_prefix(&root)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '-'));
            (!inside).then(|| path.lines().next().unwrap().to_owned())
        })
        .collect()
}

/// The members of a JSON object as raw text. Keys keep their escapes.
fn members(object: &str) -> BTreeMap<String, String> {
    let object = object.trim();
    let inner = object
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or_else(|| panic!("not a JSON object"));
    let mut found = BTreeMap::new();
    let (mut start, mut colon, mut depth) = (0, None, 0);
    let (mut string, mut escaped) = (false, false);
    for (at, c) in inner.char_indices().chain([(inner.len(), ',')]) {
        if string {
            string = escaped || c != '"';
            escaped = !escaped && c == '\\';
            continue;
        }
        match c {
            '"' => string = true,
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            ':' if depth == 0 => colon = Some(at),
            ',' if depth == 0 => {
                if let Some(colon) = colon.take() {
                    let key = inner[start..colon].trim().trim_matches('"');
                    found.insert(key.to_owned(), inner[colon + 1..at].trim().to_owned());
                }
                start = at + 1;
            }
            _ => {}
        }
    }
    found
}

/// What a purge says it will delete.
#[derive(Debug, Default, PartialEq)]
struct Plan {
    /// Relative to the sandbox.
    paths: Vec<PathBuf>,
    /// Keys of `projects` in `.claude.json`, with forward slashes.
    config: Vec<String>,
    history: bool,
    /// Paths that the notes below the items list as kept, relative to the sandbox.
    stays: Vec<PathBuf>,
}

impl Plan {
    fn len(&self) -> usize {
        self.paths.len() + self.config.len() + usize::from(self.history)
    }
}

/// Reads the item lines, which are indented by exactly two spaces: `  dir:    <path>`. They end at
/// the first empty line. Notes follow, and a note line that is only a path names something kept.
fn parse(text: &str, root: &Path) -> Plan {
    let mut plan = Plan::default();
    let relative = |path: &str| {
        let path = Path::new(path).strip_prefix(root);
        path.unwrap_or_else(|_| panic!("the plan leaves the sandbox"))
            .to_owned()
    };
    let mut lines = text
        .lines()
        .skip_while(|line| !line.starts_with("Purge plan for "))
        .skip(1)
        .skip_while(|line| line.is_empty());
    for line in lines.by_ref().take_while(|line| !line.is_empty()) {
        let Some(item) = line.strip_prefix("  ").filter(|s| !s.starts_with(' ')) else {
            continue;
        };
        let (kind, value) = item
            .split_once(':')
            .unwrap_or_else(|| panic!("unknown plan line {line:?}"));
        let value = value.trim();
        match kind {
            "dir" | "file" => plan.paths.push(relative(value)),
            "config" => {
                let key = value
                    .strip_prefix("projects[\"")
                    .and_then(|rest| rest.strip_suffix("\"]"));
                plan.config
                    .push(slashes(key.expect("unknown config item in the plan")));
            }
            "filter" => {
                assert_eq!(relative(value), Path::new(HISTORY));
                assert!(!plan.history, "two history items");
                plan.history = true;
            }
            _ => panic!("unknown plan line {line:?}"),
        }
    }
    let kept = lines.filter_map(|line| Path::new(line.trim()).strip_prefix(root).ok());
    plan.stays = kept.map(Path::to_owned).collect();
    plan
}

#[test]
fn purge_plan_is_read_strictly() {
    let root = Path::new(r"D:\t\box");
    let text = r#"Purge plan for D:\t\box\project\a b:

  dir:    D:\t\box\claude\projects\p
           project transcripts (.jsonl) and memory/
  config: projects["D:/t/box/project/a b"]
           project entry in ~/.claude.json (trust, history, MCP servers)
  filter: D:\t\box\claude\history.jsonl
           2 prompt(s) typed in this project

Sessions stay for a folder with a similar name: D:\t\box\project\a-b
  If that's this project's old path, run `claude purge <path>` for it too.
These stay, because they may belong to D:\t\box\project\a-b:
  D:\t\box\claude\projects\p\memory
  If no other project needs them, delete them by hand.
backups/ may still contain this entry (D:\t\box\claude\backups); see https://example.com
Dry run: 3 item(s) would be deleted."#;
    let plan = parse(text, root);
    assert_eq!(plan.paths, [PathBuf::from("claude/projects/p")]);
    assert_eq!(plan.config, ["D:/t/box/project/a b"]);
    assert!(plan.history);
    assert_eq!(plan.len(), 3);
    assert_eq!(plan.stays, [PathBuf::from("claude/projects/p/memory")]);
    assert_eq!(outside(text, root), Vec::<String>::new());
    let head = "Purge plan for x:\n\n";
    for path in [r"C:\Users\x", r"D:\t\box2\claude", r"\\?\D:\t", "d:/t"] {
        assert_eq!(outside(path, root).len(), 1, "accepted {path}");
        assert!(catch_unwind(|| parse(&format!("{head}  dir: {path}"), root)).is_err());
    }
    assert!(catch_unwind(|| parse(&format!("{head}  other: x"), root)).is_err());
}

#[test]
fn members_splits_only_the_top_level() {
    let text = r#"{ "a\\b": {"x": [1, 2], "y": ":,}\""}, "c": "d\\", "e": 1 }"#;
    let expected = [
        (r"a\\b", r#"{"x": [1, 2], "y": ":,}\""}"#),
        ("c", r#""d\\""#),
        ("e", "1"),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()));
    assert_eq!(members(text), expected.into());
    assert!(members("{}").is_empty());
}

pub(super) struct Project {
    folder: PathBuf,
    marker: String,
    pub(super) session: Session,
}

impl Project {
    pub(super) fn path(&self) -> &str {
        self.folder.to_str().unwrap()
    }

    /// `claude/projects/<project>`, relative to the sandbox. Two projects can share it.
    fn data(&self) -> PathBuf {
        self.session.transcript().parent().unwrap().to_owned()
    }
}

pub(super) struct Case {
    // Fields drop in order: the server stops before its sandbox goes.
    pub(super) mock: Mock,
    pub(super) projects: [Project; 3],
    pub(super) sandbox: Sandbox,
}

pub(super) fn git(sandbox: &Sandbox, folder: &Path, args: &[&str]) {
    println!("\ncommand: git {args:?}\nin: {}", folder.display());
    let timeout = Duration::from_secs(30);
    let output = process::run_in(sandbox, folder, "git", args, timeout, &[]).unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.timed_out && output.status.success(), "{error}");
}

/// Creates one session with tool calls in each of three sandbox projects, then adds the fixtures.
/// With `worktree`, the second project is a git worktree of the first.
pub(super) fn setup(names: [&str; 3], worktree: bool) -> Case {
    crate::version("claude");
    let sandbox = Sandbox::new().unwrap();
    let root = sandbox.root();
    let folders = names.map(|name| root.join("project").join(name));
    for folder in &folders {
        fs::create_dir(folder).unwrap();
    }
    if worktree {
        let main = &folders[0];
        git(&sandbox, main, &["init"]);
        let user = ["-c", "user.name=test", "-c", "user.email=test@localhost"];
        let commit = ["commit", "--allow-empty", "-m", "test"];
        git(&sandbox, main, &[&user[..], &commit].concat());
        let target = target_path(&sandbox, &folders[1]);
        git(&sandbox, main, &["worktree", "add", "-b", "side", &target]);
        assert!(folders[1].join(".git").is_file());
    }
    let large: String = (0..600)
        .map(|n| format!("needle {n:04} {}\n", "x".repeat(80)))
        .collect();
    for folder in &folders {
        fs::write(folder.join("notes.txt"), "alpha\n").unwrap();
        fs::write(folder.join("large.txt"), &large).unwrap();
    }
    // Fixture: the project entries, and answers to the first-run screens.
    let entries = folders.each_ref().map(|folder| {
        let key = slashes(folder.to_str().unwrap());
        format!(r#"{key:?}:{{"hasTrustDialogAccepted":true,"hasCompletedProjectOnboarding":true}}"#)
    });
    fs::write(
        root.join(CONFIG),
        format!(
            r#"{{"hasCompletedOnboarding":true,"theme":"dark","customApiKeyResponses":{{"approved":["mock-key"],"rejected":[]}},"projects":{{{}}}}}"#,
            entries.join(",")
        ),
    )
    .unwrap();

    let labels = ["A", "B", "C"];
    let markers =
        labels.map(|label| format!("marker-{label}-{:016x}", RandomState::new().hash_one(root)));
    let (mock, _) = scripted_mock([0, 1, 2].map(|n| {
        let steps = script(&sandbox, &folders[n], labels[n], "alpha", &markers[n]);
        (markers[n].clone(), steps)
    }));
    let mut files = snapshot(root).unwrap();
    let projects = [0, 1, 2].map(|n| {
        let (folder, marker) = (folders[n].clone(), markers[n].clone());
        let output = claude(&sandbox, &folder, &mock.url(), &[], &main_prompt(&marker));
        assert!(output.status.success());
        let after = snapshot(root).unwrap();
        let session = new_session(labels[n], root, &files, &after);
        files = after;
        Project {
            folder,
            marker,
            session,
        }
    });

    let mut history = fs::read_to_string(root.join(HISTORY)).unwrap_or_default();
    println!("\nhistory.jsonl lines before the fixture: {history:?}");
    for project in &projects {
        for text in [main_prompt(&project.marker), "/exit".to_owned()] {
            history += &format!(
                r#"{{"display":{text:?},"pastedContents":{{}},"timestamp":1766400000000,"project":{:?},"sessionId":{:?}}}"#,
                project.path(),
                project.session.id
            );
            history.push('\n');
        }
        // A worktree uses the auto memory of its main repository.
        if !project.folder.join(".git").is_file() {
            let memory = root.join(project.data()).join("memory");
            fs::create_dir_all(&memory).unwrap();
            fs::write(memory.join("MEMORY.md"), "- [Topic](topic.md)\n").unwrap();
            fs::write(memory.join("topic.md"), "Disposable memory\n").unwrap();
        }
        println!(
            "project {}: {} -> {}",
            project.session.label,
            project.path(),
            project.data().display()
        );
    }
    fs::write(root.join(HISTORY), history).unwrap();
    Case {
        mock,
        projects,
        sandbox,
    }
}

/// Checks that `folder` is a project of this sandbox, or was one, and returns it as an argument.
fn target_path(sandbox: &Sandbox, folder: &Path) -> String {
    let relative = folder.strip_prefix(sandbox.root()).unwrap();
    let parent = relative.parent().unwrap();
    assert_eq!(parent, Path::new("project"));
    inside(sandbox, parent).unwrap();
    // A missing project folder cannot be resolved, but its parent can.
    if fs::symlink_metadata(folder).is_ok() {
        inside(sandbox, relative).unwrap();
    }
    folder.to_str().unwrap().to_owned()
}

/// Removes a project folder that holds only files.
fn remove_folder(sandbox: &Sandbox, folder: &Path) {
    let relative = folder.strip_prefix(sandbox.root()).unwrap();
    // Refuses a link on the way before anything is listed.
    inside(sandbox, relative).unwrap();
    let names: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    for name in names {
        // `remove_file` fails on a folder, so nothing unexpected goes.
        let (file, _) = inside(sandbox, &relative.join(name)).unwrap();
        fs::remove_file(file).unwrap();
    }
    fs::remove_dir(inside(sandbox, relative).unwrap().0).unwrap();
}

/// An open session can hold or remove a file while we read.
pub(super) fn settled(root: &Path) -> Snapshot {
    let start = Instant::now();
    loop {
        match snapshot(root) {
            Ok(files) => return files,
            Err(error) if start.elapsed() > Duration::from_secs(10) => panic!("{error}"),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// `.claude.json` without `projects`, its projects by path, and the lines of `history.jsonl`.
struct Shared {
    config: BTreeMap<String, String>,
    projects: BTreeMap<String, String>,
    history: Vec<String>,
}

fn shared(root: &Path) -> Shared {
    let mut config = members(&fs::read_to_string(root.join(CONFIG)).unwrap());
    let projects = members(&config.remove("projects").unwrap_or("{}".into()));
    let history = fs::read_to_string(root.join(HISTORY)).unwrap_or_default();
    Shared {
        config,
        projects: projects
            .into_iter()
            .map(|(key, value)| (slashes(&key), value))
            .collect(),
        history: history.lines().map(str::to_owned).collect(),
    }
}

fn is_line_of(line: &str, project: &Project) -> bool {
    members(line).get("project") == Some(&format!("{:?}", project.path()))
}

fn print_shared(title: &str, state: &Shared, target: &Project) {
    println!(
        "\n== {title}: .claude.json project entries: {:?}\ntarget entry: {:?}",
        state.projects.keys(),
        state.projects.get(&slashes(target.path()))
    );
    let lines = state.history.iter().filter(|line| is_line_of(line, target));
    print_list(
        &format!("{title}: target's lines of {} in all", state.history.len()),
        lines,
    );
}

fn print_temp(title: &str, files: &Snapshot) {
    let paths = files.keys().filter(|path| path.starts_with("temp/claude"));
    print_list(&format!("{title}: temp/claude"), paths);
}

fn run_purge(sandbox: &Sandbox, path: &str, mode: &str, url: &str) -> process::RunOutput {
    let args = ["purge", path, mode];
    println!("\ncommand: claude {args:?}");
    let mut env = crate::claude_env(url);
    // Purge must see auto memory as it would for a user.
    env.retain(|(key, _)| *key != "CLAUDE_CODE_DISABLE_AUTO_MEMORY");
    let folder = sandbox.root().join("project");
    let timeout = Duration::from_secs(60);
    let output = process::run_in(sandbox, &folder, "claude", &args, timeout, &env).unwrap();
    println!(
        "exit: {} (timeout: {})\nstdout:\n{}\nstderr:\n{}",
        output.status,
        output.timed_out,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.timed_out);
    for text in [&output.stdout, &output.stderr] {
        let found = outside(&String::from_utf8_lossy(text), sandbox.root());
        assert!(found.is_empty(), "names paths outside: {found:?}");
    }
    output
}

/// Dry run, then real purge, of project `n`. `live` is a session that is still open in it.
/// Returns the `.claude.json` entries of other projects that the plan names, all
/// of them removed by then. Callers must assert which ones they expect.
#[must_use]
fn purge(case: &Case, n: usize, live: Option<&Session>) -> Vec<String> {
    let (sandbox, root) = (&case.sandbox, case.sandbox.root());
    let target = &case.projects[n];
    let others = || (0..3).filter(|i| *i != n).map(|i| &case.projects[i]);
    let known: Vec<_> = case
        .projects
        .iter()
        .map(|p| p.session.id.as_str())
        .collect();
    let mut own = vec![target.session.id.as_str()];
    own.extend(live.map(|session| session.id.as_str()));
    println!(
        "\n######## purge of project {} ({}), open session: {:?}",
        target.session.label,
        target.path(),
        live.map(|session| &session.id)
    );
    let mentions_own = |path: &Path| own.iter().any(|id| path.to_string_lossy().contains(id));
    // An open session keeps writing its own files, so only those may change by themselves.
    let by_live = |path: &Path| {
        live.is_some_and(|session| {
            path.to_string_lossy().contains(&session.id)
                || path.starts_with("claude/sessions")
                || path == Path::new("claude/debug/latest")
                || path == Path::new(CONFIG_LOCK)
        })
    };
    // Expected with any command: Claude Code may rewrite its config file and back it up first.
    let by_config = |path: &Path| {
        path == Path::new(CONFIG)
            || path == Path::new("claude/backups")
            || slashes(&path.to_string_lossy()).starts_with(BACKUP)
    };
    // Expected: purge records which transcripts it deleted. The content is printed below.
    let by_tombstone = |path: &Path| {
        let folder = Path::new(TOMBSTONES);
        let name = path.file_name().unwrap().to_string_lossy();
        folder.starts_with(path) && path.starts_with("claude/state")
            || path.parent() == Some(folder)
                && name.len() == 64
                && name.bytes().all(|b| b.is_ascii_hexdigit())
    };
    let key = slashes(target.path());

    // 1. Dry run.
    let before = settled(root);
    crate::assert_isolated(sandbox, &before, &known);
    let path = target_path(sandbox, &target.folder);
    let state = shared(root);
    print_shared("before", &state, target);
    print_temp("before", &before);
    let dry = run_purge(sandbox, &path, "--dry-run", &case.mock.url());
    let files = settled(root);
    print_diff("dry run", &before, &files);
    let result = diff(&before, &files);
    for path in [result.added, result.removed, result.changed].concat() {
        assert!(
            by_config(&path) || by_live(&path),
            "dry run touched {path:?}"
        );
    }
    let mut start = shared(root);
    assert_eq!(state.history, start.history);
    if live.is_none() {
        assert_eq!(state.projects, start.projects);
    }
    if !dry.status.success() {
        assert!(live.is_some(), "the dry run failed");
        println!("\nthe dry run refused a project with an open session");
        return Vec::new();
    }
    let text = String::from_utf8(dry.stdout).unwrap();
    let plan = parse(&text, root);
    println!("\n{plan:#?}");
    let count = format!("Dry run: {} item(s)", plan.len());
    assert!(text.contains(&count), "expected {count:?}");

    // 2. The plan holds only what belongs to the target.
    let data = target.data();
    // Sessions of other projects in the same data folder, unless an earlier purge removed them.
    let sharing: Vec<_> = others()
        .filter(|other| other.data() == data && files.contains_key(&other.session.transcript()))
        .collect();
    let is_shared = !sharing.is_empty();
    println!(
        "\nshares {} with another project: {is_shared}",
        data.display()
    );
    let mut planned: Vec<_> = files
        .keys()
        .filter(|path| plan.paths.iter().any(|item| path.starts_with(item)))
        .cloned()
        .collect();
    let whole = planned.clone();
    // Expected: the plan lists a shared folder as a whole and says in its notes what stays there.
    // Everything left out here must survive the purge, because the removed paths must be `planned`.
    planned.retain(|path| !plan.stays.iter().any(|kept| path.starts_with(kept)));
    for other in sharing {
        assert!(
            text.contains(&format!("similar name: {}\n", other.path()))
                || text.contains(&format!("similar name: {}\r\n", other.path())),
            "the plan does not say that sessions of {} stay",
            other.path()
        );
        planned.retain(|path| !path.to_string_lossy().contains(&other.session.id));
    }
    let kept: Vec<_> = whole.iter().filter(|p| !planned.contains(p)).collect();
    print_list("below a planned folder, but kept by the notes", &kept);
    // A folder stays when something in it stays.
    planned.retain(|path| !kept.iter().any(|kept| kept.starts_with(path)));
    for path in &planned {
        assert!(
            mentions_own(path) || !is_shared && path.starts_with(&data),
            "the plan holds {path:?}, which is not only the target's"
        );
        let name = path.to_string_lossy();
        assert!(!others().any(|other| name.contains(&other.session.id)));
    }
    let foreign = plan.config.iter().filter(|item| **item != key);
    let foreign: Vec<_> = foreign.cloned().collect();
    print_list("entries of other projects in the plan", &foreign);
    let lines = start.history.iter().filter(|line| is_line_of(line, target));
    let lines = lines.count();
    if plan.history {
        let count = format!("{lines} prompt(s)");
        assert!(text.contains(&count), "expected {count:?}");
    }

    // 3. Real purge.
    crate::assert_isolated(sandbox, &files, &known);
    assert_eq!(target_path(sandbox, &target.folder), path);
    let real = run_purge(sandbox, &path, "--yes", &case.mock.url());
    let after = settled(root);
    print_diff("purge", &files, &after);
    let mut end = shared(root);
    print_shared("after", &end, target);
    print_temp("after", &after);
    crate::assert_isolated(sandbox, &after, &known);

    // 4. Exactly the plan is gone.
    let result = diff(&files, &after);
    for path in &result.added {
        assert!(
            by_config(path) || by_live(path) || by_tombstone(path),
            "purge added {path:?}"
        );
        if by_tombstone(path) && after[path] != Entry::Dir {
            let content = fs::read(root.join(path)).unwrap();
            let content = String::from_utf8_lossy(&content);
            println!("\nadded by purge: {}\n{content:?}", path.display());
            assert!(!content.contains(&target.marker), "it keeps the prompt");
        }
    }
    for path in &result.changed {
        assert!(
            by_config(path) || by_live(path) || path == Path::new(HISTORY),
            "purge changed {path:?}"
        );
    }
    if live.is_some() {
        let kept = planned.iter().filter(|path| after.contains_key(*path));
        print_list("planned, but still there while the session is open", kept);
        for path in &result.removed {
            // The oldest config backup may rotate out.
            assert!(
                planned.contains(path) || by_live(path) || by_config(path),
                "purge removed {path:?}"
            );
        }
        // The open session may write its project entry again at any time.
        start.projects.remove(&key);
        end.projects.remove(&key);
    } else {
        assert!(real.status.success(), "the purge failed");
        // Expected: the oldest config backup rotates out once there are five. The diff shows it.
        let mut removed = result.removed;
        removed.retain(|path| !slashes(&path.to_string_lossy()).starts_with(BACKUP));
        assert_eq!(removed, planned);
        start.projects.retain(|key, _| !plan.config.contains(key));
    }
    assert_eq!(start.projects, end.projects);
    // Expected: any command may update global state. Only the names are printed.
    let names = start.config.keys().chain(end.config.keys());
    print_list(
        "changed .claude.json keys besides projects",
        names
            .filter(|name| start.config.get(*name) != end.config.get(*name))
            .collect::<std::collections::BTreeSet<_>>(),
    );
    if real.status.success() {
        let shown = parse(&String::from_utf8(real.stdout).unwrap(), root);
        if shown == Plan::default() {
            println!("\nthe real purge printed no plan");
        } else {
            assert_eq!(shown, plan);
        }
        if plan.history {
            start.history.retain(|line| !is_line_of(line, target));
        }
        assert_eq!(start.history, end.history);
    } else {
        // Whatever a refused or partial purge did, other projects keep their prompts.
        let of_others = |state: Shared| -> Vec<_> {
            let lines = state.history.into_iter();
            lines.filter(|line| !is_line_of(line, target)).collect()
        };
        assert_eq!(of_others(start), of_others(end));
    }
    if live.is_none() {
        print_leftovers(root, &after, target, &own);
    }
    foreign
}

/// Everything of the target that is still there, apart from the project's own files.
fn print_leftovers(root: &Path, files: &Snapshot, target: &Project, ids: &[&str]) {
    let name = target.folder.file_name().unwrap().to_str().unwrap();
    for needle in ids.iter().chain([&target.marker.as_str(), &name]) {
        print_list(
            &format!("leftovers that mention {needle}"),
            mentions(root, files, needle)
                .into_iter()
                .filter(|(path, _)| !path.starts_with("project")),
        );
    }
    let data = target.data();
    let kept = files.keys().filter(|path| path.starts_with(&data));
    print_list(&format!("still in {}", data.display()), kept);
}

fn resumes(case: &Case, n: usize) -> bool {
    let Project {
        folder, session, ..
    } = &case.projects[n];
    let resume = ["--resume", session.id.as_str()];
    let url = case.mock.url();
    let output = claude(&case.sandbox, folder, &url, &resume, "Continue.");
    output.status.success()
}

fn assert_end(case: &Case) {
    let ids: Vec<_> = case
        .projects
        .iter()
        .map(|p| p.session.id.as_str())
        .collect();
    let files = snapshot(case.sandbox.root()).unwrap();
    crate::assert_isolated(&case.sandbox, &files, &ids);
}

/// Purges two projects whose names give the same data folder, one after the other.
fn similar(names: [&str; 3]) {
    let case = setup(names, false);
    let [a, b, _] = &case.projects;
    assert_eq!(a.data(), b.data(), "the names do not share a data folder");
    // `purge` proves that B's files, entry, prompts and the shared memory did not change.
    assert_eq!(purge(&case, 0, None), NONE);
    assert!(!resumes(&case, 0), "the purged session resumed");
    assert!(resumes(&case, 1), "the similar project lost its session");
    assert_eq!(purge(&case, 1, None), NONE);
    assert!(!resumes(&case, 1), "the purged session resumed");
    assert!(resumes(&case, 2), "the unrelated project lost its session");
    assert_end(&case);
}

#[test]
#[ignore]
fn claude_executor_purges_a_project() {
    purges_a_project(Driver::Executor, false, false);
}

#[test]
#[ignore]
fn claude_executor_purges_with_forward_slashes_in_the_home() {
    purges_a_project(Driver::Executor, false, true);
}

#[test]
#[ignore]
fn claude_executor_purges_a_missing_project() {
    purges_a_project(Driver::Executor, true, false);
}

#[test]
#[ignore]
fn claude_gui_purges_a_project() {
    purges_a_project(Driver::Window, false, false);
}

/// With `missing`, the project's folder is gone before the purge. With `forward`,
/// `CLAUDE_CONFIG_DIR` has forward slashes.
fn purges_a_project(driver: Driver, missing: bool, forward: bool) {
    let case = setup(["first", "second", "third"], false);
    let [target, others @ ..] = &case.projects;
    let root = case.sandbox.root();
    assert_end(&case);
    if missing {
        remove_folder(&case.sandbox, &target.folder);
    }
    let path = target_path(&case.sandbox, &target.folder);
    let before = settled(root);
    assert_end(&case);
    let url = case.mock.url();
    let mut env = crate::claude_env(&url);
    // Purge must see auto memory as it would for a user.
    env.retain(|(key, _)| *key != "CLAUDE_CODE_DISABLE_AUTO_MEMORY");
    let home = slashes(root.join("claude").to_str().unwrap());
    if forward {
        env.push(("CLAUDE_CONFIG_DIR", &home));
    }
    let answer = executor::run(
        &case.sandbox,
        driver,
        "claude",
        &[&path],
        Mode::Execute,
        &env,
    );
    let after = settled(root);
    print_diff("executor", &before, &after);
    answer.assert_deleted(1);
    assert!(!after.contains_key(&target.data()));
    for other in others {
        let id = &other.session.id;
        let data = |files: &Snapshot| -> Vec<_> {
            let own = |p: &Path| p.starts_with(other.data()) || p.to_string_lossy().contains(id);
            let entries = files.iter().filter(|(p, _)| own(p));
            entries.map(|entry| format!("{entry:?}")).collect()
        };
        for place in ["tasks", "file-history", "debug"] {
            let place = Path::new("claude").join(place);
            let mut files = before.iter().filter(|(p, _)| p.starts_with(&place));
            assert!(
                files.any(|(p, state)| p.to_string_lossy().contains(id) && *state != Entry::Dir),
                "nothing to compare in {place:?}"
            );
        }
        assert_eq!(data(&before), data(&after));
    }
    let state = shared(root);
    assert!(!state.projects.contains_key(&slashes(target.path())));
    assert!(!state.history.iter().any(|line| is_line_of(line, target)));
    // For the record: what the executor's last check has to understand.
    println!("\ndry run of the purged project:");
    run_purge(&case.sandbox, &path, "--dry-run", &url);
    if missing {
        assert!(!target.folder.exists(), "the purge made the folder again");
        // A resume needs a folder to run in.
        fs::create_dir(&target.folder).unwrap();
    }
    assert!(!resumes(&case, 0), "the purged session resumed");
    assert!(resumes(&case, 1), "another project lost its session");
    assert_end(&case);
}

#[test]
#[ignore]
fn claude_executor_purges_a_project_with_two_spellings() {
    // The user starts Claude Code in `D:\x\first` and in `d:\x\first`, or in `D:\x\FIRST`.
    let drive = |path: &str| path[..1].to_ascii_lowercase() + &path[1..];
    let name = |path: &str| path.replace("first", "FIRST");
    // Claude Code 2.1.357 names both entries, which the plan does not accept.
    two_spellings(drive, false, None);
    two_spellings(drive, true, None);
    two_spellings(name, true, None);
    // Here it purges only the spelling that it was given, and says that nothing is left.
    two_spellings(name, false, Some("Partial"));
    // Only the sessions differ, and nothing else was recorded with the other spelling.
    two_spellings(drive, false, Some("Deleted"));
    two_spellings(name, false, Some("Deleted"));
}

/// One project folder with a session in each of two spellings. Unless the purge is `expected` to end
/// as "Deleted", the other spelling also gets a settings entry and a prompt. With `second`, the purge
/// names the other spelling. `expected` is `None` if it is blocked.
fn two_spellings(spell: impl Fn(&str) -> String, second: bool, expected: Option<&str>) {
    let case = setup(["first", "second", "third"], false);
    let (sandbox, root) = (&case.sandbox, case.sandbox.root());
    let target = &case.projects[0];
    let other = PathBuf::from(spell(target.path()));
    println!("\n######## {} and {}", target.path(), other.display());
    let url = case.mock.url();
    let earlier = snapshot(root).unwrap();
    let output = claude(sandbox, &other, &url, &[], "Say hello.");
    assert!(output.status.success());
    let session = new_session("other spelling", root, &earlier, &snapshot(root).unwrap());
    let transcript = fs::read_to_string(root.join(session.transcript())).unwrap();
    let cwd = transcript.lines().find_map(|line| {
        let row = line.trim().starts_with('{').then(|| members(line))?;
        row.get("cwd").cloned()
    });
    println!("transcript: {:?}, cwd: {cwd:?}", session.transcript());

    let clean = expected == Some("Deleted");
    // What Claude Code wrote itself. The rest is added by hand.
    let entries = shared(root).projects;
    print_list("project entries by Claude Code", entries.keys());
    let key = slashes(other.to_str().unwrap());
    if !clean && !entries.contains_key(&key) {
        println!("synthetic: the second entry in .claude.json");
        let config = fs::read_to_string(root.join(CONFIG)).unwrap();
        let start = config.find(r#""projects""#).unwrap();
        let start = start + config[start..].find('{').unwrap() + 1;
        let entry = format!(r#"{key:?}:{{"hasTrustDialogAccepted":true}},"#);
        fs::write(
            root.join(CONFIG),
            [&config[..start], &entry, &config[start..]].concat(),
        )
        .unwrap();
    }
    if !clean {
        println!("synthetic: the second prompt in history.jsonl");
        let mut history = fs::read_to_string(root.join(HISTORY)).unwrap();
        history += &format!(
            r#"{{"display":"Say hello.","pastedContents":{{}},"timestamp":1766400000000,"project":{:?},"sessionId":{:?}}}"#,
            other.to_str().unwrap(),
            session.id
        );
        history.push('\n');
        fs::write(root.join(HISTORY), history).unwrap();
    }

    let same = |text: &str| {
        let path = slashes(text.trim_matches('"'));
        path.eq_ignore_ascii_case(&key)
    };
    // The entries and the prompts of the project, in every spelling, and those of others.
    let state = || {
        let Shared {
            projects, history, ..
        } = shared(root);
        let (own, others): (Vec<_>, Vec<_>) = projects.into_iter().partition(|(k, _)| same(k));
        let (lines, other_lines): (Vec<_>, Vec<_>) = history
            .into_iter()
            .partition(|line| same(&members(line)["project"]));
        let own = own.into_iter().map(|(key, _)| key);
        (own.chain(lines).collect::<Vec<_>>(), others, other_lines)
    };
    let (own, others, other_lines) = state();
    assert_eq!(own.len(), if clean { 3 } else { 5 }, "{own:?}");
    for path in [target.path(), other.to_str().unwrap()] {
        run_purge(sandbox, path, "--dry-run", &url);
    }

    // `target_path` accepts only the spelling on the disk.
    target_path(sandbox, &target.folder);
    let resolved = sandbox.guard().check(&other).unwrap();
    assert_eq!(resolved, sandbox.guard().check(&target.folder).unwrap());
    let path = if second {
        other.to_str().unwrap()
    } else {
        target.path()
    };
    let mut env = crate::claude_env(&url);
    // Purge must see auto memory as it would for a user.
    env.retain(|(key, _)| *key != "CLAUDE_CODE_DISABLE_AUTO_MEMORY");
    let before = settled(root);
    let answer = executor::run(
        sandbox,
        Driver::Executor,
        "claude",
        &[path],
        Mode::Execute,
        &env,
    );
    let after = settled(root);
    print_diff("executor", &before, &after);
    crate::assert_isolated(sandbox, &after, &[&target.session.id, &session.id]);
    let (left, others_after, other_lines_after) = state();
    print_list("of the project after the purge", &left);
    assert_eq!((others, other_lines), (others_after, other_lines_after));
    println!("\nverdict: {answer:?}");
    let Some(expected) = expected else {
        assert!(answer.results.is_empty() && !answer.blocked.is_empty());
        assert_eq!(before, after, "a blocked purge changed something");
        return;
    };
    let status = &answer.results[0][1];
    assert_eq!(status, expected, "left: {left:?}");
    if clean {
        assert!(left.is_empty() && answer.leftovers.is_empty(), "{left:?}");
        assert!(!after.contains_key(&target.data()));
        // For the record: the reply that the last check has to understand.
        run_purge(sandbox, other.to_str().unwrap(), "--dry-run", &url);
        return;
    }
    // The entry and the prompt, and both are named.
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(answer.leftovers.iter().any(|line| line.contains(&key)));
    assert!(answer.leftovers.iter().any(|l| l.contains("history.jsonl")));
}

#[test]
#[ignore]
fn claude_purge_similar_names() {
    similar(["my_app", "my-app", "other"]);
}

#[test]
#[ignore]
fn claude_purge_spaces_and_unicode() {
    similar(["Moj projekat č 東京", "Moj projekat ž 北京", "other"]);
}

#[test]
#[ignore]
fn claude_purge_missing_folder() {
    let case = setup(["gone_app", "kept_app", "other"], false);
    let folder = &case.projects[0].folder;
    remove_folder(&case.sandbox, folder);
    assert_eq!(purge(&case, 0, None), NONE);
    assert!(!folder.exists());
    assert_end(&case);
}

/// The main repository first: its worktree must keep its own sessions.
#[test]
#[ignore]
fn claude_purge_main_repository() {
    let case = setup(["repo_main", "repo_side", "other"], true);
    assert_eq!(purge(&case, 0, None), NONE);
    assert!(resumes(&case, 1), "the worktree lost its session");
    assert_end(&case);
}

/// The worktree first: the main repository keeps its sessions and the common memory, but loses its
/// entry in `.claude.json` (trust, history, MCP servers).
///
/// The product must block this purge. The test pins what Claude Code 2.1.354 does, so it fails when
/// that changes and the block can be reconsidered.
#[test]
#[ignore]
fn claude_purge_worktree() {
    let case = setup(["repo_main", "repo_side", "other"], true);
    let root = case.sandbox.root();
    let [main, side, other] = &case.projects;
    let data = root.join(main.data());
    let before = snapshot(&data).unwrap();
    assert!(before.contains_key(Path::new("memory/MEMORY.md")));
    let key = |project: &Project| slashes(project.path());
    for project in &case.projects {
        assert!(shared(root).projects.contains_key(&key(project)));
    }

    // `purge` proves that nothing else outside the worktree's own data changed.
    assert_eq!(purge(&case, 1, None), [key(main)]);
    let entries = shared(root).projects;
    assert!(!entries.contains_key(&key(main)), "the main entry stayed");
    assert!(!entries.contains_key(&key(side)));
    assert!(entries.contains_key(&key(other)));
    assert_eq!(
        snapshot(&data).unwrap(),
        before,
        "sessions or memory changed"
    );
    assert!(resumes(&case, 0), "the main repository lost its session");
    assert_end(&case);
}

/// Purges a project while an interactive session in it is open and idle.
#[test]
#[ignore]
fn claude_purge_running_session() {
    let case = setup(["live_app", "kept_app", "other"], false);
    let (sandbox, root) = (&case.sandbox, case.sandbox.root());
    let target = &case.projects[0];
    let before = snapshot(root).unwrap();
    let data = root.join(target.data());
    let answered = || {
        fs::read_dir(&data).unwrap().flatten().any(|entry| {
            let path = entry.path();
            path.extension().is_some_and(|ext| ext == "jsonl")
                && !before.contains_key(path.strip_prefix(root).unwrap())
                && fs::read_to_string(path).is_ok_and(|text| text.contains("Hello from mock."))
        })
    };
    let args = [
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
    ];
    println!("\ninteractive: claude {args:?}");
    let (mut stage, mut since, mut retries) = (0, Instant::now(), 0);
    let mut outcome = None;
    let output = process::run_terminal(
        sandbox,
        &target.folder,
        "claude",
        &args,
        Duration::from_secs(300),
        &crate::claude_env(&case.mock.url()),
        |screen| {
            let waited = |seconds| since.elapsed() >= Duration::from_secs(seconds);
            // Enter is sent alone, so that it is not taken for a paste.
            let keys = match stage {
                0 => screen.contains("accepteditson").then_some("Say hello."),
                1 | 4 => waited(3).then_some("\r"),
                2 if answered() => Some(""),
                // Enter can be lost, and `/exit` must not join the prompt.
                2 if waited(5 * (retries + 1)) => {
                    retries += 1;
                    return Some("\r".into());
                }
                3 if waited(2) => {
                    // A failure waits until the session is closed, so the sandbox can be removed.
                    outcome = Some(catch_unwind(AssertUnwindSafe(|| {
                        let live = new_session("open", root, &before, &settled(root));
                        let running = settled(root);
                        let running = running.keys().filter(|p| p.starts_with("claude/sessions"));
                        print_list("claude/sessions while open", running);
                        assert_eq!(purge(&case, 0, Some(&live)), NONE);
                        (live, settled(root))
                    })));
                    Some("/exit")
                }
                // The first Enter may only have picked the command from the menu.
                5 if waited(5) => Some("\r"),
                _ => None,
            }?;
            (stage, since) = (stage + 1, Instant::now());
            Some(keys.to_owned())
        },
    )
    .unwrap();
    println!(
        "exit: {} (timeout: {}, stage: {stage})\nterminal output:\n{}",
        output.status,
        output.timed_out,
        String::from_utf8_lossy(&output.stdout)
    );
    let (live, purged) = outcome
        .expect("the session never answered")
        .unwrap_or_else(|panic| resume_unwind(panic));
    let after = snapshot(root).unwrap();
    print_diff("after the session closed", &purged, &after);
    assert!(!after.contains_key(Path::new(CONFIG_LOCK)), "a lock stayed");
    print_shared("after the session closed", &shared(root), target);
    print_leftovers(root, &after, target, &[&target.session.id, &live.id]);
    for other in &case.projects[1..] {
        let files = |files: &Snapshot| {
            let ids = files.iter().filter_map(|(path, state)| {
                let state = match state {
                    Entry::File { hash, .. } => Some(*hash),
                    _ => None,
                };
                (path.to_string_lossy().contains(&other.session.id)
                    || path.starts_with(other.data()))
                .then(|| (path.clone(), state))
            });
            ids.collect::<Vec<_>>()
        };
        assert_eq!(files(&before), files(&after), "another project changed");
    }
    assert!(!output.timed_out, "stopped in stage {stage}");
    let ids = case.projects.iter().map(|p| p.session.id.as_str());
    let ids: Vec<_> = ids.chain([live.id.as_str()]).collect();
    crate::assert_isolated(sandbox, &after, &ids);
}
