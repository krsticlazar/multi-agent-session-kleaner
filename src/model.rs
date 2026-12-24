use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    ClaudeHome,
    /// Holds `<hash>/<session id>/` folders, outside the Claude home.
    ClaudeTemp,
    CodexHome,
    /// A folder with Codex databases. There can be two: `log_dir` moves the logs database.
    CodexSqlite,
}

/// What decided a root's location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Environment,
    ProviderSettings,
    /// Nothing was configured, so the provider's documented default applies.
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootState {
    Ready(PathBuf),
    Missing(PathBuf),
    /// Something is there, but it is not a folder that can be listed.
    Unreadable(PathBuf),
    /// The location itself could not be determined, for the given reason.
    Unknown(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    pub kind: RootKind,
    pub origin: Origin,
    pub state: RootState,
}

impl Root {
    /// The folder, only if it can be read.
    pub fn ready(&self) -> Option<&Path> {
        match &self.state {
            RootState::Ready(path) => Some(path),
            _ => None,
        }
    }
}

/// The folder of the first root of this kind that can be read.
pub fn ready_root(roots: &[Root], kind: RootKind) -> Option<&Path> {
    let mut roots = roots.iter().filter(|root| root.kind == kind);
    roots.find_map(Root::ready)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedFile {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// Data that stays on disk and is shown to the user, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub path: PathBuf,
    /// `None` if it could not be measured completely.
    pub size: Option<u64>,
    pub reason: &'static str,
}

/// The contents of a project's `memory` folder, which only a purge may delete.
#[derive(Debug, Clone)]
pub struct Memory {
    pub path: PathBuf,
    pub files: Vec<OwnedFile>,
    /// Each after its parent, the memory folder first.
    pub folders: Vec<PathBuf>,
    /// False if something in it is a link or cannot be read.
    pub complete: bool,
}

/// Whether a provider program has the session open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Alive,
    /// Proven to be closed.
    Dead,
    Unknown,
}

/// Everything read from one provider's storage.
#[derive(Debug, Clone, Default)]
pub struct Inventory {
    /// Sessions and subagents.
    pub sessions: Vec<Session>,
    pub links: Vec<SubagentLink>,
    /// Data that belongs to no listed session.
    pub unassigned: Vec<Kept>,
    pub memories: Vec<Memory>,
    /// What the inventory could not see.
    pub notes: Vec<&'static str>,
    /// Why nothing may be deleted, with or without a session.
    pub blocked: Vec<String>,
}

/// A session or a subagent. `SubagentLink` tells them apart.
#[derive(Debug, Clone)]
pub struct Session {
    /// For a Claude subagent, this is `<session id>/<agentId>`.
    pub id: String,
    pub name: Option<String>,
    pub cwd: Option<PathBuf>,
    /// `YYYY-MM-DD HH:MM` in UTC, from the first record that has a time. Only to show.
    pub created: Option<String>,
    pub archived: bool,
    pub forked_from: Option<String>,
    /// Empty if only Codex's database knows the session.
    pub files: Vec<OwnedFile>,
    /// Owned folders, each after its parent. They may go only once they are empty.
    pub folders: Vec<PathBuf>,
    pub kept: Vec<Kept>,
    /// Why nothing may be done with this session. Empty means that no obstacle was found.
    pub blocked: Vec<String>,
    pub state: RunState,
}

impl Session {
    pub fn new(id: String) -> Self {
        Session {
            id,
            name: None,
            cwd: None,
            created: None,
            archived: false,
            forked_from: None,
            files: Vec::new(),
            folders: Vec::new(),
            kept: Vec::new(),
            blocked: Vec::new(),
            state: RunState::Unknown,
        }
    }
    /// The newest owned file time, if all are known.
    pub fn last_activity(&self) -> Option<SystemTime> {
        let mut latest = None;
        for file in &self.files {
            latest = latest.max(Some(file.modified?));
        }
        latest
    }

    pub fn check_file_times(&mut self) {
        if !self.files.is_empty() && self.last_activity().is_none() {
            self.blocked
                .push("the modified time of one of its files cannot be read".into());
        }
    }

    /// An estimate: file lengths, not space on disk.
    pub fn size(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }
}

/// Kept apart from `Session`, so links from transcripts and from Codex's state can be compared.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SubagentLink {
    pub parent_id: String,
    pub child_id: String,
}

#[derive(Debug, Clone)]
pub struct Project {
    /// `None` groups the sessions whose project is unknown.
    pub path: Option<PathBuf>,
    /// `None` if its drive is not ready or not on this computer, because then it is not checked.
    pub folder_missing: Option<bool>,
    /// Active and archived sessions, and subagents.
    pub sessions: Vec<Session>,
}

impl Project {
    pub fn size(&self) -> u64 {
        self.sessions.iter().map(Session::size).sum()
    }
}

/// The start of a record's `2026-12-13T12:00:00.000Z`, or `None` for any other form.
pub fn record_time(text: &str) -> Option<String> {
    let time = text.get(..16)?;
    let form = time.bytes().enumerate().all(|(i, byte)| match i {
        4 | 7 => byte == b'-',
        10 => byte == b'T',
        13 => byte == b':',
        _ => byte.is_ascii_digit(),
    });
    (form && text.ends_with('Z')).then(|| time.replace('T', " "))
}

/// A lowercase UUID as both providers write it.
pub fn is_session_id(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(i, byte)| match i {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}
