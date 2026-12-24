//! MASKL purges projects that have no sessions left, with the real Claude Code.
//!
//! The settings entries, prompts and memory are fixtures. Sessions, where a test has any, are real.

use super::{
    Sandbox,
    claude_delete::*,
    claude_purge::*,
    diff,
    executor::{self, Answer, Driver, Mode, SECRET},
    mock::Mock,
    snapshot,
};
use crate::claude::folder_name;
use serde_json::{Value, json};
use std::{
    fs,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

/// Unsets the variable, so that Claude Code uses its default home in the user folder.
const DEFAULT: (&str, &str) = ("CLAUDE_CONFIG_DIR", "");

struct Home {
    sandbox: Sandbox,
    /// `.claude` in the user folder, without `CLAUDE_CONFIG_DIR`.
    default: bool,
    other: String,
}

/// What is gone after MASKL ran.
#[derive(Debug, Default, PartialEq)]
struct Gone {
    /// Files and folders, relative to the Claude home and with `/`.
    data: Vec<String>,
    entries: Vec<String>,
    /// The project of each prompt.
    prompts: Vec<String>,
}

impl Home {
    fn new(default: bool) -> Self {
        let sandbox = Sandbox::new().unwrap();
        let mut home = Self {
            sandbox,
            default,
            other: String::new(),
        };
        fs::create_dir_all(home.claude()).unwrap();
        let start = json!({
            "hasCompletedOnboarding": true,
            "theme": "dark",
            "customApiKeyResponses": {"approved": ["mock-key"], "rejected": []},
            "projects": {},
        });
        fs::write(home.config(), start.to_string()).unwrap();
        fs::write(home.history(), "").unwrap();
        // Always there, and never the target.
        home.other = home.folder("zz other");
        home.all(&home.other);
        home
    }

    fn root(&self) -> &Path {
        self.sandbox.root()
    }

    fn claude(&self) -> PathBuf {
        let folder = if self.default {
            "profile/.claude"
        } else {
            "claude"
        };
        self.root().join(folder).components().collect()
    }

    fn config(&self) -> PathBuf {
        if self.default {
            self.root().join("profile/.claude.json")
        } else {
            self.claude().join(".claude.json")
        }
    }

    fn history(&self) -> PathBuf {
        self.claude().join("history.jsonl")
    }

    /// Creates a project folder and returns its path.
    fn folder(&self, name: &str) -> String {
        let folder = self.root().join("project").join(name);
        let folder: PathBuf = folder.components().collect();
        fs::create_dir_all(&folder).unwrap();
        folder.to_str().unwrap().to_owned()
    }

    fn entry(&self, folder: &str) {
        let mut config: Value = serde_json::from_slice(&fs::read(self.config()).unwrap()).unwrap();
        config["projects"][folder.replace('\\', "/")] = json!({
            "hasTrustDialogAccepted": true,
            "hasCompletedProjectOnboarding": true,
            "mcpServers": {"x": {"command": "x", "env": {"TOKEN": SECRET}}},
        });
        fs::write(self.config(), config.to_string()).unwrap();
    }

    fn prompt(&self, folder: &str) {
        let line = json!({
            "display": "a prompt",
            "pastedContents": {},
            "timestamp": 1766400000000u64,
            "project": folder,
            "sessionId": "00000000-0000-4000-8000-00000000000a",
        });
        let history = fs::read_to_string(self.history()).unwrap();
        fs::write(self.history(), format!("{history}{line}\n")).unwrap();
    }

    fn data(&self, folder: &str) -> PathBuf {
        let name = folder_name(Path::new(folder));
        self.claude().join("projects").join(name)
    }

    fn memory(&self, folder: &str) {
        let memory = self.data(folder).join("memory");
        fs::create_dir_all(&memory).unwrap();
        fs::write(memory.join("MEMORY.md"), "- [Topic](topic.md)\n").unwrap();
        fs::write(memory.join("topic.md"), "Disposable memory\n").unwrap();
    }

    fn all(&self, folder: &str) {
        self.entry(folder);
        self.prompt(folder);
        self.memory(folder);
    }

    /// The keys of `projects`, and the project of each prompt.
    fn shared(&self) -> (Vec<String>, Vec<String>) {
        let config: Value = serde_json::from_slice(&fs::read(self.config()).unwrap()).unwrap();
        let entries = config["projects"].as_object().unwrap().keys().cloned();
        let history = fs::read_to_string(self.history()).unwrap();
        let prompts = history.lines().map(|line| {
            let line: Value = serde_json::from_str(line).unwrap();
            line["project"].as_str().unwrap().to_owned()
        });
        (entries.collect(), prompts.collect())
    }

    /// Lets MASKL purge `target` and checks that nothing else changed than what the answer has.
    fn purge(&self, target: &str) -> (Answer, Gone) {
        println!("\n######## {target}");
        let project = self.root().join("project");
        assert!(
            crate::inventory::key(Path::new(target)).starts_with(&crate::inventory::key(&project))
        );
        // Never reached: a purge asks no model.
        let mut env = crate::claude_env("http://127.0.0.1:1");
        // Purge must see auto memory as it would for a user.
        env.retain(|(key, _)| *key != "CLAUDE_CODE_DISABLE_AUTO_MEMORY");
        if self.default {
            env.push(DEFAULT);
        }
        let old = self.shared();
        let before = settled(self.root());
        let answer = executor::run(
            &self.sandbox,
            Driver::Executor,
            "claude",
            &[target],
            Mode::Execute,
            &env,
        );
        let after = settled(self.root());
        print_diff("MASKL", &before, &after);
        let new = self.shared();
        // Claude Code can change its settings and copy them.
        let settings = |path: &Path| {
            let path = self.root().join(path);
            path == self.config() || path.starts_with(self.claude().join("backups"))
        };
        let result = diff(&before, &after);
        for path in result.added.iter().chain(&result.changed) {
            let full = self.root().join(path);
            let state = full.starts_with(self.claude().join("state"));
            let known = settings(path) || state || full == self.history();
            assert!(known, "the purge wrote {path:?}");
        }
        let removed = result.removed.iter().filter(|path| !settings(path));
        let removed = removed.map(|path| {
            let path = self.root().join(path);
            slashes(path.strip_prefix(self.claude()).unwrap().to_str().unwrap())
        });
        let gone = |old: Vec<String>, new: Vec<String>| {
            assert!(new.iter().all(|value| old.contains(value)));
            old.into_iter().filter(|v| !new.contains(v)).collect()
        };
        let gone = Gone {
            data: removed.collect(),
            entries: gone(old.0, new.0),
            prompts: gone(old.1, new.1),
        };
        println!("{answer:?}\n{gone:#?}");
        if !answer.blocked.is_empty() {
            assert_eq!(gone, Gone::default(), "a blocked purge changed something");
        }
        (answer, gone)
    }

    /// MASKL purges `target`: its entry, its prompt if there is one, and `data`.
    #[track_caller]
    fn purges(&self, target: &str, data: &[String]) -> Answer {
        let prompt = self.shared().1.iter().any(|project| project == target);
        let (answer, gone) = self.purge(target);
        answer.assert_deleted(1);
        let expected = Gone {
            data: data.to_vec(),
            entries: vec![slashes(target)],
            prompts: prompt.then(|| target.into()).into_iter().collect(),
        };
        assert_eq!(gone, expected);
        answer
    }

    #[track_caller]
    fn refuses(&self, target: &str, reason: &str) {
        let (answer, _) = self.purge(target);
        let mut blocked = answer.blocked.iter();
        assert!(blocked.any(|text| text.contains(reason)), "{answer:?}");
    }

    /// The data folder with its memory, as in `Gone::data`.
    fn with_memory(&self, folder: &str) -> Vec<String> {
        let name = folder_name(Path::new(folder));
        ["", "/memory", "/memory/MEMORY.md", "/memory/topic.md"]
            .map(|path| format!("projects/{name}{path}"))
            .to_vec()
    }

    fn session(&self, mock: &Mock, folder: &str) -> Session {
        let before = snapshot(self.root()).unwrap();
        let output = claude(
            &self.sandbox,
            Path::new(folder),
            &mock.url(),
            &[],
            "Say hello.",
        );
        assert!(output.status.success());
        new_session(
            "real",
            self.root(),
            &before,
            &snapshot(self.root()).unwrap(),
        )
    }

    /// The project that is never the target is as it was.
    fn end(&self) {
        let (entries, prompts) = self.shared();
        assert!(entries.contains(&slashes(&self.other)) && prompts.contains(&self.other));
        assert!(self.data(&self.other).join("memory/topic.md").exists());
        crate::assert_isolated(&self.sandbox, &settled(self.root()), &[]);
    }
}

fn lower_drive(path: &str) -> String {
    path[..1].to_lowercase() + &path[1..]
}

#[test]
#[ignore]
fn claude_leftover_parts() {
    crate::version("claude");
    // With `CLAUDE_CONFIG_DIR`, and as most users have it.
    for default in [false, true] {
        let home = Home::new(default);
        let names = ["entry", "prompt", "all three", "parent", "parent2", "empty"];
        let [entry, prompt, all, parent, parent2, empty] = names.map(|name| home.folder(name));
        home.entry(&entry);
        home.entry(&prompt);
        home.prompt(&prompt);
        home.entry(&empty);
        fs::create_dir_all(home.data(&empty)).unwrap();
        for folder in [&all, &parent, &parent2] {
            home.all(folder);
        }
        home.purges(&entry, &[]);
        home.purges(&prompt, &[]);
        home.purges(&all, &home.with_memory(&all));
        // `purges` proves that `parent2` keeps everything.
        home.purges(&parent, &home.with_memory(&parent));
        home.purges(&empty, &home.with_memory(&empty)[..1]);
        home.end();
    }
}

#[test]
#[ignore]
fn claude_leftover_after_deleted_sessions() {
    let home = Home::new(false);
    let mock = Mock::start().unwrap();
    for memory in [false, true] {
        let folder = home.folder(if memory { "with memory" } else { "bare" });
        home.entry(&folder);
        if memory {
            home.memory(&folder);
        }
        let session = home.session(&mock, &folder);
        let answer = executor::run(
            &home.sandbox,
            Driver::Executor,
            "claude",
            &[&session.id],
            Mode::Execute,
            &crate::claude_env(&mock.url()),
        );
        answer.assert_deleted(1);
        let (answer, gone) = home.purge(&folder);
        answer.assert_deleted(1);
        assert_eq!(gone.entries, [slashes(&folder)]);
        assert!(!home.data(&folder).exists());
        assert!(
            gone.data
                .iter()
                .all(|path| home.with_memory(&folder).contains(path))
        );
    }
    home.end();
}

#[test]
#[ignore]
fn claude_leftover_missing_folder() {
    crate::version("claude");
    let home = Home::new(false);
    for memory in [false, true] {
        let folder = home.folder(if memory { "gone with memory" } else { "gone" });
        home.entry(&folder);
        home.prompt(&folder);
        if memory {
            home.memory(&folder);
        }
        fs::remove_dir(&folder).unwrap();
        let data = home.with_memory(&folder);
        let answer = home.purges(&folder, if memory { &data } else { &[] });
        let unchecked = answer.accept.iter().any(|a| a == "MemoryUnchecked");
        assert_eq!(unchecked, memory);
        assert!(!Path::new(&folder).exists());
    }
    home.end();
}

#[test]
#[ignore]
fn claude_leftover_similar_names() {
    crate::version("claude");
    for (real, memory) in [(false, false), (false, true), (true, false), (true, true)] {
        println!("\n================ session: {real}, memory: {memory}");
        let home = Home::new(false);
        let mock = Mock::start().unwrap();
        let (target, other) = (home.folder("my-app"), home.folder("my_app"));
        assert_eq!(home.data(&target), home.data(&other));
        home.entry(&target);
        home.prompt(&target);
        home.entry(&other);
        home.prompt(&other);
        let session = real.then(|| home.session(&mock, &other));
        if memory {
            home.memory(&target);
        }
        // Claude Code keeps sessions and memory that can be the other project's, and says so.
        let answer = home.purges(&target, &[]);
        let named = answer.leftovers.iter().any(|line| line.contains("my_app"));
        assert_eq!(named, real || memory, "{answer:?}");
        if let Some(session) = session {
            assert!(home.root().join(session.transcript()).exists());
        }
        assert_eq!(home.data(&target).join("memory/topic.md").exists(), memory);
        home.end();
    }
}

#[test]
#[ignore]
fn claude_leftover_git() {
    crate::version("claude");
    // Whether the worktree has a session, and whether the repository's folder is gone.
    for (real, missing) in [(false, false), (true, false), (true, true)] {
        println!("\n================ session: {real}, repository gone: {missing}");
        let home = Home::new(false);
        let mock = Mock::start().unwrap();
        let repo = home.folder("repo");
        let main = Path::new(&repo);
        git(&home.sandbox, main, &["init"]);
        let user = ["-c", "user.name=test", "-c", "user.email=test@localhost"];
        let commit = ["commit", "--allow-empty", "-m", "test"];
        git(&home.sandbox, main, &[&user[..], &commit].concat());
        let side = main.with_file_name("side").to_str().unwrap().to_owned();
        git(
            &home.sandbox,
            main,
            &["worktree", "add", "-b", "side", &side],
        );
        let sub = home.folder("repo/sub");
        home.all(&repo);
        for folder in [&sub, &side] {
            home.entry(folder);
            home.prompt(folder);
        }
        let session = real.then(|| home.session(&mock, &side));
        if missing {
            // Moved aside, not deleted, so Git's files need no cleanup here.
            fs::rename(main, home.root().join("temp/repo")).unwrap();
            let (answer, gone) = home.purge(&repo);
            answer.assert_deleted(1);
            assert!(answer.accept.iter().any(|a| a == "MemoryUnchecked"));
            assert_eq!(gone.entries, [slashes(&repo)]);
            // The prompts of the subfolder go too, as the plan says.
            assert_eq!(gone.prompts, [repo.clone(), sub]);
            assert_eq!(gone.data, home.with_memory(&repo));
        } else if real {
            home.refuses(&repo, "Transcripts stay for sessions in");
        } else {
            // The purge would also take the repository's entry.
            let reason = format!("settings entry of {}", slashes(&repo));
            home.refuses(&sub, &reason);
            home.refuses(&side, &reason);
        }
        if let Some(session) = session {
            assert!(home.root().join(session.transcript()).exists());
        }
        home.end();
    }
}

#[test]
#[ignore]
fn claude_leftover_parent_folder() {
    crate::version("claude");
    for real in [false, true] {
        let home = Home::new(false);
        let mock = Mock::start().unwrap();
        let (parent, below) = (home.folder("parent"), home.folder("parent/below"));
        home.entry(&parent);
        home.prompt(&parent);
        home.entry(&below);
        home.prompt(&below);
        if real {
            home.session(&mock, &below);
            home.refuses(&parent, "is below this folder and has sessions");
        } else {
            let (answer, gone) = home.purge(&parent);
            answer.assert_deleted(1);
            assert_eq!(gone.entries, [slashes(&parent)]);
            assert_eq!(gone.prompts, [parent, below]);
            assert_eq!(gone.data, [""; 0]);
        }
        home.end();
    }
}

/// The settings, the prompts and the data folder have only `d:`, and the purge names `D:`.
#[test]
#[ignore]
fn claude_leftover_lower_case_drive() {
    crate::version("claude");
    let home = Home::new(false);
    let folder = home.folder("app");
    let lower = lower_drive(&folder);
    home.all(&lower);
    let (answer, gone) = home.purge(&folder);
    answer.assert_deleted(1);
    assert_eq!(gone.entries, [slashes(&lower)]);
    assert_eq!(gone.prompts, std::slice::from_ref(&lower));
    assert_eq!(gone.data, home.with_memory(&lower));

    // With both, it stays blocked.
    let folder = home.folder("both");
    home.all(&folder);
    home.entry(&lower_drive(&folder));
    home.refuses(&folder, "two spellings");
    home.end();
}

/// The same with a session, and with everything recorded by `d:`.
#[test]
#[ignore]
fn claude_executor_purges_a_project_with_a_lower_case_drive() {
    crate::version("claude");
    let home = Home::new(false);
    let mock = Mock::start().unwrap();
    let folder = home.folder("app");
    let lower = lower_drive(&folder);
    home.entry(&lower);
    home.prompt(&lower);
    let session = home.session(&mock, &lower);
    home.memory(&lower);
    let (answer, gone) = home.purge(&lower);
    answer.assert_deleted(1);
    assert_eq!(gone.entries, [slashes(&lower)]);
    assert!(!home.root().join(session.transcript()).exists());
    assert!(!home.data(&lower).exists());
    home.end();
}

#[test]
#[ignore]
fn claude_leftover_files_in_use() {
    crate::version("claude");
    // The file in use, and whether the project has a prompt.
    for (prompts, prompt, expected) in [
        (true, true, "Partial"),
        (false, true, "Partial"),
        (false, false, "Failed"),
    ] {
        println!("\n================ history.jsonl: {prompts}, a prompt: {prompt}");
        let home = Home::new(false);
        let folder = home.folder("app");
        home.entry(&folder);
        if prompt {
            home.prompt(&folder);
        }
        let file = if prompts {
            home.history()
        } else {
            home.config()
        };
        // Others may read it, but not write, replace or delete it.
        let mut options = fs::OpenOptions::new();
        let held = options.read(true).share_mode(1).open(&file).unwrap();
        let (answer, gone) = home.purge(&folder);
        drop(held);
        assert!(answer.blocked.is_empty());
        let [_, status, reason] = &answer.results[0];
        assert_eq!(status, expected, "{answer:?}");
        assert_eq!(gone.data, [""; 0]);
        if prompts {
            // MASKL no longer lists the project, so it says what stays and how to finish.
            assert_eq!(gone.entries, [slashes(&folder)]);
            assert!(gone.prompts.is_empty());
            assert!(
                reason.contains(&format!("claude purge \"{folder}\"")),
                "{reason}"
            );
            let mut left = answer.leftovers.iter();
            assert!(left.any(|line| line.contains("history.jsonl still has data of")));
        } else {
            assert!(gone.entries.is_empty());
            assert_eq!(!gone.prompts.is_empty(), prompt);
        }
        home.end();
    }
}

/// Purges with sessions whose last dry run adds notes to "No data found".
#[test]
#[ignore]
fn claude_executor_purges_beside_a_similar_project_and_a_worktree() {
    for (names, worktree, note) in [
        (["my_app", "my-app", "other"], false, "my-app"),
        (["repo_main", "repo_side", "other"], true, "repo_side"),
    ] {
        println!("\n================ {names:?}, worktree: {worktree}");
        let case = setup(names, worktree);
        let url = case.mock.url();
        let mut env = crate::claude_env(&url);
        env.retain(|(key, _)| *key != "CLAUDE_CODE_DISABLE_AUTO_MEMORY");
        let answer = executor::run(
            &case.sandbox,
            Driver::Executor,
            "claude",
            &[case.projects[0].path()],
            Mode::Execute,
            &env,
        );
        answer.assert_deleted(1);
        let mut said = answer.leftovers.iter();
        assert!(
            said.any(|line| line.starts_with("Claude Code says: ") && line.contains(note)),
            "{answer:?}"
        );
        let there = case.projects.each_ref().map(|project| {
            let transcript = project.session.transcript();
            case.sandbox.root().join(transcript).exists()
        });
        assert_eq!(there, [false, true, true]);
        let ids = case.projects.each_ref().map(|p| p.session.id.as_str());
        crate::assert_isolated(&case.sandbox, &settled(case.sandbox.root()), &ids);
    }
}
