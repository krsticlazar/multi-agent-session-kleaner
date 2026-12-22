use std::path::{Path, PathBuf};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedFile {
    pub path: PathBuf,
    pub size: u64,
}

/// Data that stays on disk and is shown to the user, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub path: PathBuf,
    /// `None` if it could not be measured completely.
    pub size: Option<u64>,
    pub reason: &'static str,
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
    /// What the inventory could not see.
    pub notes: Vec<&'static str>,
}

/// A session or a subagent. `SubagentLink` tells them apart.
#[derive(Debug, Clone)]
pub struct Session {
    #[allow(dead_code)] // For the planner.
    pub provider: Provider,
    /// For a Claude subagent, this is `<session id>/<agentId>`.
    pub id: String,
    pub name: Option<String>,
    pub cwd: Option<PathBuf>,
    pub archived: bool,
    pub forked_from: Option<String>,
    /// Empty if only Codex's database knows the session.
    pub files: Vec<OwnedFile>,
    /// Owned folders, each after its parent. They may go only once they are empty.
    pub folders: Vec<PathBuf>,
    pub kept: Vec<Kept>,
    /// Why nothing may be done with this session. Empty means that no obstacle was found.
    pub blocked: Vec<&'static str>,
    pub state: RunState,
}

impl Session {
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
    pub folder_missing: bool,
    /// Active and archived sessions, and subagents.
    pub sessions: Vec<Session>,
}

impl Project {
    pub fn size(&self) -> u64 {
        self.sessions.iter().map(Session::size).sum()
    }
}
