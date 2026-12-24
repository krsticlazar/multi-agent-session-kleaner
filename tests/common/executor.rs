//! Runs MASKL's planner and executor on a sandbox. They work in a process of their own, because the
//! programs they start inherit its environment, and it must hold only the sandbox's folders.

use super::{Sandbox, gui, process};
use crate::{
    execute::{self, Access},
    inventory::{self, Cache},
    model::Provider,
    plan::{self, Acknowledgement, Request, check_paths},
    proc::tests::none,
    run,
};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

/// Holds the path of the request file. Only the harness sets it.
pub const REQUEST: &str = "MASKL_TEST_REQUEST";
pub const REQUEST_FILE: &str = "temp/request.json";
const ANSWER_FILE: &str = "temp/answer.json";
const PLANNED_FILE: &str = "temp/planned";
const GO_FILE: &str = "temp/go";
/// Tests plant it in settings. No output may show it.
pub const SECRET: &str = "maskl-planted-secret";

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    /// Only makes the plan.
    Preview,
    Execute,
    /// Executes a plan to archive, or to bring back from the archive.
    Archive,
    Unarchive,
    /// Waits for `go` between the plan and its execution.
    Wait,
}

/// What carries the request out.
#[derive(Clone, Copy, PartialEq)]
pub enum Driver {
    Executor,
    /// The interface, as a user operates it.
    Window,
}

#[derive(Debug)]
pub struct Answer {
    /// The reasons of every blocked item.
    pub blocked: Vec<String>,
    /// Item, status and reason of each operation.
    pub results: Vec<[String; 3]>,
    /// Of all operations. Empty for the window.
    pub leftovers: Vec<String>,
    /// What the user must accept. Empty for the window.
    pub accept: Vec<String>,
}

impl Answer {
    #[track_caller]
    pub fn assert_deleted(&self, count: usize) {
        self.assert_all("Deleted", count);
    }

    #[track_caller]
    pub fn assert_all(&self, expected: &str, count: usize) {
        assert!(self.blocked.is_empty(), "{self:?}");
        assert_eq!(self.results.len(), count, "{self:?}");
        let mut statuses = self.results.iter().map(|[_, status, _]| status);
        assert!(statuses.all(|status| status == expected), "{self:?}");
    }
}

/// Deletes the sessions with these IDs, or purges the project whose path is the only target.
pub fn run(
    sandbox: &Sandbox,
    driver: Driver,
    provider: &str,
    targets: &[&str],
    mode: Mode,
    extra: &[(&str, &str)],
) -> Answer {
    let file = |name: &str| sandbox.root().join(name);
    let window = driver == Driver::Window;
    assert!(!window || !matches!(mode, Mode::Preview | Mode::Wait));
    let traces = window.then(|| gui::neutral_traces(sandbox));
    let request = json!({
        "window": window,
        "provider": provider,
        "targets": targets,
        "preview": mode == Mode::Preview,
        "wait": mode == Mode::Wait,
        "archive": match mode {
            Mode::Archive => Some(true),
            Mode::Unarchive => Some(false),
            _ => None,
        },
    });
    fs::write(file(REQUEST_FILE), request.to_string()).unwrap();
    println!("\nexecutor: {request}");
    let output = process::run_with_env(
        sandbox,
        "maskl-executor",
        &[
            "--exact",
            "common::executor::executor_process",
            "--nocapture",
        ],
        Duration::from_secs(180),
        extra,
    )
    .unwrap();
    let text = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
    println!(
        "exit: {} (timeout: {})\nstdout:\n{}\nstderr:\n{}",
        output.status, output.timed_out, text[0], text[1]
    );
    assert!(!text.iter().any(|text| text.contains(SECRET)));
    assert!(!output.timed_out && output.status.success());
    let answer: Value = serde_json::from_slice(&fs::read(file(ANSWER_FILE)).unwrap()).unwrap();
    // The tests compare the whole sandbox.
    for name in [REQUEST_FILE, ANSWER_FILE, PLANNED_FILE, GO_FILE] {
        if file(name).exists() {
            fs::remove_file(file(name)).unwrap();
        }
    }
    if let Some(before) = traces {
        gui::assert_no_new_traces(&before, &gui::neutral_traces(sandbox));
    }
    Answer {
        blocked: serde_json::from_value(answer["blocked"].clone()).unwrap(),
        results: serde_json::from_value(answer["results"].clone()).unwrap(),
        leftovers: serde_json::from_value(answer["leftovers"].clone()).unwrap(),
        accept: serde_json::from_value(answer["accept"].clone()).unwrap(),
    }
}

/// For `Mode::Wait`: whether the plan is made.
pub fn is_planned(sandbox: &Sandbox) -> bool {
    sandbox.root().join(PLANNED_FILE).exists()
}

pub fn go(sandbox: &Sandbox) {
    fs::write(sandbox.root().join(GO_FILE), "").unwrap();
}

/// Not a test by itself: `run` starts it.
#[test]
fn executor_process() {
    let Some(request) = env::var_os(REQUEST).map(PathBuf::from) else {
        return;
    };
    // Before anything else: every folder that a provider uses is in the sandbox.
    let root = request.ancestors().nth(2).unwrap();
    let name = root.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("maskl-provider-"));
    for variable in [
        "CODEX_HOME",
        "CODEX_SQLITE_HOME",
        "CLAUDE_CONFIG_DIR",
        "USERPROFILE",
        "HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
    ] {
        let Some(folder) = env::var_os(variable).map(PathBuf::from) else {
            // Then it is in the user folder.
            assert_eq!(variable, "CLAUDE_CONFIG_DIR");
            continue;
        };
        assert!(folder.starts_with(root), "{variable} is not isolated");
    }

    let request: Value = serde_json::from_slice(&fs::read(&request).unwrap()).unwrap();
    let targets: Vec<String> = serde_json::from_value(request["targets"].clone()).unwrap();
    let provider = match request["provider"].as_str().unwrap() {
        "codex" => Provider::Codex,
        "claude" => Provider::Claude,
        other => panic!("unknown provider {other}"),
    };
    if request["window"] == true {
        let results = gui::operate(root, provider, &targets, request["archive"].as_bool());
        // `operate` fails if anything is blocked.
        let answer = json!({"blocked": [], "results": results, "leftovers": [], "accept": []});
        fs::write(root.join(ANSWER_FILE), answer.to_string()).unwrap();
        return;
    }
    let lookup = |name: &str| env::var_os(name);
    let folder = root.join("project");
    let timeout = Duration::from_secs(60);
    let find = || run::find(provider, &folder);
    let program = find().unwrap();
    println!("program: {program:?}");
    // The user's own Claude Code and Codex may be running. Codex's locks still count.
    let mut cache = Cache::default();
    let data = inventory::collect_one(&lookup, provider, &mut cache, none);
    let project = Path::new(&targets[0]);
    let request_for_plan = if project.is_absolute() {
        Request::Purge {
            project,
            dry_run: execute::dry_run(&program, &data, project, &folder, timeout),
        }
    } else {
        match request["archive"].as_bool() {
            Some(true) => Request::Archive(&targets),
            Some(false) => Request::Unarchive(&targets),
            None => Request::Delete(&targets),
        }
    };
    let plan = plan::plan(&data, program.version, &request_for_plan, &check_paths);
    println!("{plan:#?}");
    let blocked: Vec<_> = plan.blocked.iter().map(|b| b.reasons.join("; ")).collect();

    if request["wait"] == true {
        fs::write(root.join(PLANNED_FILE), "").unwrap();
        let start = Instant::now();
        while !root.join(GO_FILE).exists() {
            assert!(
                start.elapsed() < Duration::from_secs(90),
                "never told to go"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
    let (mut results, mut left) = (Vec::new(), Vec::new());
    let accepted = [
        Acknowledgement::NewerVersion,
        Acknowledgement::ProjectPurge,
        Acknowledgement::MemoryUnchecked,
    ];
    if request["preview"] != true
        && let Some(plan) = plan.confirm(&accepted)
    {
        let access = Access {
            env: &lookup,
            processes: &none,
            find: &find,
            folder: &folder,
            timeout,
            proceed: &|_| true,
        };
        let found = execute::execute(plan, &access, cache);
        println!("{:#?}", found);
        if !request["archive"].is_null() {
            assert!(found.iter().all(|r| r.reclaimed() == Some(0)));
        }
        if project.is_absolute() {
            // The last dry run was understood.
            let mut leftovers = found.iter().flat_map(|r| &r.leftovers);
            assert!(!leftovers.any(|line| line.contains("not checked")));
        }
        for result in found {
            left.extend(result.leftovers);
            let status = format!("{:?}", result.status);
            results.push([result.item, status, result.reason]);
        }
    }
    let accept = plan.acknowledgements.iter().map(|a| format!("{a:?}"));
    let accept: Vec<_> = accept.collect();
    let answer =
        json!({"blocked": blocked, "results": results, "leftovers": left, "accept": accept});
    fs::write(root.join(ANSWER_FILE), answer.to_string()).unwrap();
}
