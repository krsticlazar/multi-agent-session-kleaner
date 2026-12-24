//! Whether a provider program has a session open. Only the process list and lock files are read.

use crate::{
    model::{Inventory, Provider, RunState},
    store,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// A process that can belong to a provider.
#[derive(Debug, Clone)]
struct Process {
    pid: u32,
    /// Lowercase and without `.exe`.
    name: String,
    /// `None` if it cannot be read.
    exe: Option<PathBuf>,
    /// Empty if they cannot be read.
    args: Vec<String>,
    /// Unix seconds, 0 if unknown.
    start: u64,
}

impl Process {
    /// Older versions of Claude Code run in Node.js. If in doubt, the answer is yes.
    fn is_claude(&self) -> bool {
        self.name.starts_with("claude")
            || matches!(self.name.as_str(), "node" | "bun")
                && (self.args.is_empty()
                    || self
                        .args
                        .iter()
                        .any(|a| a.to_lowercase().contains("claude")))
    }

    /// Not the desktop app's helpers, such as a sandbox service that runs all the time.
    fn is_codex(&self) -> bool {
        self.name == "codex"
            || self.name.starts_with("codex-x86_64")
            || self.name.starts_with("codex-aarch64")
    }

    /// `app-server` and similar. A server can hold sessions of other windows.
    fn is_server(&self) -> bool {
        self.args.is_empty() || self.args.iter().any(|arg| arg.contains("-server"))
    }

    /// The command line programs have the same names, so the folder decides.
    fn is_desktop_app(&self, provider: Provider) -> bool {
        let exe = self.exe.as_ref().map(|exe| exe.to_string_lossy());
        let exe = exe.unwrap_or_default().to_lowercase().replace('/', "\\");
        match provider {
            Provider::Claude => {
                self.name == "claude"
                    && (exe.contains("\\windowsapps\\claude_")
                        || exe.contains("\\anthropicclaude\\"))
            }
            // The app also starts `app\resources\codex.exe`, which can outlive it.
            Provider::Codex => {
                self.name == "chatgpt"
                    || self.name == "codex"
                        && exe.contains("\\windowsapps\\openai.")
                        && exe.ends_with("\\app\\codex.exe")
            }
        }
    }
}

/// A running program that can have sessions open. Never with its command line, which can hold a
/// prompt.
#[derive(Debug, Clone, PartialEq)]
pub struct Running {
    pub name: String,
    pub pid: u32,
    pub kind: RunningKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RunningKind {
    DesktopApp,
    /// It has no window, and it can hold sessions of other windows.
    Server,
    Terminal,
    /// Node.js or Bun.
    MaybeClaude,
    /// How it was started cannot be read, so it can be anything.
    Unreadable,
}

/// What runs and what to do about it, one text for all programs of one kind.
pub fn running_texts(provider: Provider, running: &[Running]) -> Vec<String> {
    let (product, app) = match provider {
        Provider::Claude => ("Claude Code", "the Claude desktop app"),
        Provider::Codex => ("Codex", "the ChatGPT or Codex desktop app"),
    };
    let mut groups = BTreeMap::<_, Vec<String>>::new();
    for Running { name, pid, kind } in running {
        let (what, then) = match kind {
            RunningKind::DesktopApp => (format!("{app} is running"), "quit the app fully"),
            RunningKind::Server => (
                format!("a {product} background server is running"),
                "it has no window, so close the program that started it, or end it in Task \
                 Manager when nothing uses it",
            ),
            RunningKind::Terminal => (format!("{product} is running"), "close it"),
            RunningKind::MaybeClaude => (
                format!("{name} is running and may be Claude Code"),
                "close it",
            ),
            RunningKind::Unreadable => (
                format!("{name} is running, but MASKL cannot read how it was started"),
                "close it",
            ),
        };
        let pids = groups.entry((*kind, what, then)).or_default();
        pids.push(pid.to_string());
    }
    let text = |((_, what, then), pids): ((_, String, &str), Vec<String>)| {
        let es = if pids.len() == 1 { "" } else { "es" };
        format!("{what} (process{es} {}); {then}", pids.join(", "))
    };
    groups.into_iter().map(text).collect()
}

/// `None` if the process list cannot be read.
// shortcut: programs in WSL, a container or on another PC are not seen; warn about shared folders
// if users keep a provider home there.
pub struct Processes(Option<Vec<Process>>);

impl Processes {
    pub fn read() -> Self {
        let Ok(mut system) = System::new() else {
            return Self(None);
        };
        let basic = ProcessRefreshKind::nothing().without_tasks();
        if system.refresh_processes_specifics(ProcessesToUpdate::All, true, basic) == 0 {
            return Self(None);
        }
        let name = |process: &sysinfo::Process| {
            let name = process.name().to_string_lossy().to_lowercase();
            name.strip_suffix(".exe").unwrap_or(&name).to_owned()
        };
        let candidates: Vec<_> = system
            .processes()
            .values()
            .filter(|process| {
                let name = name(process);
                ["claude", "codex", "chatgpt"]
                    .iter()
                    .any(|p| name.starts_with(p))
                    || matches!(name.as_str(), "node" | "bun")
            })
            .map(sysinfo::Process::pid)
            .collect();
        // Command lines are read only for these processes.
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&candidates),
            false,
            basic
                .with_cmd(UpdateKind::Always)
                .with_exe(UpdateKind::Always),
        );
        let processes = candidates.iter().filter_map(|&pid| system.process(pid));
        Self(Some(
            processes
                .map(|process| Process {
                    pid: process.pid().as_u32(),
                    name: name(process),
                    exe: process.exe().map(Path::to_path_buf),
                    args: process
                        .cmd()
                        .iter()
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect(),
                    start: process.start_time(),
                })
                .collect(),
        ))
    }

    pub fn readable(&self) -> bool {
        self.0.is_some()
    }

    /// Every program that counts as this provider in the rules below.
    pub fn running(&self, provider: Provider) -> Vec<Running> {
        let programs = self.0.iter().flatten().filter(|process| match provider {
            Provider::Claude => process.is_claude(),
            Provider::Codex => process.is_codex() || process.is_desktop_app(provider),
        });
        let mut running: Vec<_> = programs
            .map(|process| Running {
                name: process.name.clone(),
                pid: process.pid,
                kind: if process.is_desktop_app(provider) {
                    RunningKind::DesktopApp
                } else if process.args.is_empty() {
                    RunningKind::Unreadable
                } else if matches!(process.name.as_str(), "node" | "bun") {
                    RunningKind::MaybeClaude
                } else if match provider {
                    // The supervisor of background sessions.
                    Provider::Claude => process.args.get(1).is_some_and(|arg| arg == "daemon"),
                    // Stricter than `is_server`, because a prompt can have "-server" in it too.
                    Provider::Codex => process
                        .args
                        .iter()
                        .any(|arg| arg.ends_with("-server") && !arg.contains(char::is_whitespace)),
                } {
                    RunningKind::Server
                } else {
                    RunningKind::Terminal
                },
            })
            .collect();
        running.sort_by_key(|program| program.pid);
        running
    }

    /// Why nothing may be deleted for this provider at the moment.
    pub fn desktop_app(&self, provider: Provider) -> Option<&'static str> {
        let mut processes = self.0.iter().flatten();
        processes
            .any(|process| process.is_desktop_app(provider))
            .then_some(match provider {
                Provider::Claude => "the Claude desktop app is running; quit the app fully",
                Provider::Codex => {
                    "the ChatGPT or Codex desktop app is running; quit the app fully"
                }
            })
    }

    /// Why Claude Code may be running, with any session open.
    pub fn claude_running(&self) -> Option<&'static str> {
        if !self.readable() {
            return Some("the list of running programs cannot be read");
        }
        let running = self.0.iter().flatten().any(Process::is_claude);
        self.desktop_app(Provider::Claude)
            .or(self.node_may_be_claude())
            .or(running.then_some("Claude Code is running; close every window of it"))
    }

    /// Why nothing may be deleted when only Node.js or Bun programs look like Claude Code.
    pub fn node_may_be_claude(&self) -> Option<&'static str> {
        let mut claude = self.0.iter().flatten().filter(|p| p.is_claude()).peekable();
        claude.peek()?;
        (!claude.any(|p| p.name.starts_with("claude")))
            .then_some("a Node.js or Bun program may be Claude Code; close it")
    }

    /// `records` must be older than this process list, so that a new session is not missed.
    pub fn set_claude_states(&self, records: &[LiveRecord], inventory: &mut Inventory) {
        let claude: Vec<_> = self.0.iter().flatten().filter(|p| p.is_claude()).collect();
        let mut alive: HashSet<_> = records
            .iter()
            .filter(|record| claude.iter().any(|process| record.is_of(process)))
            .map(|record| record.session_id.clone())
            .collect();
        // A subagent runs inside its session.
        for link in &inventory.links {
            if alive.contains(&link.parent_id) {
                alive.insert(link.child_id.clone());
            }
        }
        for session in &mut inventory.sessions {
            session.state = if alive.contains(&session.id) {
                RunState::Alive
            } else if self.claude_running().is_none() {
                RunState::Dead
            } else {
                // Not every Claude process has a live record, so any of them can have it open.
                RunState::Unknown
            };
        }
    }

    pub fn set_codex_states(&self, home: Option<&Path>, inventory: &mut Inventory) {
        let codex: Vec<_> = self.0.iter().flatten().filter(|p| p.is_codex()).collect();
        // Without this folder, a running Codex may be too old to lock its sessions.
        let locks = home.is_some_and(|home| {
            store::entry_metadata(&home.join(LOCKS)).is_ok_and(|metadata| metadata.is_dir())
        });
        let trusted = self.readable()
            && self.desktop_app(Provider::Codex).is_none()
            && !codex.iter().any(|process| process.is_server())
            && (locks || codex.is_empty());
        for session in &mut inventory.sessions {
            session.state = match home.and_then(|home| is_locked(home, &session.id)) {
                Some(true) => RunState::Alive,
                Some(false) if trusted => RunState::Dead,
                _ => RunState::Unknown,
            };
        }
    }
}

const LOCKS: &str = "thread-writer-locks";

/// Whether a Codex process holds the session's writer lock, or `None` if that is unclear. Taking
/// the lock to find out could make Codex fail, but Windows also refuses to read a locked file.
fn is_locked(home: &Path, id: &str) -> Option<bool> {
    const ERROR_LOCK_VIOLATION: i32 = 33;
    let path = home.join(LOCKS).join(format!("{id}.lock"));
    match store::open(home, &path).and_then(|mut file| file.read(&mut [0])) {
        Ok(_) => cfg!(windows).then_some(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(false),
        Err(error) if cfg!(windows) && error.raw_os_error() == Some(ERROR_LOCK_VIOLATION) => {
            Some(true)
        }
        Err(_) => None,
    }
}

/// The only fields that are read from `sessions/<number>.json`, which also holds a token.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveRecord {
    pid: u32,
    session_id: String,
    /// When the process started, in Windows file time.
    proc_start: Option<String>,
    /// Unix milliseconds.
    started_at: Option<u64>,
}

impl LiveRecord {
    /// After a crash the record stays, and Windows can give its process ID to another program.
    fn is_of(&self, process: &Process) -> bool {
        if self.pid != process.pid || process.start == 0 {
            return false;
        }
        let file_time = self.proc_start.as_ref().and_then(|time| time.parse().ok());
        let start = file_time.and_then(|time: u64| {
            const UNIX_EPOCH: u64 = 116_444_736_000_000_000;
            Some(time.checked_sub(UNIX_EPOCH)? / 10_000_000)
        });
        match (start, self.started_at) {
            (Some(start), _) => start.abs_diff(process.start) <= 2,
            // The process that wrote the record is older than the record.
            (None, Some(written)) => process.start <= written / 1000 + 2,
            (None, None) => false,
        }
    }
}

/// Records that cannot be read are left out: they never prove that a session is closed.
pub fn live_records(home: &Path) -> Vec<LiveRecord> {
    let folder = home.join("sessions");
    if store::entry_metadata(&folder).is_err() {
        return Vec::new();
    }
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let number = name.strip_suffix(".json")?;
            if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let text = store::read_settings(home, &format!("sessions/{name}")).ok()??;
            serde_json::from_str(&text).ok()
        })
        .collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::model::{Session, SubagentLink};

    const A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const CLI: &str = r"C:\Users\x\.local\bin\claude.exe";
    const CLAUDE_APP: &str = r"C:\Program Files\WindowsApps\Claude_1.0_x64__x\app\Claude.exe";
    const CODEX_APP: &str = r"C:\Program Files\WindowsApps\OpenAI.Codex_1.0_x64__x\app";

    pub fn none() -> Processes {
        Processes(Some(Vec::new()))
    }

    pub fn claude_app() -> Processes {
        running([process(CLAUDE_APP, &["Claude"])])
    }

    pub fn claude_terminal() -> Processes {
        running([process(CLI, &["claude"])])
    }

    pub fn claude_in_node() -> Processes {
        running([process(
            r"C:\tools\node.exe",
            &["node", r"C:\x\claude\cli.js"],
        )])
    }

    /// One program of every kind for each provider, with a prompt in its arguments.
    pub fn with_a_secret() -> Processes {
        const SECRET: &str = "SECRET-PROMPT";
        let mut all = [
            process(CLAUDE_APP, &["Claude", SECRET]),
            process(CLI, &["claude", "-p", SECRET]),
            process(CLI, &["claude", "daemon", "run", SECRET]),
            process(CLI, &["claude", "--resume", SECRET]),
            process(r"C:\tools\node.exe", &["node", "claude", SECRET]),
            process(r"C:\npm\codex.exe", &["codex", "app-server", SECRET]),
            process(r"C:\npm\codex.exe", &["codex", SECRET]),
            process(&format!("{CODEX_APP}\\ChatGPT.exe"), &["ChatGPT", SECRET]),
            process(r"C:\npm\codex.exe", &[]),
        ];
        for (process, pid) in all.iter_mut().zip(101..) {
            process.pid = pid;
        }
        running(all)
    }

    fn process(exe: &str, args: &[&str]) -> Process {
        let name = exe.rsplit('\\').next().unwrap().to_lowercase();
        Process {
            pid: 7,
            name: name.trim_end_matches(".exe").into(),
            exe: Some(exe.into()),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            start: 1_000_000,
        }
    }

    fn running(processes: impl Into<Vec<Process>>) -> Processes {
        Processes(Some(processes.into()))
    }

    /// Two sessions, the first with a subagent.
    fn inventory() -> Inventory {
        let session = |id: &str| Session::new(id.into());
        Inventory {
            sessions: [A, B, "agent"].map(session).into(),
            links: vec![SubagentLink {
                parent_id: A.into(),
                child_id: "agent".into(),
            }],
            ..Inventory::default()
        }
    }

    fn states(inventory: &Inventory) -> Vec<RunState> {
        inventory.sessions.iter().map(|s| s.state).collect()
    }

    #[cfg(windows)]
    #[test]
    fn codex_sessions_follow_their_writer_lock() {
        use RunState::{Alive, Dead, Unknown};
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let read = |processes: &Processes| {
            let mut inventory = inventory();
            processes.set_codex_states(Some(home), &mut inventory);
            states(&inventory)[..2].to_vec()
        };
        let terminal = process(r"C:\npm\codex.exe", &["codex"]);
        assert_eq!(read(&none()), [Dead, Dead]);
        // No lock folder: this Codex may not use locks.
        assert_eq!(read(&running([terminal.clone()])), [Unknown, Unknown]);

        fs::create_dir(home.join(LOCKS)).unwrap();
        for id in [A, B] {
            fs::write(home.join(LOCKS).join(format!("{id}.lock")), "").unwrap();
        }
        let held = fs::File::open(home.join(LOCKS).join(format!("{A}.lock"))).unwrap();
        held.try_lock().unwrap();
        assert_eq!(read(&none()), [Alive, Dead]);
        assert_eq!(read(&running([terminal])), [Alive, Dead]);
        assert_eq!(read(&Processes(None)), [Alive, Unknown]);

        // A server or the desktop app can have a session open without a lock.
        let hidden = process(r"C:\npm\codex.exe", &[]);
        let server = process(r"C:\npm\codex.exe", &["codex", "app-server", "--listen"]);
        let app = process(&format!("{CODEX_APP}\\ChatGPT.exe"), &["ChatGPT"]);
        for process in [hidden, server, app] {
            assert_eq!(read(&running([process])), [Alive, Unknown]);
        }
        drop(held);
        assert_eq!(read(&none()), [Dead, Dead]);

        // Something unexpected instead of a lock file.
        fs::create_dir(home.join(LOCKS).join("x.lock")).unwrap();
        assert_eq!(is_locked(home, "x"), None);
        let mut inventory = inventory();
        none().set_codex_states(None, &mut inventory);
        assert_eq!(states(&inventory), [Unknown; 3]);
    }

    #[test]
    fn claude_sessions_follow_their_live_record() {
        use RunState::{Alive, Dead, Unknown};
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let read = |processes: &Processes| {
            let mut inventory = inventory();
            processes.set_claude_states(&live_records(home), &mut inventory);
            states(&inventory)
        };
        let claude = process(CLI, &["claude"]);
        assert_eq!(read(&none()), [Dead; 3]);
        assert_eq!(read(&running([claude.clone()])), [Unknown; 3]);

        fs::create_dir(home.join("sessions")).unwrap();
        let record = |time: &str| {
            let text = format!(r#"{{"pid":7,"sessionId":"{A}","peerToken":"SECRET"{time}}}"#);
            fs::write(home.join("sessions/7.json"), text).unwrap();
        };
        fs::write(home.join("sessions/8.json"), "not json").unwrap();
        fs::write(home.join("sessions/7.ab.key"), "SECRET").unwrap();
        // 1,000,000 seconds after 1970.
        for time in [
            r#","procStart":"116454736000000000""#,
            r#","startedAt":1000900000"#,
        ] {
            record(time);
            assert_eq!(live_records(home).len(), 1);
            assert!(!format!("{:?}", live_records(home)).contains("SECRET"));
            assert_eq!(read(&running([claude.clone()])), [Alive, Unknown, Alive]);
            // A crash leftover: the process is gone, or its ID now belongs to a newer one.
            assert_eq!(read(&none()), [Dead; 3]);
            let mut reused = claude.clone();
            reused.start = 2_000_000;
            assert_eq!(read(&running([reused])), [Unknown; 3]);
            let mut other = process(r"C:\tools\node.exe", &["node", "server.js"]);
            assert_eq!(read(&running([other.clone()])), [Dead; 3]);
            other.args.clear();
            other.start = 2_000_000;
            assert_eq!(read(&running([other])), [Unknown; 3]);
            let mut unknown_start = claude.clone();
            unknown_start.start = 0;
            assert_eq!(read(&running([unknown_start])), [Unknown; 3]);
            assert_eq!(read(&Processes(None)), [Unknown; 3]);
        }
        record("");
        assert_eq!(read(&running([claude])), [Unknown; 3]);
    }

    #[test]
    fn any_claude_process_counts_as_running() {
        let reason = |processes: Processes| processes.claude_running().unwrap_or_default();
        assert_eq!(none().claude_running(), None);
        let other = process(r"C:\tools\node.exe", &["node", "server.js"]);
        assert_eq!(running([other]).claude_running(), None);
        assert!(reason(Processes(None)).contains("cannot be read"));
        assert!(reason(claude_app()).contains("quit the app"));
        assert!(reason(claude_terminal()).contains("Claude Code is running"));
        let hidden = process(r"C:\tools\node.exe", &[]);
        let bun = process(r"C:\tools\bun.exe", &["bun", "claude"]);
        for process in [hidden.clone(), bun] {
            assert!(reason(running([process])).contains("Node.js or Bun"));
        }
        assert!(reason(claude_in_node()).contains("Node.js or Bun"));
        let both = running([hidden, process(CLI, &["claude"])]);
        assert!(reason(both).contains("Claude Code is running"));
    }

    #[test]
    fn what_runs_is_named_by_kind_and_without_its_arguments() {
        use RunningKind::{DesktopApp, MaybeClaude, Server, Terminal, Unreadable};
        let processes = with_a_secret();
        let kinds = |provider| {
            let running = processes.running(provider).into_iter();
            running.map(|r| (r.pid, r.kind)).collect::<Vec<_>>()
        };
        assert_eq!(
            kinds(Provider::Claude),
            [
                (101, DesktopApp),
                (102, Terminal),
                (103, Server),
                (104, Terminal),
                (105, MaybeClaude)
            ]
        );
        assert_eq!(
            kinds(Provider::Codex),
            [
                (106, Server),
                (107, Terminal),
                (108, DesktopApp),
                (109, Unreadable)
            ]
        );
        let mut all = String::new();
        for (provider, expected) in [
            (
                Provider::Claude,
                "Claude Code is running (processes 102, 104); close it",
            ),
            (
                Provider::Codex,
                "a Codex background server is running (process 106); it has",
            ),
        ] {
            let running = processes.running(provider);
            let texts = running_texts(provider, &running);
            assert_eq!(texts.len(), 4);
            assert!(texts.iter().any(|t| t.starts_with(expected)), "{texts:?}");
            all += &format!("{running:?} {texts:?}");
        }
        assert!(all.contains("claude") && !all.contains("SECRET"), "{all}");

        // A search helper and prompts only look like servers.
        const PROMPT: &str = "fix the web-server";
        let codex = running([process(r"C:\npm\codex.exe", &["codex", PROMPT])]);
        let claude = running([
            process(CLI, &["claude.exe", "rg", "--ant-search-server"]),
            process(CLI, &["claude", PROMPT]),
        ]);
        for (provider, processes) in [(Provider::Claude, &claude), (Provider::Codex, &codex)] {
            let running = processes.running(provider);
            assert!(!running.is_empty() && running.iter().all(|r| r.kind == Terminal));
        }
        // The label changes nothing about what blocks.
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join(LOCKS)).unwrap();
        let mut inventory = inventory();
        codex.set_codex_states(Some(temp.path()), &mut inventory);
        assert_eq!(states(&inventory), [RunState::Unknown; 3]);
        assert_eq!(none().running(Provider::Codex), []);
        assert_eq!(Processes(None).running(Provider::Claude), []);
    }

    #[test]
    fn desktop_apps_are_told_apart_from_the_command_line() {
        let found = |exe: &str| {
            let processes = running([process(exe, &["x"])]);
            [Provider::Claude, Provider::Codex].map(|p| processes.desktop_app(p).is_some())
        };
        assert_eq!(found(CLAUDE_APP), [true, false]);
        assert_eq!(
            found(r"C:\Users\x\AppData\Local\AnthropicClaude\app-1.0\claude.exe"),
            [true, false]
        );
        for app in ["ChatGPT.exe", "Codex.exe"] {
            assert_eq!(found(&format!("{CODEX_APP}\\{app}")), [false, true]);
        }
        for other in [
            CLI.to_owned(),
            r"C:\npm\codex.exe".into(),
            format!("{CODEX_APP}\\resources\\codex.exe"),
            format!("{CODEX_APP}\\resources\\codex-windows-sandbox-service.exe"),
        ] {
            assert_eq!(found(&other), [false, false], "{other}");
        }
        assert!(!process(r"C:\codex-windows-sandbox-service.exe", &[]).is_codex());
        assert!(process(r"C:\codex-x86_64-pc-windows-msvc.exe", &[]).is_codex());
    }

    #[test]
    fn the_real_process_list_can_be_read() {
        assert!(Processes::read().readable());
    }
}
