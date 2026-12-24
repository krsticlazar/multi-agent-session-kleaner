//! `--dump`: the inventory as text, without anything from a conversation.

use crate::{
    inventory::{self, ProviderData},
    model::{Kept, Project, Provider, RootKind, RootState, RunState, Session},
    proc::Processes,
};
use std::{
    fmt::{self, Write as _},
    io::{self, Write as _},
    path::Path,
};

pub fn run() -> io::Result<()> {
    connect_output()?;
    let data = inventory::collect(&|name| std::env::var_os(name), Processes::read);
    let mut text = String::new();
    write(&mut text, &data).map_err(io::Error::other)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

/// The release exe is not a console program: a redirect works, but a terminal must be attached.
#[cfg(windows)]
pub fn connect_output() -> io::Result<()> {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType},
        System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE, SetStdHandle,
        },
    };
    // SAFETY: these calls take no pointers, and an invalid handle only makes them fail.
    unsafe {
        let given = GetStdHandle(STD_OUTPUT_HANDLE);
        let kind = GetFileType(given);
        if matches!(kind, FILE_TYPE_DISK | FILE_TYPE_PIPE) {
            return Ok(());
        }
        // Fails if there is a console already, which is fine.
        AttachConsole(ATTACH_PARENT_PROCESS);
        let output = if kind == FILE_TYPE_CHAR {
            given
        } else {
            let console = std::fs::File::options()
                .read(true)
                .write(true)
                .open("CONOUT$")?;
            console.into_raw_handle()
        };
        if SetStdHandle(STD_OUTPUT_HANDLE, output) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn connect_output() -> io::Result<()> {
    Ok(())
}

/// Session names are left out on purpose: providers make them from the prompts.
fn write(out: &mut String, data: &[ProviderData]) -> fmt::Result {
    writeln!(
        out,
        "MASKL inventory. Sizes are estimates: file lengths, not space on disk."
    )?;
    for provider in data {
        write_provider(out, provider)?;
    }
    Ok(())
}

fn write_provider(out: &mut String, data: &ProviderData) -> fmt::Result {
    let name = match data.provider {
        Provider::Claude => "Claude Code",
        Provider::Codex => "Codex",
    };
    writeln!(out, "\n{name}")?;
    for root in &data.roots {
        let kind = match root.kind {
            RootKind::ClaudeHome | RootKind::CodexHome => "home",
            RootKind::ClaudeTemp => "temp",
            RootKind::CodexSqlite => "databases",
        };
        let state = match &root.state {
            RootState::Ready(path) => shown(path),
            RootState::Missing(path) => format!("missing: {}", shown(path)),
            RootState::Unreadable(path) => format!("unreadable: {}", shown(path)),
            RootState::Unknown(reason) => format!("unknown: {reason}"),
        };
        writeln!(out, "  root ({kind}, from {:?}): {state}", root.origin)?;
    }
    for note in &data.notes {
        writeln!(out, "  note: {note}")?;
    }
    for project in &data.projects {
        let path = project.path.as_deref().map_or("unknown".into(), shown);
        let missing = match project.folder_missing {
            Some(true) => " (folder is missing)",
            Some(false) => "",
            None => " (folder is not checked)",
        };
        let (count, size) = (project.sessions.len(), project.size());
        writeln!(out, "  project: {path}{missing}")?;
        writeln!(out, "    {count} sessions and subagents, {size} bytes")?;
        for session in &project.sessions {
            write_session(out, data, session)?;
        }
    }
    for kept in &data.unassigned {
        write_kept(out, "  not in a session", kept)?;
    }

    let sessions = || data.projects.iter().flat_map(|project| &project.sessions);
    let kept = || sessions().flat_map(|s| &s.kept).chain(&data.unassigned);
    let owned: u64 = data.projects.iter().map(Project::size).sum();
    let other: u64 = kept().filter_map(|kept| kept.size).sum();
    writeln!(
        out,
        "  total: {} sessions and subagents, {} files, {} bytes ({owned} in sessions, {other} kept), {} entries not measured",
        sessions().count(),
        sessions().map(|session| session.files.len()).sum::<usize>(),
        owned + other,
        kept().filter(|kept| kept.size.is_none()).count(),
    )
}

fn write_session(out: &mut String, data: &ProviderData, session: &Session) -> fmt::Result {
    let state = match session.state {
        RunState::Alive => "alive",
        RunState::Dead => "dead",
        RunState::Unknown => "unknown",
    };
    let (files, size) = (session.files.len(), session.size());
    write!(
        out,
        "    session {}: {state}, {files} files, {size} bytes",
        session.id
    )?;
    if session.files.is_empty() {
        write!(out, ", no session file, only database rows")?;
    }
    if session.archived {
        write!(out, ", archived")?;
    }
    for link in data.links.iter().filter(|link| link.child_id == session.id) {
        write!(out, ", subagent of {}", link.parent_id)?;
    }
    if let Some(source) = &session.forked_from {
        let kind = if data.side_chats.contains(&session.id) {
            "side chat"
        } else {
            "fork"
        };
        write!(out, ", {kind} of {source}")?;
    }
    writeln!(out)?;
    for reason in &session.blocked {
        writeln!(out, "      blocked: {reason}")?;
    }
    for kept in &session.kept {
        write_kept(out, "      kept", kept)?;
    }
    Ok(())
}

fn write_kept(out: &mut String, label: &str, kept: &Kept) -> fmt::Result {
    let size = kept
        .size
        .map_or("size unknown".into(), |size| format!("{size} bytes"));
    writeln!(
        out,
        "{label}: {}, {size}, {}",
        shown(&kept.path),
        kept.reason
    )
}

/// A path in a transcript can hold anything, also codes that control a terminal.
fn shown(path: &Path) -> String {
    path.to_string_lossy().replace(char::is_control, "\u{fffd}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        plan::tests::{A, Fixture},
        proc::tests::with_a_secret,
    };

    #[test]
    fn the_dump_has_no_command_line() {
        let fixture = Fixture::new();
        fixture.codex(A, false, "", "");
        fixture.claude("my app", A);
        let mut text = String::new();
        write(
            &mut text,
            &inventory::collect(&fixture.env(), with_a_secret),
        )
        .unwrap();
        assert!(
            text.contains("quit the app") && !text.contains("SECRET"),
            "{text}"
        );
    }
}
