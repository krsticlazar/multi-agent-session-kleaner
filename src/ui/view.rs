//! What the screen shows, worked out from one inventory. Nothing here draws or reads a file.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    claude::folder_name,
    inventory::{ProviderData, key},
    model::{Kept, Memory, Project, Provider, RootKind, RunState, Session},
    plan::{Graph, Role},
};

/// One session or subagent, by its place in the inventory.
pub struct Node {
    pub project: usize,
    pub session: usize,
    pub subagent: bool,
    /// Subagents listed below this one.
    pub children: Vec<usize>,
    /// IDs of everything that is deleted with this session: subagents and side chats.
    pub goes_with: Vec<String>,
    /// Its own files and those of the subagents below it.
    pub size: u64,
    /// The newest activity of it and of `goes_with`. `None` if any of them is unknown.
    newest: Option<SystemTime>,
}

/// An inventory, arranged as a tree.
pub struct Loaded {
    pub data: ProviderData,
    pub nodes: Vec<Node>,
    /// The sessions at the top of each project, newest first.
    pub roots: Vec<Vec<usize>>,
    by_id: HashMap<String, usize>,
}

impl Loaded {
    pub fn new(data: ProviderData) -> Self {
        let graph = Graph::new(&data);
        let mut nodes = Vec::new();
        let mut by_id = HashMap::new();
        for (project, found) in data.projects.iter().enumerate() {
            for (session, s) in found.sessions.iter().enumerate() {
                by_id.entry(s.id.clone()).or_insert(nodes.len());
                let mut goes_with: Vec<String> = Vec::new();
                let mut seen = HashSet::from([s.id.as_str()]);
                let mut at = 0;
                let mut next = Some(s.id.as_str());
                while let Some(id) = next {
                    for (child, _) in graph.children_of(id) {
                        if seen.insert(child) {
                            goes_with.push(child.to_owned());
                        }
                    }
                    next = goes_with.get(at).map(String::as_str);
                    at += 1;
                }
                nodes.push(Node {
                    project,
                    session,
                    subagent: graph.is_subagent(&s.id),
                    children: Vec::new(),
                    goes_with,
                    size: s.size(),
                    newest: None,
                });
            }
        }
        let mut nested = vec![false; nodes.len()];
        for parent in 0..nodes.len() {
            let id = &data.projects[nodes[parent].project].sessions[nodes[parent].session].id;
            for (child, role) in graph.children_of(id) {
                // A subagent of another project's session is listed in its own project.
                if let Some(&child) = by_id.get(child)
                    && role == Role::Subagent
                    && nodes[child].project == nodes[parent].project
                    && !nested[child]
                    && child != parent
                {
                    nested[child] = true;
                    nodes[parent].children.push(child);
                }
            }
        }
        drop(graph);
        for at in 0..nodes.len() {
            let activity =
                |node: &Node| data.projects[node.project].sessions[node.session].last_activity();
            let others = nodes[at].goes_with.iter();
            let others = others.map(|id| activity(&nodes[*by_id.get(id)?]));
            let all: Option<Vec<_>> = others.chain([activity(&nodes[at])]).collect();
            nodes[at].newest = all.and_then(|times| times.into_iter().max());
        }
        let mut loaded = Self {
            roots: vec![Vec::new(); data.projects.len()],
            data,
            nodes,
            by_id,
        };
        // Sessions that are nested only in each other are listed at the top.
        let mut reached = vec![false; loaded.nodes.len()];
        for pass in [false, true] {
            for node in 0..loaded.nodes.len() {
                if !reached[node] && (pass || !nested[node]) {
                    loaded.measure(node, &mut reached);
                    loaded.roots[loaded.nodes[node].project].push(node);
                }
            }
        }
        let mut roots = std::mem::take(&mut loaded.roots);
        for list in &mut roots {
            list.sort_by_key(|&n| Reverse(loaded.session(n).last_activity()));
        }
        loaded.roots = roots;
        loaded
    }

    /// Adds up sizes, and cuts the links that would close a loop.
    fn measure(&mut self, node: usize, reached: &mut [bool]) {
        reached[node] = true;
        let children = std::mem::take(&mut self.nodes[node].children);
        for child in children {
            if !reached[child] {
                self.measure(child, reached);
                self.nodes[node].size += self.nodes[child].size;
                self.nodes[node].children.push(child);
            }
        }
    }

    pub fn session(&self, node: usize) -> &Session {
        let node = &self.nodes[node];
        &self.data.projects[node.project].sessions[node.session]
    }

    pub fn node(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).copied()
    }

    /// The ID's session can be selected: it is listed and is not a subagent.
    fn selectable(&self, id: &str) -> bool {
        self.node(id).is_some_and(|n| !self.nodes[n].subagent)
    }

    /// The memory in the data folder of a project without sessions.
    fn memory(&self, project: &Project) -> Option<&Memory> {
        let name = folder_name(project.path.as_deref()?);
        let of = |memory: &&Memory| {
            let folder = memory.path.parent().and_then(Path::file_name);
            folder.is_some_and(|folder| folder.eq_ignore_ascii_case(&name))
        };
        self.data.memories.iter().find(of)
    }

    pub fn memory_size(&self, project: &Project) -> u64 {
        let files = self.memory(project).map(|memory| memory.files.iter());
        files.into_iter().flatten().map(|file| file.size).sum()
    }

    pub fn home(&self) -> Option<&crate::model::Root> {
        let kind = match self.data.provider {
            Provider::Claude => RootKind::ClaudeHome,
            Provider::Codex => RootKind::CodexHome,
        };
        self.data.roots.iter().find(|root| root.kind == kind)
    }
}

/// The same for every spelling of a project's path; empty for the unknown project.
pub fn project_key(project: &Project) -> String {
    project.path.as_deref().map(key).unwrap_or_default()
}

/// The newest known time of its sessions.
fn last_activity(project: &Project) -> Option<SystemTime> {
    let times = project.sessions.iter().filter_map(Session::last_activity);
    times.max()
}

pub fn project_name(project: &Project) -> String {
    match &project.path {
        Some(path) => one_line(
            &path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy(),
        ),
        None => "Unknown project".into(),
    }
}

/// Names and paths come from provider files and can hold anything.
pub fn one_line(text: &str) -> String {
    let mut chars = text.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut short: String = chars.by_ref().take(200).collect();
    if chars.next().is_some() {
        short.push('…');
    }
    short
}

pub fn path_text(path: &Path) -> String {
    path.to_string_lossy().replace(char::is_control, "\u{fffd}")
}

pub const UNNAMED: &str = "Unnamed session";

pub fn session_name(session: &Session) -> String {
    let name = session.name.as_deref().map(one_line);
    name.filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| UNNAMED.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    All,
    Open,
    Closed,
    Unclear,
    Archived,
    Blocked,
    /// About the session's project.
    FolderMissing,
    /// Lists `ProviderData::without_sessions` instead of sessions.
    NoSessions,
}

impl Status {
    pub const CHOICES: [(Status, &str); 8] = [
        (Status::All, "Any status"),
        (Status::Open, "Open"),
        (Status::Closed, "Closed"),
        (Status::Unclear, "Open state unknown"),
        (Status::Archived, "Archived"),
        (Status::Blocked, "Blocked"),
        (Status::FolderMissing, "Folder is missing"),
        (Status::NoSessions, "No sessions left"),
    ];

    fn matches(self, session: &Session, project: &Project) -> bool {
        match self {
            Status::All => true,
            Status::Open => session.state == RunState::Alive,
            Status::Closed => session.state == RunState::Dead,
            Status::Unclear => session.state == RunState::Unknown,
            Status::Archived => session.archived,
            Status::Blocked => !session.blocked.is_empty(),
            Status::FolderMissing => project.folder_missing == Some(true),
            Status::NoSessions => false,
        }
    }
}

pub const SIZE_CHOICES: [(u64, &str); 5] = [
    (0, "Any size"),
    (1 << 20, "1 MB or more"),
    (10 << 20, "10 MB or more"),
    (100 << 20, "100 MB or more"),
    (1 << 30, "1 GB or more"),
];

/// In days.
pub const AGE_CHOICES: [(u64, &str); 4] = [
    (0, "Any age"),
    (30, "Older than 30 days"),
    (90, "Older than 90 days"),
    (180, "Older than 180 days"),
];

#[derive(Default, PartialEq, Clone)]
pub struct Filter {
    pub text: String,
    /// A `project_key` and the `project_name`, which is shown also when the project is gone.
    pub project: Option<(String, String)>,
    pub status: Status,
    pub min_size: u64,
    /// In days since the newest activity of the session and all that is deleted with it.
    pub min_age: u64,
}

impl Filter {
    pub fn is_on(&self) -> bool {
        *self != Filter::default()
    }

    /// How many are on, without the text.
    pub fn count(&self) -> usize {
        usize::from(self.project.is_some())
            + usize::from(self.status != Status::All)
            + usize::from(self.min_size > 0)
            + usize::from(self.min_age > 0)
    }
}

/// The order of the projects and of the sessions at the top of each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sort {
    /// The order of `Loaded`: projects by path, sessions newest first.
    #[default]
    Path,
    Largest,
    Smallest,
    Newest,
    Oldest,
}

impl Sort {
    pub const CHOICES: [(Sort, &str); 5] = [
        (Sort::Path, "Project path"),
        (Sort::Largest, "Largest"),
        (Sort::Smallest, "Smallest"),
        (Sort::Newest, "Newest"),
        (Sort::Oldest, "Oldest"),
    ];

    /// Equal items keep their order, and unknown dates are last both ways.
    fn apply(
        self,
        items: &mut [usize],
        size: impl Fn(usize) -> u64,
        date: impl Fn(usize) -> Option<SystemTime>,
    ) {
        match self {
            Sort::Path => {}
            Sort::Largest => items.sort_by_cached_key(|&i| Reverse(size(i))),
            Sort::Smallest => items.sort_by_cached_key(|&i| size(i)),
            Sort::Newest => items.sort_by_cached_key(|&i| Reverse(date(i))),
            Sort::Oldest => items.sort_by_cached_key(|&i| {
                let date = date(i);
                (date.is_none(), date)
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Project {
        project: usize,
        /// The sessions that the filter matches and that can be selected.
        matching: Vec<String>,
        shown: usize,
        open: bool,
    },
    Session {
        node: usize,
        depth: usize,
        open: bool,
        has_children: bool,
    },
    /// By its place in `ProviderData::without_sessions`.
    NoSessions(usize),
}

/// What the user did on one provider's tab. It never mixes with the other provider.
#[derive(Default)]
pub struct Tab {
    /// Session IDs, never subagents. The confirmation step passes these to the planner.
    pub selected: BTreeSet<String>,
    /// Expanded projects (`project_key`, with a prefix) and sessions (ID).
    pub open: HashSet<String>,
    pub filter: Filter,
    pub sort: Sort,
    pub rows: Vec<Row>,
    /// Every session that the filter matches and that can be selected, also in closed projects.
    pub matching: Vec<String>,
    /// Selected sessions that the filter hides.
    pub hidden: usize,
}

pub fn open_key(project: &Project) -> String {
    format!("project:{}", project_key(project))
}

impl Tab {
    /// Call after the inventory, the filter, the order, the selection or `open` changed.
    pub fn arrange(&mut self, loaded: &Loaded) {
        self.rows.clear();
        self.matching.clear();
        let text = self.filter.text.trim().to_lowercase();
        if self.filter.status == Status::NoSessions {
            let projects = &loaded.data.without_sessions;
            let mut found: Vec<usize> = (0..projects.len()).collect();
            found.retain(|&p| {
                let path = projects[p]
                    .path
                    .as_deref()
                    .map(path_text)
                    .unwrap_or_default();
                let chosen = self.filter.project.as_ref();
                chosen.is_none_or(|(key, _)| *key == project_key(&projects[p]))
                    && path.to_lowercase().contains(&text)
                    && loaded.memory_size(&projects[p]) >= self.filter.min_size
                    // Its age is not known.
                    && self.filter.min_age == 0
            });
            let size = |p: usize| loaded.memory_size(&projects[p]);
            self.sort.apply(&mut found, size, |_| None);
            self.rows.extend(found.into_iter().map(Row::NoSessions));
            self.hidden = self.selected.len();
            return;
        }
        // With a search or a filter, every match is shown without expanding anything.
        let forced = !text.is_empty()
            || self.filter.status != Status::All
            || self.filter.min_size > 0
            || self.filter.min_age > 0;
        let age = Duration::from_secs(self.filter.min_age * 86_400);
        let before = (self.filter.min_age > 0).then(|| SystemTime::now() - age);
        let mut shown = HashSet::new();
        let projects = &loaded.data.projects;
        let mut order: Vec<usize> = (0..projects.len()).collect();
        self.sort.apply(
            &mut order,
            |p| projects[p].size(),
            |p| last_activity(&projects[p]),
        );
        for p in order {
            let project = &projects[p];
            let key = project_key(project);
            if self.filter.project.as_ref().is_some_and(|p| p.0 != key) {
                continue;
            }
            let path = project
                .path
                .as_deref()
                .map_or("unknown project".into(), |path| {
                    path_text(path).to_lowercase()
                });
            let mut rows = Vec::new();
            let mut matching = Vec::new();
            let mut count = 0;
            let mut search = Search {
                loaded,
                filter: &self.filter,
                text: &text,
                before,
                in_path: !text.is_empty() && path.contains(&text),
                open: &self.open,
                forced,
                matching: &mut matching,
                shown: &mut shown,
            };
            let mut roots = loaded.roots[p].clone();
            self.sort.apply(
                &mut roots,
                |n| loaded.nodes[n].size,
                |n| loaded.session(n).last_activity(),
            );
            for root in roots {
                if search.add(root, 1, &mut rows) {
                    count += 1;
                }
            }
            if count == 0 {
                continue;
            }
            let open = forced || self.open.contains(&open_key(project));
            self.matching.extend(matching.iter().cloned());
            self.rows.push(Row::Project {
                project: p,
                matching,
                shown: count,
                open,
            });
            if open {
                self.rows.append(&mut rows);
            }
        }
        self.hidden = self
            .selected
            .iter()
            .filter(|id| !shown.contains(id.as_str()))
            .count();
    }

    /// After a new inventory: what is no longer listed is no longer selected.
    pub fn keep_listed(&mut self, loaded: &Loaded) {
        self.selected.retain(|id| loaded.selectable(id));
        self.arrange(loaded);
    }

    /// Selects all of `ids`, or none of them if all are selected already.
    pub fn toggle(&mut self, ids: &[String]) {
        if ids.iter().all(|id| self.selected.contains(id)) {
            for id in ids {
                self.selected.remove(id);
            }
        } else {
            self.selected.extend(ids.iter().cloned());
        }
    }

    /// The number of projects that the selected sessions are in.
    pub fn selected_projects(&self, loaded: &Loaded) -> usize {
        let nodes = self.selected.iter().filter_map(|id| loaded.node(id));
        let projects: HashSet<_> = nodes.map(|n| loaded.nodes[n].project).collect();
        projects.len()
    }

    /// The number of sessions and subagents that go with the selected ones, and the size of all.
    pub fn selected_size(&self, loaded: &Loaded) -> (usize, u64) {
        let mut all: HashSet<&str> = self.selected.iter().map(String::as_str).collect();
        let selected = all.len();
        for id in &self.selected {
            if let Some(n) = loaded.node(id) {
                all.extend(loaded.nodes[n].goes_with.iter().map(String::as_str));
            }
        }
        let sessions = loaded.data.projects.iter().flat_map(|p| &p.sessions);
        let size = sessions
            .filter(|s| all.contains(s.id.as_str()))
            .map(Session::size)
            .sum();
        (all.len() - selected, size)
    }
}

struct Search<'a> {
    loaded: &'a Loaded,
    filter: &'a Filter,
    text: &'a str,
    /// Only what is older than this, if the age matters.
    before: Option<SystemTime>,
    in_path: bool,
    open: &'a HashSet<String>,
    forced: bool,
    matching: &'a mut Vec<String>,
    shown: &'a mut HashSet<String>,
}

impl Search<'_> {
    /// Adds the node if it or a subagent below it matches.
    fn add(&mut self, n: usize, depth: usize, rows: &mut Vec<Row>) -> bool {
        let node = &self.loaded.nodes[n];
        let session = self.loaded.session(n);
        // An old subagent does not make its newer session old, so nothing below is shown either.
        if let Some(before) = self.before
            && node.newest.is_none_or(|time| time >= before)
        {
            return false;
        }
        let project = &self.loaded.data.projects[node.project];
        let found = self.filter.status.matches(session, project)
            && node.size >= self.filter.min_size
            && (self.text.is_empty()
                || self.in_path
                || session.id.to_lowercase().contains(self.text)
                || session_name(session).to_lowercase().contains(self.text));
        let mut below = Vec::new();
        let mut any_below = false;
        for &child in &node.children {
            any_below |= self.add(child, depth + 1, &mut below);
        }
        if !found && !any_below {
            return false;
        }
        if found && !node.subagent {
            self.matching.push(session.id.clone());
        }
        self.shown.insert(session.id.clone());
        let open = self.forced || self.open.contains(&session.id);
        rows.push(Row::Session {
            node: n,
            depth,
            open,
            has_children: any_below,
        });
        if open {
            rows.append(&mut below);
        }
        true
    }
}

pub fn size_text(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1023.95 || unit == "GB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    unreachable!()
}

pub fn count_text(count: usize, what: &str) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("{count} {what}{s}")
}

/// `YYYY-MM-DD HH:MM`, in UTC.
pub fn date_text(time: Option<SystemTime>) -> String {
    let Some(secs) = time.and_then(|t| t.duration_since(UNIX_EPOCH).ok()) else {
        return "unknown".into();
    };
    let secs = secs.as_secs();
    let (days, rest) = ((secs / 86_400) as i64, secs % 86_400);
    // Days to a calendar date, after Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60
    )
}

pub fn state_text(session: &Session) -> &'static str {
    match session.state {
        _ if !session.blocked.is_empty() => "Blocked",
        RunState::Alive => "Open",
        RunState::Dead => "Closed",
        RunState::Unknown => "State unknown",
    }
}

/// The title of the section with the reasons.
pub const BLOCKED: &str = "Why it is blocked";

/// What the details view is about.
#[derive(Debug, Clone, PartialEq)]
pub enum Chosen {
    /// A `project_key`.
    Project(String),
    /// A session ID.
    Session(String),
}

/// The details view as text. It holds nothing from a conversation but the session name.
#[derive(Default)]
pub struct Details {
    pub title: String,
    pub properties: Vec<(&'static str, String)>,
    /// Values that have a copy button.
    pub copies: Vec<(&'static str, String)>,
    pub sections: Vec<(&'static str, Vec<String>)>,
}

/// Which kind of data a file of a session is.
fn category(loaded: &Loaded, path: &Path) -> &'static str {
    for root in &loaded.data.roots {
        let Some(relative) = root.ready().and_then(|r| path.strip_prefix(r).ok()) else {
            continue;
        };
        let names: Vec<_> = relative.iter().filter_map(|n| n.to_str()).collect();
        return match (root.kind, names.as_slice()) {
            (RootKind::ClaudeTemp, _) => "Temporary files",
            (RootKind::CodexHome, ["sessions", ..]) => "Transcripts",
            (RootKind::CodexHome, ["archived_sessions", ..]) => "Archived transcripts",
            (RootKind::ClaudeHome, ["projects", _, _]) => "Transcripts",
            (RootKind::ClaudeHome, ["projects", _, _, "subagents", ..]) => "Subagent transcripts",
            (RootKind::ClaudeHome, ["projects", ..]) => "Other session files",
            (RootKind::ClaudeHome, ["file-history", ..]) => "File edit history",
            (RootKind::ClaudeHome, ["tasks", ..]) => "Task lists",
            (RootKind::ClaudeHome, ["debug", ..]) => "Debug logs",
            (RootKind::ClaudeHome, ["session-env", ..]) => "Session environment",
            _ => "Other files",
        };
    }
    "Other files"
}

/// Categories, files, folders and kept data of the given sessions.
fn data_sections(loaded: &Loaded, sessions: &[&Session], details: &mut Details) {
    let mut categories = BTreeMap::<&str, (usize, u64)>::new();
    let mut files = Vec::new();
    let mut folders = Vec::new();
    let mut kept = Vec::new();
    for session in sessions {
        for file in &session.files {
            let found = categories.entry(category(loaded, &file.path)).or_default();
            found.0 += 1;
            found.1 += file.size;
            files.push(path_text(&file.path));
        }
        folders.extend(session.folders.iter().map(|f| path_text(f)));
        kept.extend(session.kept.iter().map(kept_text));
    }
    let mut lines: Vec<String> = categories
        .into_iter()
        .map(|(name, (count, size))| {
            format!("{name}: {}, {}", count_text(count, "file"), size_text(size))
        })
        .collect();
    let in_database = sessions
        .iter()
        .any(|s| loaded.data.codex_state.threads.iter().any(|t| t.id == s.id));
    if in_database {
        lines.push("Codex database entries (size not measured)".into());
    }
    for (title, lines) in [
        ("Data categories", lines),
        ("Files", files),
        ("Folders", folders),
        ("Kept (not deleted with a session)", kept),
    ] {
        if !lines.is_empty() {
            details.sections.push((title, lines));
        }
    }
}

pub fn kept_text(kept: &Kept) -> String {
    let size = kept.size.map_or("size unknown".into(), size_text);
    format!("{} ({size}): {}", path_text(&kept.path), kept.reason)
}

pub fn details(loaded: &Loaded, chosen: &Chosen) -> Option<Details> {
    match chosen {
        Chosen::Project(key) => {
            let data = &loaded.data;
            let mut projects = data.projects.iter().chain(&data.without_sessions);
            let project = projects.find(|p| project_key(p) == *key)?;
            Some(project_details(loaded, project))
        }
        Chosen::Session(id) => Some(session_details(loaded, loaded.node(id)?)),
    }
}

fn project_details(loaded: &Loaded, project: &Project) -> Details {
    let sessions: Vec<&Session> = project.sessions.iter().collect();
    let own = |n: &&Node| std::ptr::eq(&loaded.data.projects[n.project], project) && n.subagent;
    let subagents = loaded.nodes.iter().filter(own).count();
    let mut details = Details {
        title: project_name(project),
        ..Details::default()
    };
    match &project.path {
        Some(path) => details.copies.push(("Project path", path_text(path))),
        None => details.properties.push(("Project path", "unknown".into())),
    }
    let folder = match project.folder_missing {
        Some(true) => Some("missing from disk"),
        Some(false) => None,
        None => Some("not checked, because its drive is not ready or not on this computer"),
    };
    if let Some(folder) = folder {
        details.properties.push(("Project folder", folder.into()));
    }
    details.properties.extend([
        ("Sessions", (sessions.len() - subagents).to_string()),
        ("Subagents", subagents.to_string()),
        ("Size (file lengths)", size_text(project.size())),
        ("Last activity (UTC)", date_text(last_activity(project))),
    ]);
    data_sections(loaded, &sessions, &mut details);

    // Claude Code keeps a project's memory next to its transcripts.
    let beside: HashSet<PathBuf> = sessions
        .iter()
        .flat_map(|s| &s.files)
        .filter_map(|f| Some(f.path.parent()?.to_path_buf()))
        .collect();
    let memory: Vec<String> = loaded
        .data
        .memories
        .iter()
        .filter(|m| {
            m.path.parent().is_some_and(|p| beside.contains(p))
                || sessions.is_empty()
                    && loaded.memory(project).is_some_and(|own| own.path == m.path)
        })
        .map(|m| {
            let size = m.files.iter().map(|f| f.size).sum();
            format!(
                "{}: {}, {}",
                path_text(&m.path),
                count_text(m.files.len(), "file"),
                size_text(size)
            )
        })
        .collect();
    if !memory.is_empty() {
        details.sections.push(("Project memory (shared)", memory));
    }
    details
}

fn session_details(loaded: &Loaded, n: usize) -> Details {
    let node = &loaded.nodes[n];
    let session = loaded.session(n);
    let project = &loaded.data.projects[node.project];
    let mut details = Details {
        title: session_name(session),
        ..Details::default()
    };
    details.copies.push(("ID", one_line(&session.id)));
    match &project.path {
        Some(path) => details.copies.push(("Project path", path_text(path))),
        None => details.properties.push(("Project path", "unknown".into())),
    }
    let kind = if node.subagent { "Subagent" } else { "Session" };
    let mut status = state_text(session).to_owned();
    if session.archived {
        status.push_str(", archived");
    }
    details.properties.extend([
        ("Kind", kind.into()),
        ("Status", status),
        (
            "Created (UTC)",
            session.created.clone().unwrap_or("unknown".into()),
        ),
        ("Last activity (UTC)", date_text(session.last_activity())),
        ("Size (file lengths)", size_text(session.size())),
        ("With subagents", size_text(node.size)),
    ]);
    if !session.blocked.is_empty() {
        details.sections.push((BLOCKED, session.blocked.clone()));
    }

    let named = |id: &str| match loaded.node(id) {
        Some(n) => format!("{} ({})", session_name(loaded.session(n)), one_line(id)),
        None => format!("{} (not listed)", one_line(id)),
    };
    let data = &loaded.data;
    let mut relations = Vec::new();
    let links = data.links.iter().chain(&data.codex_state.links);
    let parents: BTreeSet<&str> = links
        .filter(|l| l.child_id == session.id)
        .map(|l| l.parent_id.as_str())
        .collect();
    relations.extend(
        parents
            .iter()
            .map(|id| format!("Subagent of {}", named(id))),
    );
    if let Some(source) = &session.forked_from {
        let kind = if data.side_chats.contains(&session.id) {
            "Side chat of"
        } else {
            "Fork of"
        };
        relations.push(format!("{kind} {}", named(source)));
    }
    for other in data.projects.iter().flat_map(|p| &p.sessions) {
        if other.forked_from.as_ref() == Some(&session.id) && !node.goes_with.contains(&other.id) {
            relations.push(format!("Source of fork {}", named(&other.id)));
        }
    }
    relations.extend(
        node.goes_with
            .iter()
            .map(|id| format!("Deleted with it: {}", named(id))),
    );
    if !relations.is_empty() {
        details.sections.push(("Relationships", relations));
    }
    // Also what is deleted with it.
    let mut with = vec![session];
    let others = node.goes_with.iter().filter_map(|id| loaded.node(id));
    with.extend(others.map(|n| loaded.session(n)));
    data_sections(loaded, &with, &mut details);
    details
}
