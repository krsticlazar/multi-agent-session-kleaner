//! Joins what the providers' adapters found into one list of projects.

use crate::{
    claude, codex,
    model::{Kept, Project, Provider, Root, RootKind, Session, SubagentLink},
    proc::{self, Processes},
    store::Env,
};
use std::{collections::BTreeMap, fs, io, path::Path};

pub struct ProviderData {
    pub provider: Provider,
    pub roots: Vec<Root>,
    pub projects: Vec<Project>,
    pub links: Vec<SubagentLink>,
    /// Codex sessions that must be deleted before the session in their `forked_from`.
    pub side_chats: Vec<String>,
    /// What Codex's database says, to compare with the session files. Empty for Claude Code.
    pub codex_state: codex::State,
    pub unassigned: Vec<Kept>,
    pub notes: Vec<&'static str>,
}

/// `processes` is called after the live records are read, see `Processes::set_claude_states`.
pub fn collect(env: Env, processes: impl FnOnce() -> Processes) -> [ProviderData; 2] {
    let codex_roots = codex::roots(env);
    let claude_roots = claude::roots(env);
    let codex = codex::inventory(&codex_roots);
    let claude = claude::inventory(env, &claude_roots);
    let records = home(&claude_roots, RootKind::ClaudeHome).map(proc::live_records);
    let processes = processes();

    [
        (
            Provider::Codex,
            codex_roots,
            codex.inventory,
            codex.side_chats,
            codex.state,
        ),
        (
            Provider::Claude,
            claude_roots,
            claude,
            Vec::new(),
            codex::State::default(),
        ),
    ]
    .map(|(provider, roots, mut inventory, side_chats, state)| {
        match provider {
            Provider::Codex => {
                processes.set_codex_states(home(&roots, RootKind::CodexHome), &mut inventory);
            }
            Provider::Claude => {
                processes.set_claude_states(records.as_deref().unwrap_or_default(), &mut inventory);
            }
        }
        if let Some(reason) = processes.desktop_app(provider) {
            for session in &mut inventory.sessions {
                session.blocked.push(reason.into());
            }
        }
        if !processes.readable() {
            inventory
                .notes
                .push("the list of running programs cannot be read");
        }
        ProviderData {
            provider,
            roots,
            projects: group(inventory.sessions),
            links: inventory.links,
            side_chats,
            codex_state: state,
            unassigned: inventory.unassigned,
            notes: inventory.notes,
        }
    })
}

fn home(roots: &[Root], kind: RootKind) -> Option<&Path> {
    let mut roots = roots.iter().filter(|root| root.kind == kind);
    roots.find_map(Root::ready)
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
                // A missing path only proves the folder is gone if its root is available.
                folder_missing: path.as_deref().is_some_and(|path| {
                    fs::metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                        && path.ancestors().last().is_some_and(|root| root.is_dir())
                }),
                path,
                sessions: Vec::new(),
            })
            .sessions
            .push(session);
    }
    projects.into_values().collect()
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
            [(true, false, 3), (true, true, 1), (false, false, 1)]
        );
        let archived = codex.projects[0].sessions.iter().filter(|s| s.archived);
        assert_eq!(archived.count(), 1);
        assert_eq!(codex.projects.iter().map(Project::size).sum::<u64>(), total);
    }

    #[cfg(windows)]
    #[test]
    fn unavailable_drive_does_not_make_project_missing() {
        let root = ('D'..='Z')
            .map(|letter| std::path::PathBuf::from(format!("{letter}:\\")))
            .find(|root| !root.exists())
            .expect("an unused drive letter");
        let mut session = Session::new(Provider::Codex, "session".into());
        session.cwd = Some(root.join("project"));
        assert!(!group(vec![session])[0].folder_missing);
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
