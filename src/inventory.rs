//! Joins what the providers' adapters found into one list of projects.

use crate::{
    claude, codex,
    model::{
        Inventory, Kept, Memory, Project, Provider, Root, RootKind, Session, SubagentLink,
        ready_root,
    },
    plan::purge_path,
    proc::{self, LiveRecord, Processes, Running},
    store::{self, Env, Memo},
};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Component, Path, PathBuf, Prefix},
};

pub struct ProviderData {
    pub provider: Provider,
    pub roots: Vec<Root>,
    /// Where each of `roots` really is, because a root may be a link. `None` if it is not ready or
    /// that cannot be found out.
    pub targets: Vec<Option<PathBuf>>,
    pub projects: Vec<Project>,
    pub links: Vec<SubagentLink>,
    /// Codex sessions that must be deleted before the session in their `forked_from`.
    pub side_chats: Vec<String>,
    /// What Codex's database says, to compare with the session files. Empty for Claude Code.
    pub codex_state: codex::State,
    pub unassigned: Vec<Kept>,
    pub memories: Vec<Memory>,
    pub notes: Vec<&'static str>,
    /// Programs of the provider, which can have sessions open.
    pub running: Vec<Running>,
    /// Why no project may be purged, whatever its sessions say.
    pub blocked: Vec<String>,
    /// See `claude::entries`. Not in `notes`, because a deletion does not need them.
    pub entries: Result<Vec<String>, &'static str>,
    /// The projects of `entries` that are not in `projects`, so these have no sessions.
    pub without_sessions: Vec<Project>,
}

/// The content of session files that do not change between two inventories. Reading them, above all
/// whole Claude Code transcripts, is most of the work.
#[derive(Clone, Default)]
pub struct Cache {
    codex: Memo<codex::Header>,
    claude: Memo<claude::Transcript>,
}

/// `processes` is called after the live records are read, see `Processes::set_claude_states`.
pub fn collect(env: Env, processes: impl FnOnce() -> Processes) -> [ProviderData; 2] {
    let mut cache = Cache::default();
    let found = [Provider::Codex, Provider::Claude].map(|p| Found::read(env, p, &mut cache));
    let processes = processes();
    found.map(|found| found.finish(&processes))
}

/// The same for one provider, without reading unchanged session files again.
pub fn collect_one(
    env: Env,
    provider: Provider,
    cache: &mut Cache,
    processes: impl FnOnce() -> Processes,
) -> ProviderData {
    let found = Found::read(env, provider, cache);
    found.finish(&processes())
}

/// An inventory without the running state.
struct Found {
    provider: Provider,
    roots: Vec<Root>,
    inventory: Inventory,
    side_chats: Vec<String>,
    state: codex::State,
    records: Vec<LiveRecord>,
    entries: Result<Vec<String>, &'static str>,
}

impl Found {
    fn read(env: Env, provider: Provider, cache: &mut Cache) -> Self {
        match provider {
            Provider::Codex => {
                let roots = codex::roots(env);
                let found = codex::inventory(&roots, &mut cache.codex);
                Self {
                    provider,
                    roots,
                    inventory: found.inventory,
                    side_chats: found.side_chats,
                    state: found.state,
                    records: Vec::new(),
                    entries: Ok(Vec::new()),
                }
            }
            Provider::Claude => {
                let roots = claude::roots(env);
                let inventory = claude::inventory(env, &roots, &mut cache.claude);
                let records = ready_root(&roots, RootKind::ClaudeHome).map(proc::live_records);
                Self {
                    provider,
                    entries: claude::entries(&roots),
                    roots,
                    inventory,
                    side_chats: Vec::new(),
                    state: codex::State::default(),
                    records: records.unwrap_or_default(),
                }
            }
        }
    }

    fn finish(self, processes: &Processes) -> ProviderData {
        let Self {
            provider,
            roots,
            mut inventory,
            side_chats,
            state,
            records,
            entries,
        } = self;
        match provider {
            Provider::Codex => {
                processes.set_codex_states(ready_root(&roots, RootKind::CodexHome), &mut inventory);
            }
            Provider::Claude => {
                processes.set_claude_states(&records, &mut inventory);
                let running = processes.claude_running().map(str::to_owned);
                inventory.blocked.extend(running);
            }
        }
        let node = match provider {
            Provider::Claude => processes.node_may_be_claude(),
            Provider::Codex => None,
        };
        if let Some(reason) = processes.desktop_app(provider).or(node) {
            for session in &mut inventory.sessions {
                session.blocked.push(reason.into());
            }
        }
        if !processes.readable() {
            inventory
                .notes
                .push("the list of running programs cannot be read");
        }
        let target = |root: &Root| fs::canonicalize(root.ready()?).ok();
        let projects = group(inventory.sessions);
        ProviderData {
            provider,
            without_sessions: without_sessions(entries.as_deref().unwrap_or_default(), &projects),
            targets: roots.iter().map(target).collect(),
            roots,
            projects,
            links: inventory.links,
            side_chats,
            codex_state: state,
            unassigned: inventory.unassigned,
            memories: inventory.memories,
            notes: inventory.notes,
            running: processes.running(provider),
            blocked: inventory.blocked,
            entries,
        }
    }
}

/// One project for each folder, and the sessions with an unknown project last.
fn group(sessions: Vec<Session>) -> Vec<Project> {
    let mut projects = BTreeMap::new();
    for session in sessions {
        let path = session.cwd.clone().filter(|path| path.is_absolute());
        let key = path.as_deref().map(key);
        projects
            .entry((key.is_none(), key))
            .or_insert_with(|| Project {
                folder_missing: path.as_deref().map_or(Some(false), folder_missing),
                path,
                sessions: Vec::new(),
            })
            .sessions
            .push(session);
    }
    projects.into_values().collect()
}

/// A missing path only proves that the folder is gone if its root is available.
fn folder_missing(path: &Path) -> Option<bool> {
    (store::on_local_drive(path) && path.ancestors().last().is_some_and(Path::is_dir))
        .then(|| fs::metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound))
}

/// One project for all spellings of an entry. Only paths with a drive letter.
fn without_sessions(entries: &[String], projects: &[Project]) -> Vec<Project> {
    let known = |id: &str| {
        projects
            .iter()
            .any(|p| p.path.as_deref().map(key).as_deref() == Some(id))
    };
    let mut found = BTreeMap::new();
    for entry in entries {
        let path = purge_path(Path::new(entry));
        let drive = matches!(path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)));
        let id = key(&path);
        if path.is_absolute() && drive && !known(&id) {
            found.entry(id).or_insert_with(|| Project {
                folder_missing: folder_missing(&path),
                path: Some(path),
                sessions: Vec::new(),
            });
        }
    }
    found.into_values().collect()
}

/// The same for every spelling of one path.
pub fn key(path: &Path) -> String {
    let path = path.to_string_lossy();
    if !cfg!(windows) {
        return path.trim_end_matches('/').to_owned();
    }
    let path = path.replace('/', "\\").to_lowercase();
    let path = match path.strip_prefix(r"\\?\unc\") {
        Some(share) => format!(r"\\{share}"),
        None => path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned(),
    };
    path.trim_end_matches('\\').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        proc::tests::{claude_app, none},
        store::tests::env,
    };

    #[cfg(windows)]
    #[test]
    fn sessions_are_grouped_by_project() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let day = home.join("sessions/2026/12/13");
        let archive = home.join("archived_sessions");
        for folder in [&day, &archive, &temp.path().join("my-app")] {
            fs::create_dir_all(folder).unwrap();
        }
        let app = temp.path().join("my-app").to_string_lossy().into_owned();
        let gone = temp.path().join("my_app").to_string_lossy().into_owned();
        let mut total = 0;
        for (number, folder, cwd) in [
            (1, &day, app.clone()),
            (2, &archive, app.to_uppercase().replace('\\', "/") + "/"),
            (3, &day, format!(r"\\?\{app}")),
            (4, &day, gone),
            (5, &day, "relative".into()),
        ] {
            let id = format!("aaaaaaaa-0000-4000-8000-00000000000{number}");
            let row = serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":cwd}});
            let text = format!("{row}\n");
            total += text.len() as u64;
            let name = format!("rollout-2026-12-13T12-00-00-{id}.jsonl");
            fs::write(folder.join(name), text).unwrap();
        }
        let env = env(&[("CODEX_HOME", &home), ("CLAUDE_CONFIG_DIR", &home)]);
        let [codex, claude] = collect(&env, none);
        assert!(claude.projects.is_empty());
        let projects: Vec<_> = codex
            .projects
            .iter()
            .map(|p| (p.path.is_some(), p.folder_missing, p.sessions.len()))
            .collect();
        assert_eq!(
            projects,
            [
                (true, Some(false), 3),
                (true, Some(true), 1),
                (false, Some(false), 1)
            ]
        );
        let archived = codex.projects[0].sessions.iter().filter(|s| s.archived);
        assert_eq!(archived.count(), 1);
        assert_eq!(codex.projects.iter().map(Project::size).sum::<u64>(), total);
    }

    #[cfg(windows)]
    #[test]
    fn an_unavailable_or_network_folder_is_not_checked() {
        let root = ('D'..='Z')
            .map(|letter| std::path::PathBuf::from(format!("{letter}:\\")))
            .find(|root| !root.exists())
            .expect("an unused drive letter");
        for path in [
            root.join("project"),
            r"\\192.0.2.1\share\project".into(),
            r"\\?\UNC\192.0.2.1\share\project".into(),
        ] {
            let mut session = Session::new("session".into());
            session.cwd = Some(path);
            assert_eq!(group(vec![session])[0].folder_missing, None);
        }
    }

    #[test]
    fn a_running_desktop_app_blocks_only_its_own_provider() {
        let temp = tempfile::tempdir().unwrap();
        let id = "aaaaaaaa-0000-4000-8000-000000000001";
        for (name, row) in [
            (
                format!("sessions/2026/12/13/rollout-2026-12-13T12-00-00-{id}.jsonl"),
                serde_json::json!({"type": "session_meta", "payload": {"id": id}}),
            ),
            (
                format!("projects/x/{id}.jsonl"),
                serde_json::json!({"type": "user", "sessionId": id, "cwd": temp.path()}),
            ),
        ] {
            let path = temp.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("{row}\n")).unwrap();
        }
        let env = env(&[
            ("CODEX_HOME", temp.path()),
            ("CLAUDE_CONFIG_DIR", temp.path()),
        ]);
        let blocked = |processes: fn() -> Processes| {
            collect(&env, processes).map(|data| {
                let reasons = &data.projects[0].sessions[0].blocked;
                reasons.iter().any(|reason| reason.contains("quit the app"))
            })
        };
        assert_eq!(blocked(none), [false, false]);
        assert_eq!(blocked(claude_app), [false, true]);
    }
}
