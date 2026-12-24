use crate::{
    inventory::key,
    model::{
        Inventory, Kept, Origin, OwnedFile, Root, RootKind, RootState, Session, SubagentLink,
        is_session_id, ready_root, record_time,
    },
    store::{self, Env, Memo},
};
use rusqlite::{Connection, OpenFlags, Transaction, params_from_iter, types::ValueRef};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

/// The Codex home first, then every folder that can hold its databases.
// shortcut: reads only `config.toml` in the home; read the other layers (profiles, managed and
// project config) if Codex users report databases in a folder that is not listed.
pub fn roots(env: Env) -> Vec<Root> {
    let home = store::home_root(env, RootKind::CodexHome, "CODEX_HOME", ".codex");
    let mut roots = Vec::new();
    if let Some(folder) = home.ready() {
        match store::read_settings(folder, "config.toml") {
            Ok(config) => {
                let config = config.unwrap_or_default();
                let configured = |key| match string_setting(&config, key) {
                    Ok(None) => None,
                    Ok(Some(value)) => Some(settings_root(env, folder, &value)),
                    Err(reason) => Some(store::unknown(
                        RootKind::CodexSqlite,
                        Origin::ProviderSettings,
                        reason,
                    )),
                };
                roots.push(
                    configured("sqlite_home")
                        .or_else(|| environment_root(env))
                        .unwrap_or_else(|| {
                            store::root(RootKind::CodexSqlite, Origin::Default, folder.into())
                        }),
                );
                // With `log_dir` set, Codex keeps the logs database there.
                roots.extend(configured("log_dir"));
            }
            Err(_) => roots.push(store::unknown(
                RootKind::CodexSqlite,
                Origin::ProviderSettings,
                "config.toml cannot be read",
            )),
        }
    } else {
        // Without a readable home its settings are unknown, and they would win.
        roots.push(store::unknown(
            RootKind::CodexSqlite,
            Origin::ProviderSettings,
            "the Codex home cannot be read",
        ));
    }
    roots.insert(0, home);
    roots
}

fn environment_root(env: Env) -> Option<Root> {
    let value = store::var(env, "CODEX_SQLITE_HOME")?;
    // Codex trims this variable.
    let path = match value.to_str().map(str::trim) {
        Some("") => return None,
        Some(text) => expand_home(env, text),
        None => value,
    };
    Some(store::root(
        RootKind::CodexSqlite,
        Origin::Environment,
        path,
    ))
}

/// Codex resolves relative paths in `config.toml` against the folder of that file.
fn settings_root(env: Env, home: &Path, value: &str) -> Root {
    store::root(
        RootKind::CodexSqlite,
        Origin::ProviderSettings,
        home.join(expand_home(env, value)),
    )
}

fn expand_home(env: Env, text: &str) -> PathBuf {
    if let Some(rest) = text.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with(['/', '\\']))
        && let Some(profile) = store::user_profile(env)
    {
        return profile.join(rest.trim_start_matches(['/', '\\']));
    }
    text.into()
}

/// Reads one top-level string from TOML without a parser. Anything that is not plainly
/// `key = "value"` before the first table is an error, never a guess.
fn string_setting(config: &str, key: &str) -> Result<Option<String>, &'static str> {
    const UNCLEAR: &str = "config.toml sets this folder in a form MASKL does not understand";
    let mut found = None;
    let mut top_level = true;
    for line in config.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        // Not a setting, and the name of a project folder can contain the key.
        if line.starts_with('[') {
            top_level = false;
            continue;
        }
        // Part of a longer word, as `log_dir` in the path `D:\blog_dir`, is not the key.
        let longer = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if line
            .match_indices(key)
            .any(|(at, _)| !line[..at].ends_with(longer))
        {
            if found.is_some() || !top_level {
                return Err(UNCLEAR);
            }
            let value = line
                .strip_prefix(key)
                .and_then(|rest| rest.trim_start().strip_prefix('='))
                .and_then(|value| string_value(value.trim_start()));
            found = Some(value.ok_or(UNCLEAR)?);
        }
        // After a multi-line string, a matching line may mean something else.
        if line.contains("\"\"\"") || line.contains("'''") {
            top_level = false;
        }
    }
    Ok(found)
}

/// A complete one-line TOML string, optionally followed by a comment.
fn string_value(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let quote = chars.next().filter(|c| matches!(c, '"' | '\''))?;
    let mut value = String::new();
    loop {
        match chars.next()? {
            c if c == quote => break,
            '\\' if quote == '"' => {
                value.push(chars.next().filter(|c| matches!(c, '\\' | '"'))?);
            }
            c => value.push(c),
        }
    }
    let rest = chars.as_str().trim_start();
    (rest.is_empty() || rest.starts_with('#')).then_some(value)
}

/// One row of Codex's own list. It can name a session whose rollout file is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub id: String,
    /// Keeps the `.jsonl` name after Codex compresses the file.
    pub rollout_path: PathBuf,
    pub cwd: PathBuf,
    pub archived: bool,
    /// The session that this side chat is attached to.
    pub attached_to: Option<String>,
}

/// What Codex's databases say, kept apart from the rollout files so the two can be compared.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct State {
    pub threads: Vec<Thread>,
    pub links: Vec<SubagentLink>,
}

#[derive(Debug, Default)]
pub struct Found {
    /// Read from the rollout files, plus the sessions that only the databases know. Every note
    /// also blocks every session.
    pub inventory: Inventory,
    /// Side chats that must be deleted before the session in their `forked_from`.
    pub side_chats: Vec<String>,
    pub state: State,
    /// The first state database that cannot be read, and what the error says.
    unreadable: Option<String>,
}

/// Lists the sessions below the given `roots`.
pub fn inventory(roots: &[Root], headers: &mut Memo<Header>) -> Found {
    let mut found = Found::default();
    match ready_root(roots, RootKind::CodexHome) {
        Some(home) => read_rollouts(home, &mut found, headers),
        None => found
            .inventory
            .notes
            .push("the Codex home is missing or cannot be read"),
    }
    read_databases(roots, &mut found);
    add_without_files(&mut found);

    let inventory = &mut found.inventory;
    for session in &mut inventory.sessions {
        // Whatever was not seen can be a subagent, a fork or a side chat of any session.
        session.check_file_times();
        session
            .blocked
            .extend(inventory.notes.iter().map(|reason| (*reason).into()));
    }
    found
}

/// Lists the sessions whose rollout file is gone. Codex can still delete their rows.
fn add_without_files(found: &mut Found) {
    let inventory = &mut found.inventory;
    let mut known: HashSet<_> = inventory.sessions.iter().map(|s| s.id.clone()).collect();
    for thread in &found.state.threads {
        if !is_session_id(&thread.id) {
            inventory
                .notes
                .push("the Codex state database has a session with an unknown kind of ID");
            continue;
        }
        if !known.insert(thread.id.clone()) {
            continue;
        }
        let mut session = Session::new(thread.id.clone());
        session.cwd = Some(thread.cwd.clone());
        session.archived = thread.archived;
        session.forked_from = thread.attached_to.clone();
        if thread.attached_to.is_some() {
            found.side_chats.push(thread.id.clone());
        }
        let mut packed = thread.rollout_path.clone().into_os_string();
        packed.push(".zst");
        if [thread.rollout_path.as_path(), Path::new(&packed)]
            .iter()
            .any(|path| !store::on_local_drive(path) || !matches!(path.try_exists(), Ok(false)))
        {
            session
                .blocked
                .push("its session file is not in the listed folders or cannot be checked".into());
        }
        let links = found.state.links.iter();
        let links = links.filter(|link| link.child_id == thread.id);
        inventory.links.extend(links.cloned());
        inventory.sessions.push(session);
    }
}

fn read_rollouts(home: &Path, found: &mut Found, headers: &mut Memo<Header>) {
    let inventory = &mut found.inventory;
    let names = names(home).unwrap_or_else(|_| {
        inventory.notes.push("session_index.jsonl cannot be read");
        HashMap::new()
    });
    let mut files = Vec::new();
    for (folder, archived) in [("sessions", false), ("archived_sessions", true)] {
        if list_files(home, home.join(folder), archived, &mut files).is_err() {
            inventory
                .notes
                .push("a folder with Codex sessions cannot be read completely");
        }
    }
    // The names start with a time, so the newest file of a session has the last word.
    files.sort_by(|(a, _), (b, _)| a.path.file_name().cmp(&b.path.file_name()));

    let mut sessions = BTreeMap::<String, Session>::new();
    let mut mismatched = Vec::new();
    for (file, archived) in files {
        let Some(name_id) = file
            .path
            .file_name()
            .and_then(|name| thread_id(name.to_str()?))
        else {
            inventory.unassigned.push(Kept {
                path: file.path,
                size: Some(file.size),
                reason: "not a session file that Codex recognizes",
            });
            continue;
        };
        let header = store::remembered(headers, &file.path, file.size, file.modified, || {
            Header(read_header(home, &file.path))
        })
        .0;
        let id = header.as_ref().map_or(name_id, |header| &header.id);
        if id != name_id {
            mismatched.extend([id.to_owned(), name_id.to_owned()]);
        }
        let session = sessions.entry(id.to_owned()).or_insert_with(|| Session {
            archived: true,
            ..Session::new(id.to_owned())
        });
        session.archived &= archived;
        session.files.push(file);
        match header {
            Ok(header) => {
                const CONFLICT: &str =
                    "its session files name different projects, fork sources or parents";
                let cwds = session.cwd.as_deref().zip(header.cwd.as_deref());
                let forks = session
                    .forked_from
                    .as_ref()
                    .zip(header.forked_from.as_ref());
                let conflict = cwds.is_some_and(|(a, b)| key(a) != key(b))
                    || forks.is_some_and(|(a, b)| a != b)
                    || header.parent.as_ref().is_some_and(|parent| {
                        let mut links = inventory.links.iter();
                        links.any(|link| link.child_id == header.id && link.parent_id != *parent)
                    });
                if conflict && !session.blocked.iter().any(|reason| reason == CONFLICT) {
                    session.blocked.push(CONFLICT.into());
                }
                session.created = session.created.take().or(header.created);
                session.name = header.nickname.or(session.name.take());
                session.cwd = header.cwd.or(session.cwd.take());
                session.forked_from = header.forked_from.or(session.forked_from.take());
                if header.side_chat && !found.side_chats.contains(&header.id) {
                    found.side_chats.push(header.id.clone());
                }
                if let Some(parent_id) = header.parent {
                    let link = SubagentLink {
                        parent_id,
                        child_id: header.id,
                    };
                    if !inventory.links.contains(&link) {
                        inventory.links.push(link);
                    }
                }
            }
            Err(reason) => session.blocked.push(reason.into()),
        }
    }
    for id in mismatched {
        if let Some(session) = sessions.get_mut(&id) {
            session
                .blocked
                .push("a file name and its first record name different sessions".into());
        }
    }
    for (id, name) in names {
        if let Some(session) = sessions.get_mut(&id) {
            session.name = name.or(session.name.take());
        }
    }
    inventory.sessions = sessions.into_values().collect();
}

/// Adds every file below `folder`, at any depth, as Codex does. Lists what it can on an error.
fn list_files(
    home: &Path,
    folder: PathBuf,
    archived: bool,
    files: &mut Vec<(OwnedFile, bool)>,
) -> io::Result<()> {
    match store::entry_metadata(&folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        metadata => metadata?,
    };
    let mut result = Ok(());
    for entry in fs::read_dir(folder)? {
        let add = || {
            let path = entry?.path();
            if store::entry_metadata(&path)?.is_dir() {
                return list_files(home, path, archived, files);
            }
            let metadata = store::file_metadata(home, &path)?;
            files.push((
                OwnedFile {
                    path,
                    size: metadata.len(),
                    modified: metadata.modified().ok(),
                },
                archived,
            ));
            Ok(())
        };
        result = add().and(result);
    }
    result
}

/// The session ID in `rollout-<time>-<id>.jsonl` or `.jsonl.zst`. After a revert, `_<file id>`
/// follows the session ID.
pub fn thread_id(name: &str) -> Option<&str> {
    let name = name.strip_suffix(".zst").unwrap_or(name);
    let name = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let ids = name.get("2026-01-01T00-00-00".len()..)?.strip_prefix('-')?;
    let (id, file_id) = ids.split_once('_').unwrap_or((ids, ids));
    (is_session_id(id) && is_session_id(file_id)).then_some(id)
}

/// The first record of a session file, or why it cannot be used.
#[derive(Clone)]
pub struct Header(Result<Fields, &'static str>);

#[derive(Clone)]
struct Fields {
    id: String,
    cwd: Option<PathBuf>,
    created: Option<String>,
    nickname: Option<String>,
    parent: Option<String>,
    forked_from: Option<String>,
    side_chat: bool,
}

/// Only the first record describes the file: a fork repeats the header of its source after it.
fn read_header(home: &Path, path: &Path) -> Result<Fields, &'static str> {
    const UNREADABLE: &str = "the first record of a session file cannot be read";
    let file = store::open(home, path).map_err(|_| UNREADABLE)?;
    let reader: Box<dyn Read> = if path.extension().is_some_and(|extension| extension == "zst") {
        Box::new(zstd::Decoder::new(file).map_err(|_| UNREADABLE)?)
    } else {
        Box::new(file)
    };
    let mut first = None;
    store::read_lines(BufReader::new(reader), |line| {
        first = Some(line.and_then(parse_header));
        false
    })
    .map_err(|_| UNREADABLE)?;
    first.ok_or("a session file is empty")?.ok_or(UNREADABLE)
}

fn parse_header(line: &str) -> Option<Fields> {
    let row: Value = serde_json::from_str(line).ok()?;
    if row["type"] != "session_meta" {
        return None;
    }
    let payload = &row["payload"];
    // A present but unexpected reference makes the whole header unknown.
    let id = |value: &Value| match value {
        Value::Null => Some(None),
        value => Some(Some(
            value.as_str().filter(|id| is_session_id(id))?.to_owned(),
        )),
    };
    let source = &payload["source"];
    let is_subagent = match source {
        Value::Null | Value::String(_) => false,
        Value::Object(kind) if kind.len() == 1 && source["custom"].is_string() => false,
        Value::Object(kind) if kind.len() == 1 && kind.contains_key("subagent") => true,
        _ => return None,
    };
    let spawn = &source["subagent"]["thread_spawn"];
    let parent = match (
        id(&payload["parent_thread_id"])?,
        id(&spawn["parent_thread_id"])?,
    ) {
        (Some(a), Some(b)) if a != b => return None,
        (a, b) => a.or(b),
    };
    let forked_from = id(&payload["forked_from_id"])?;
    let side_chat = match &payload["attached_thread"] {
        Value::Null => false,
        value => value.as_bool()?,
    };
    // The session that it depends on must be known.
    if is_subagent && parent.is_none() || side_chat && forked_from.is_none() {
        return None;
    }
    let nickname = payload["agent_nickname"]
        .as_str()
        .or(spawn["agent_nickname"].as_str());
    Some(Fields {
        id: id(&payload["id"])??,
        cwd: payload["cwd"].as_str().map(PathBuf::from),
        created: payload["timestamp"].as_str().and_then(record_time),
        nickname: nickname.map(str::to_owned),
        parent,
        forked_from,
        side_chat,
    })
}

/// Every ID in `session_index.jsonl`, also without a session or a usable name. Codex only appends
/// to this file, so the last usable name of a session wins.
pub fn names(home: &Path) -> io::Result<HashMap<String, Option<String>>> {
    let mut names = HashMap::<_, Option<String>>::new();
    let file = match store::open(home, &home.join("session_index.jsonl")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(names),
        file => file?,
    };
    store::read_lines(BufReader::new(file), |line| {
        let row: Value = line
            .and_then(|line| serde_json::from_str(line).ok())
            .unwrap_or_default();
        if let Some(id) = row["id"].as_str() {
            let known = names.entry(id.to_owned()).or_default();
            let name = row["thread_name"].as_str().map(str::trim);
            if let Some(name) = name.filter(|name| !name.is_empty()) {
                *known = Some(name.to_owned());
            }
        }
        true
    })?;
    Ok(names)
}

/// The version of Codex's state database that MASKL was tested with.
const STATE_VERSION: u32 = 5;

/// The folders that can hold databases, each once. A note for every one that cannot be read.
fn database_folders<'a>(roots: &'a [Root], notes: &mut Vec<&'static str>) -> Vec<&'a PathBuf> {
    let mut folders: Vec<&PathBuf> = Vec::new();
    for root in roots.iter().filter(|r| r.kind == RootKind::CodexSqlite) {
        match &root.state {
            // Two spellings of one folder must not list its files twice.
            RootState::Ready(folder)
                if folders.iter().any(|known| {
                    known == &folder
                        || matches!((fs::canonicalize(known), fs::canonicalize(folder)), (Ok(a), Ok(b)) if a == b)
                }) => {}
            RootState::Ready(folder) => folders.push(folder),
            // Codex creates the folder when it needs it.
            RootState::Missing(_) => {}
            RootState::Unreadable(_) | RootState::Unknown(_) => {
                notes.push("a folder with Codex databases is unknown or cannot be read");
            }
        }
    }
    folders
}

fn read_databases(roots: &[Root], found: &mut Found) {
    let notes = &mut found.inventory.notes;
    let mut any = false;
    for folder in database_folders(roots, notes) {
        let Ok(entries) = fs::read_dir(folder).and_then(Iterator::collect::<io::Result<Vec<_>>>)
        else {
            notes.push("a folder with Codex databases is unknown or cannot be read");
            continue;
        };
        for entry in entries {
            let name = entry.file_name();
            let version = name.to_str().and_then(|name| {
                let version = name.strip_prefix("state_")?.strip_suffix(".sqlite")?;
                version.parse::<u32>().ok()
            });
            let path = entry.path();
            match version {
                Some(STATE_VERSION) => {
                    any = true;
                    match read_state(folder, &path) {
                        Ok(state) => {
                            found.state.threads.extend(state.threads);
                            found.state.links.extend(state.links);
                        }
                        Err((reason, detail)) => {
                            notes.push(reason);
                            found.unreadable.get_or_insert(unreadable(&path, &detail));
                        }
                    }
                }
                Some(version) if version > STATE_VERSION => {
                    notes.push("the Codex state database has a newer, unknown version");
                }
                Some(_) => found.inventory.unassigned.push(Kept {
                    size: store::file_metadata(folder, &path).ok().map(|m| m.len()),
                    path,
                    reason: "a state database of an older Codex version",
                }),
                None => {}
            }
        }
    }
    if !any {
        notes.push("no Codex state database was found");
    }
}

/// What the databases say now, or why that is not certain.
pub fn state(roots: &[Root]) -> Result<State, String> {
    let mut found = Found::default();
    read_databases(roots, &mut found);
    match found.inventory.notes.first() {
        Some(reason) => Err(found.unreadable.unwrap_or_else(|| (*reason).into())),
        None => Ok(found.state),
    }
}

/// Rows of one session in one table.
pub struct Rows {
    pub id: String,
    pub table: String,
    pub count: usize,
}

/// The rows of the sessions in one file, or why it cannot be read.
pub struct Database {
    pub path: PathBuf,
    pub rows: Result<Vec<Rows>, String>,
}

/// All `.sqlite` files of all folders, each with its folder.
fn database_files(roots: &[Root]) -> Result<Vec<(&PathBuf, PathBuf)>, String> {
    let mut notes = Vec::new();
    let folders = database_folders(roots, &mut notes);
    if let Some(reason) = notes.first() {
        return Err(reason.to_string());
    }
    let mut files = Vec::new();
    for folder in folders {
        let entries = fs::read_dir(folder).and_then(Iterator::collect::<io::Result<Vec<_>>>);
        for entry in entries.map_err(|error| format!("{}: {error}", folder.display()))? {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "sqlite")
            {
                files.push((folder, path));
            }
        }
    }
    Ok(files)
}

/// Every row with one of the IDs in any column, in all databases. Each file is read once.
pub fn rows(roots: &[Root], ids: &[&str]) -> Result<Vec<Database>, String> {
    let files = database_files(roots)?.into_iter();
    let databases = files.map(|(folder, path)| {
        let rows = read_database(folder, &path, |transaction| count(transaction, ids))
            .map_err(|(_, detail)| unreadable(&path, &detail));
        Database { path, rows }
    });
    Ok(databases.collect())
}

/// Path, size and time of every database and its WAL.
pub type Stamps = Vec<(PathBuf, u64, SystemTime)>;

/// As long as this stays the same, so do the rows. `None` if any of the files cannot be read now.
pub fn stamps(roots: &[Root]) -> Option<Stamps> {
    let mut stamps = Vec::new();
    for (folder, path) in database_files(roots).ok()? {
        // The same obstacles as before a scan, such as an unfinished change.
        DatabaseFiles::check(folder, &path).ok()?;
        let mut wal = path.clone().into_os_string();
        wal.push("-wal");
        let stamp = |path: PathBuf| {
            // Opened, because the size and the time of a file can be seen without the right to read it.
            let metadata = store::open(folder, &path)?.metadata()?;
            Ok((path, metadata.len(), metadata.modified()?))
        };
        stamps.push(stamp(path).ok()?);
        match stamp(wal.into()) {
            Ok(wal) => stamps.push(wal),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err::<_, io::Error>(_) => return None,
        }
    }
    Some(stamps)
}

fn count(transaction: &Transaction, ids: &[&str]) -> rusqlite::Result<Vec<Rows>> {
    let names = |sql: &str, table: &[&str]| {
        transaction
            .prepare(sql)?
            .query_map(params_from_iter(table), |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()
    };
    let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let longest = ids.iter().map(|id| id.len()).max().unwrap_or(0);
    let mut found = Vec::new();
    for table in names(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        &[],
    )? {
        // SQLite knows the length without loading the text, so long texts are not read. In a UTF-16
        // database an ID takes two bytes per character.
        let columns: Vec<_> = names("SELECT name FROM pragma_table_info(?1)", &[&table])?
            .iter()
            .map(|column| quoted(column))
            .map(|column| {
                format!("CASE WHEN octet_length({column}) <= 2 * {longest} THEN {column} END")
            })
            .collect();
        let sql = format!("SELECT {} FROM {}", columns.join(", "), quoted(&table));
        let mut counts = vec![0; ids.len()];
        let mut statement = transaction.prepare(&sql)?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let mut hits = HashSet::new();
            for column in 0..columns.len() {
                if let ValueRef::Text(text) = row.get_ref(column)? {
                    hits.extend(ids.iter().position(|id| id.as_bytes() == text));
                }
            }
            hits.into_iter().for_each(|id: usize| counts[id] += 1);
        }
        let counted = ids.iter().zip(counts).filter(|(_, count)| *count > 0);
        found.extend(counted.map(|(id, count)| Rows {
            id: id.to_string(),
            table: table.clone(),
            count,
        }));
    }
    Ok(found)
}

/// Why a database cannot be read: for the inventory, and in detail.
type Failure = (&'static str, String);

fn unreadable(path: &Path, detail: &str) -> String {
    format!("{} cannot be read: {detail}", path.display())
}

fn read_state(folder: &Path, path: &Path) -> Result<State, Failure> {
    read_database(folder, path, query_state)
}

fn read_database<T>(
    folder: &Path,
    path: &Path,
    query: impl Fn(&Transaction) -> rusqlite::Result<T>,
) -> Result<T, Failure> {
    let mut result = Err((
        "the Codex state database is changing",
        "it changed during each of 3 tries".into(),
    ));
    // Codex can start or stop between the check and the read.
    for _ in 0..3 {
        let before = DatabaseFiles::check(folder, path)?;
        let state = query_database(path, before.wal, &query);
        let after = DatabaseFiles::check(folder, path)?;
        // With a WAL, SQLite itself gives one consistent view.
        if before.wal || before == after {
            result = state;
            if result.is_ok() {
                break;
            }
        }
    }
    result
}

#[derive(PartialEq)]
struct DatabaseFiles {
    size: u64,
    modified: Option<SystemTime>,
    /// There is a WAL that must be read too.
    wal: bool,
}

impl DatabaseFiles {
    fn check(folder: &Path, path: &Path) -> Result<Self, Failure> {
        const UNFINISHED: &str = "the Codex state database has an unfinished change";
        let failed = |error: io::Error| {
            let reason = "the files of the Codex state database cannot be read";
            (reason, error.to_string())
        };
        let metadata = store::file_metadata(folder, path).map_err(failed)?;
        let beside = |suffix| {
            let mut path = path.as_os_str().to_owned();
            path.push(suffix);
            PathBuf::from(path)
        };
        let exists = |suffix| match store::file_metadata(folder, &beside(suffix)) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(failed(error)),
        };
        if exists("-journal")? {
            return Err((UNFINISHED, "it has a -journal file".into()));
        }
        let mut wal = exists("-wal")?;
        // SQLite would need to create the `-shm` file to read this WAL. When SQLite closes a
        // database, it copies the WAL into it, deletes the `-shm` file and then the WAL. A Codex
        // that exits in between leaves a WAL that adds nothing.
        if wal && !exists("-shm")? {
            if !is_copied(folder, path, &beside("-wal")).map_err(failed)? {
                let detail = "its -wal file has other content and no -shm file";
                return Err((UNFINISHED, detail.into()));
            }
            wal = false;
        }
        Ok(Self {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            wal,
        })
    }
}

/// The running checksum of a WAL over more `bytes`, a multiple of 8.
fn wal_checksum(big_endian: bool, sum: (u32, u32), bytes: &[u8]) -> (u32, u32) {
    let word = if big_endian {
        u32::from_be_bytes
    } else {
        u32::from_le_bytes
    };
    let words = bytes.as_chunks().0;
    words.as_chunks().0.iter().fold(sum, |(a, b), [x, y]| {
        let a = a.wrapping_add(word(*x)).wrapping_add(b);
        (a, b.wrapping_add(word(*y)).wrapping_add(a))
    })
}

/// Whether the database already has every committed page of its WAL (sqlite.org/fileformat2.html).
fn is_copied(folder: &Path, path: &Path, wal: &Path) -> io::Result<bool> {
    let mut wal = match store::open(folder, wal) {
        // SQLite has deleted it in the meantime.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        wal => wal?,
    };
    let length = wal.metadata()?.len();
    if length <= 32 {
        return Ok(true);
    }
    let number = |bytes: &[u8]| bytes.iter().fold(0, |n, byte| n << 8 | u64::from(*byte));
    let mut header = [0; 32];
    wal.read_exact(&mut header)?;
    // The magic number gives the byte order of the checksums. Stored numbers are big-endian.
    let big_endian = match number(&header[..4]) {
        0x377f_0682 => false,
        0x377f_0683 => true,
        _ => return Ok(false),
    };
    let stored = |bytes: &[u8]| (number(&bytes[..4]) as u32, number(&bytes[4..]) as u32);
    let version = number(&header[4..8]);
    let size = number(&header[8..12]);
    let mut sum = wal_checksum(big_endian, (0, 0), &header[..24]);
    if version != 3_007_000
        || !(512..=65536).contains(&size)
        || !size.is_power_of_two()
        || sum != stored(&header[24..])
    {
        return Ok(false);
    }
    let (mut old, mut new) = (vec![0; size as usize], vec![0; size as usize]);
    // The last place of each page, up to the last commit.
    let (mut pages, mut open, mut count) = (HashMap::new(), Vec::new(), 0);
    for at in 0..(length - 32) / (24 + size) {
        let start = 32 + at * (24 + size);
        let mut frame = [0; 24];
        wal.read_exact(&mut frame)?;
        wal.read_exact(&mut new)?;
        sum = wal_checksum(big_endian, sum, &frame[..8]);
        sum = wal_checksum(big_endian, sum, &new);
        let page = number(&frame[..4]);
        // SQLite ends the log here too: the rest is damaged or from an earlier use of the file.
        if page == 0 || frame[8..16] != header[16..24] || sum != stored(&frame[16..]) {
            break;
        }
        open.push((page, start + 24));
        let committed = number(&frame[4..8]);
        if committed > 0 {
            count = committed;
            pages.extend(open.drain(..));
        }
    }
    let mut database = store::open(folder, path)?;
    for (page, start) in pages {
        if page > count {
            continue;
        }
        if page * size > database.metadata()?.len() {
            return Ok(false);
        }
        database.seek(SeekFrom::Start((page - 1) * size))?;
        database.read_exact(&mut old)?;
        wal.seek(SeekFrom::Start(start))?;
        wal.read_exact(&mut new)?;
        if old != new {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Reads without changing or creating any file. A plain read-only connection is not enough: it
/// can still create and write the `-wal` and `-shm` files.
// shortcut: if Codex closes the database right after `DatabaseFiles::check`, SQLite can leave these
// two files behind, empty and harmless, and no content changes; read a copy in memory if that ever
// matters.
fn query_database<T>(
    path: &Path,
    wal: bool,
    query: impl Fn(&Transaction) -> rusqlite::Result<T>,
) -> Result<T, Failure> {
    let mode = if wal { "readonly_shm=1" } else { "immutable=1" };
    let uri = database_uri(path, mode).ok_or((
        "the Codex state database has an unusual path",
        "its path is not Unicode".into(),
    ))?;
    let read = || {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut connection = Connection::open_with_flags(uri, flags)?;
        // One transaction, so all tables come from the same moment.
        query(&connection.transaction()?)
    };
    read().map_err(|error: rusqlite::Error| {
        let reason = match error.sqlite_error_code() {
            // SQLite's general error: here, a table or column that does not exist.
            None | Some(rusqlite::ErrorCode::Unknown) => {
                "the Codex state database has an unknown structure"
            }
            Some(_) => "the Codex state database cannot be read",
        };
        let code = error.sqlite_error().map(|error| error.extended_code);
        let code = code.map_or(String::new(), |code| format!(" (SQLite code {code})"));
        (reason, format!("{error}{code}"))
    })
}

fn query_state(transaction: &Transaction) -> rusqlite::Result<State> {
    // A missing table or column is an error here.
    let threads = transaction
        .prepare("SELECT id, rollout_path, cwd, archived, attached_thread_parent_id FROM threads")?
        .query_map([], |row| {
            Ok(Thread {
                id: row.get(0)?,
                rollout_path: row.get::<_, String>(1)?.into(),
                cwd: row.get::<_, String>(2)?.into(),
                archived: row.get(3)?,
                attached_to: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let links = transaction
        .prepare("SELECT parent_thread_id, child_thread_id FROM thread_spawn_edges")?
        .query_map([], |row| {
            Ok(SubagentLink {
                parent_id: row.get(0)?,
                child_id: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(State { threads, links })
}

fn database_uri(path: &Path, mode: &str) -> Option<String> {
    let mut path = path.to_str()?.replace('%', "%25");
    if cfg!(windows) {
        path = path.replace('\\', "/");
    }
    let path = path.replace('?', "%3f").replace('#', "%23");
    let slash = if path.starts_with('/') { "" } else { "/" };
    Some(format!("file://{slash}{path}?mode=ro&{mode}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{env, listed, measured};
    use std::{
        io::BufRead,
        process::{Command, Stdio},
    };

    fn sqlite(kind: Origin, state: RootState) -> Root {
        Root {
            kind: RootKind::CodexSqlite,
            origin: kind,
            state,
        }
    }

    #[test]
    fn default_home_also_holds_the_databases() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir(&home).unwrap();
        let roots = roots(&env(&[
            ("USERPROFILE", temp.path()),
            ("HOME", temp.path()),
            ("CODEX_HOME", Path::new("")),
            ("CODEX_SQLITE_HOME", Path::new("  ")),
        ]));
        assert_eq!(
            roots,
            [
                Root {
                    kind: RootKind::CodexHome,
                    origin: Origin::Default,
                    state: RootState::Ready(home.clone()),
                },
                sqlite(Origin::Default, RootState::Ready(home)),
            ]
        );
    }

    #[test]
    fn custom_home_and_separate_sqlite_folder() {
        let temp = tempfile::tempdir().unwrap();
        let [home, from_env, from_config, logs] =
            ["home", "env", "config", "logs"].map(|name| temp.path().join(name));
        for folder in [&home, &from_env, &from_config] {
            fs::create_dir(folder).unwrap();
        }
        let env = env(&[
            ("USERPROFILE", temp.path()),
            ("HOME", temp.path()),
            ("CODEX_HOME", &home),
            ("CODEX_SQLITE_HOME", &from_env),
        ]);
        let found = roots(&env);
        assert_eq!(found[0].origin, Origin::Environment);
        assert_eq!(found[0].ready(), Some(home.as_path()));
        assert_eq!(
            found[1..],
            [sqlite(Origin::Environment, RootState::Ready(from_env))]
        );

        // The setting wins over the variable. The logs folder is a root of its own.
        fs::write(
            home.join("config.toml"),
            format!(
                "sqlite_home = '{}' # note\nlog_dir = \"~/logs\"\n[tui]\n",
                from_config.display()
            ),
        )
        .unwrap();
        assert_eq!(
            roots(&env)[1..],
            [
                sqlite(Origin::ProviderSettings, RootState::Ready(from_config)),
                sqlite(Origin::ProviderSettings, RootState::Missing(logs)),
            ]
        );

        fs::write(home.join("config.toml"), "sqlite_home = 'db'").unwrap();
        assert_eq!(
            roots(&env)[1..],
            [sqlite(
                Origin::ProviderSettings,
                RootState::Missing(home.join("db"))
            )]
        );
    }

    #[test]
    fn unreadable_settings_never_fall_back_to_a_default() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let env = env(&[("CODEX_HOME", &home), ("CODEX_SQLITE_HOME", temp.path())]);
        let unknown = |roots: &[Root]| matches!(roots[1].state, RootState::Unknown(_));

        let found = roots(&env);
        assert_eq!(found[0].state, RootState::Missing(home.clone()));
        assert!(unknown(&found));

        fs::create_dir(&home).unwrap();
        fs::write(home.join("config.toml"), b"\xff").unwrap();
        assert!(unknown(&roots(&env)));
        fs::write(home.join("config.toml"), "sqlite_home = 5").unwrap();
        assert!(unknown(&roots(&env)));
    }

    #[test]
    fn settings_are_read_exactly_or_refused() {
        let read = |config| string_setting(config, "sqlite_home");
        assert_eq!(read("model = 'x'\n# sqlite_home = 'a'\n[a]"), Ok(None));
        assert_eq!(
            read("a = 1\r\nsqlite_home=\"C:\\\\d b\\\\#1\" # c\r\n[a]"),
            Ok(Some("C:\\d b\\#1".into()))
        );
        assert_eq!(read("sqlite_home = 'C:\\new'"), Ok(Some("C:\\new".into())));
        assert_eq!(
            string_setting("[projects.'d:\\blog_dir']\n", "log_dir"),
            Ok(None)
        );
        assert_eq!(
            string_setting(
                "[mcp_servers.x]\nargs = [\"D:\\\\blog_dir\\\\x.js\"]",
                "log_dir"
            ),
            Ok(None)
        );
        for config in [
            "sqlite_home = \"C:\\new\"",
            "sqlite_home = '''C:\\a'''",
            "sqlite_home = 'a' 'b'",
            "sqlite_home = 'a",
            "\"sqlite_home\" = 'a'",
            "sqlite_home_2 = 'a'",
            "sqlite_home = 'a'\nsqlite_home = 'b'",
            "[profiles.x]\nsqlite_home = 'a'",
            "x = { sqlite_home = 'a' }",
            "text = \"\"\"\nsqlite_home = 'a'\n\"\"\"",
        ] {
            assert!(read(config).is_err(), "{config}");
        }
    }

    const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
    const C: &str = "cccccccc-0000-4000-8000-000000000003";
    const D: &str = "dddddddd-0000-4000-8000-000000000004";
    const E: &str = "eeeeeeee-0000-4000-8000-000000000005";
    const DAY: &str = "sessions/2026/12/13";

    fn meta(id: &str, more: &str) -> String {
        format!(
            r#"{{"type":"session_meta","payload":{{"id":"{id}","cwd":"C:\\p\\{}"{more}}}}}"#,
            &id[..1]
        ) + "\n"
    }

    fn write(home: &Path, path: &str, content: impl AsRef<[u8]>) {
        let path = home.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn rollout(folder: &str, second: u8, ids: &str) -> String {
        format!("{folder}/rollout-2026-12-13T12-00-{second:02}-{ids}.jsonl")
    }

    const SCHEMA: &str = "
        CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL, cwd TEXT NOT NULL,
            title TEXT, archived INTEGER NOT NULL DEFAULT 0, attached_thread_parent_id TEXT);
        CREATE TABLE thread_spawn_edges (parent_thread_id TEXT NOT NULL,
            child_thread_id TEXT NOT NULL PRIMARY KEY, status TEXT NOT NULL);";

    /// A database in WAL mode, still open, whose rows are only in the WAL.
    fn database(folder: &Path, name: &str) -> Connection {
        fs::create_dir_all(folder).unwrap();
        let connection = Connection::open(folder.join(name)).unwrap();
        connection
            .execute_batch(&format!(
                "PRAGMA journal_mode = WAL; {SCHEMA} PRAGMA wal_checkpoint(TRUNCATE);
                 INSERT INTO threads VALUES ('{A}', 'a.jsonl', 'C:\\p', 'secret', 0, NULL),
                    ('{B}', 'b.jsonl', 'C:\\p', NULL, 1, '{A}');
                 INSERT INTO thread_spawn_edges VALUES ('{A}', '{C}', 'open');"
            ))
            .unwrap();
        connection
    }

    fn codex_roots(home: &Path, sqlite_folders: &[&Path]) -> Vec<Root> {
        let mut roots = vec![store::root(
            RootKind::CodexHome,
            Origin::Default,
            home.into(),
        )];
        roots.extend(sqlite_folders.iter().map(|folder| {
            store::root(RootKind::CodexSqlite, Origin::Default, folder.to_path_buf())
        }));
        roots
    }

    /// Lists the sessions and checks that every file is counted, and only once.
    fn checked(home: &Path, sqlite_folders: &[&Path]) -> Found {
        let found = inventory(&codex_roots(home, sqlite_folders), &mut Memo::new());
        let mut places: Vec<_> = ["sessions", "archived_sessions"]
            .map(|name| home.join(name))
            .into();
        places.extend(sqlite_folders.iter().map(|f| f.join("state_4.sqlite")));
        let total = places.iter().map(|place| measured(place)).sum::<u64>();
        assert_eq!(listed(&found.inventory), total);
        found
    }

    fn session<'a>(found: &'a Found, id: &str) -> &'a Session {
        let sessions = &found.inventory.sessions;
        sessions.iter().find(|session| session.id == id).unwrap()
    }

    #[test]
    fn lists_active_archived_and_compressed_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        drop(database(home, "state_5.sqlite"));
        let zstd = |text: String| zstd::encode_all(text.as_bytes(), 1).unwrap();
        // A is reverted: its second file has a file ID of its own. Later content is not read.
        write(home, &rollout(DAY, 1, A), meta(A, "") + "not json\n");
        write(home, &rollout(DAY, 9, &format!("{A}_{E}")), meta(A, ""));
        // While Codex compresses B, both forms exist.
        write(home, &rollout("archived_sessions", 2, B), meta(B, ""));
        let packed = rollout("archived_sessions", 2, B) + ".zst";
        write(home, &packed, zstd(meta(B, "")));
        write(
            home,
            &(rollout("sessions/2025/01/02", 3, C) + ".zst"),
            zstd(meta(C, r#","agent_nickname":"Nick""#) + "later\n"),
        );
        write(home, &format!("{DAY}/rollout-compress-locked-x.tmp"), "xy");
        write(
            home,
            "session_index.jsonl",
            format!(
                "{{\"id\":\"{A}\",\"thread_name\":\"old\"}}\nbad\n{{\"id\":\"{A}\",\"thread_name\":\"new \"}}\n{{\"id\":\"{A}\",\"thread_name\":\" \"}}\n{{\"id\":\"{E}\",\"thread_name\":\"gone\"}}\n"
            ),
        );

        let found = checked(home, &[home]);
        let inventory = &found.inventory;
        assert!(inventory.notes.is_empty(), "{:?}", inventory.notes);
        assert!(inventory.sessions.iter().all(|s| s.blocked.is_empty()));
        assert_eq!(inventory.sessions.len(), 3);
        let summary = |id| {
            let session = session(&found, id);
            (
                session.name.as_deref(),
                session.archived,
                session.files.len(),
            )
        };
        assert_eq!(summary(A), (Some("new"), false, 2));
        assert_eq!(summary(B), (None, true, 2));
        assert_eq!(summary(C), (Some("Nick"), false, 1));
        assert_eq!(
            session(&found, C).cwd.as_deref(),
            Some(Path::new(r"C:\p\c"))
        );
        assert_eq!(inventory.unassigned.len(), 1);
        assert_eq!(inventory.unassigned[0].size, Some(2));
    }

    #[test]
    fn sessions_without_a_rollout_file_are_listed() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let elsewhere = temp.path().join("elsewhere.jsonl");
        let add = |id: &str, path: &Path| {
            let connection = Connection::open(home.join("state_5.sqlite")).unwrap();
            let row = "INSERT INTO threads VALUES (?1, ?2, 'C:\\p', 'secret', 0, NULL)";
            connection
                .execute(row, [id, path.to_str().unwrap()])
                .unwrap();
        };
        drop(database(home, "state_5.sqlite"));
        add(C, &temp.path().join("gone.jsonl"));
        write(home, &rollout(DAY, 1, A), meta(A, ""));

        let found = checked(home, &[home]);
        assert!(found.inventory.notes.is_empty());
        assert_eq!(found.inventory.sessions.len(), 3);
        assert_eq!(session(&found, A).files.len(), 1);
        let b = session(&found, B);
        assert!(b.files.is_empty() && b.blocked.is_empty() && b.archived);
        assert_eq!(b.cwd.as_deref(), Some(Path::new("C:\\p")));
        assert_eq!(b.forked_from.as_deref(), Some(A));
        assert_eq!(found.side_chats, [B]);
        assert_eq!(found.inventory.links, found.state.links);
        assert!(!format!("{found:?}").contains("secret"));

        // Its file still exists, but not where MASKL looks.
        write(home, "elsewhere.jsonl.zst", "x");
        add(D, &elsewhere);
        assert_eq!(session(&checked(home, &[home]), D).blocked.len(), 1);
        // Not looked at, so it must not count as gone.
        add(E, Path::new(r"\\192.0.2.1\share\gone.jsonl"));
        #[cfg(windows)]
        assert_eq!(session(&checked(home, &[home]), E).blocked.len(), 1);
        add("not an id", &elsewhere);
        let found = checked(home, &[home]);
        assert_eq!(found.inventory.sessions.len(), 5);
        assert_eq!(found.inventory.notes.len(), 1);
    }

    #[test]
    fn forks_side_chats_and_subagents_keep_their_own_id() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        write(home, &rollout(DAY, 1, A), meta(A, ""));
        let from_a = format!(r#","forked_from_id":"{A}""#);
        write(home, &rollout(DAY, 2, B), meta(B, &from_a) + &meta(A, ""));
        let side = format!(r#"{from_a},"attached_thread":true"#);
        write(home, &rollout(DAY, 3, C), meta(C, &side) + &meta(A, ""));
        let parent = format!(r#","parent_thread_id":"{A}""#);
        write(home, &rollout(DAY, 4, D), meta(D, &parent));
        let spawn = format!(
            r#","source":{{"subagent":{{"thread_spawn":{{"parent_thread_id":"{D}","agent_nickname":"Nick"}}}}}}"#
        );
        write(home, &rollout(DAY, 5, E), meta(E, &spawn));

        let found = checked(home, &[]);
        let forks: Vec<_> = found
            .inventory
            .sessions
            .iter()
            .map(|session| (session.id.as_str(), session.forked_from.as_deref()))
            .collect();
        assert_eq!(
            forks,
            [(A, None), (B, Some(A)), (C, Some(A)), (D, None), (E, None)]
        );
        assert_eq!(found.side_chats, [C]);
        let link = |parent: &str, child: &str| SubagentLink {
            parent_id: parent.into(),
            child_id: child.into(),
        };
        assert_eq!(found.inventory.links, [link(A, D), link(D, E)]);
        assert_eq!(session(&found, E).name.as_deref(), Some("Nick"));
    }

    #[test]
    fn files_without_a_clear_owner_block_their_session() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        drop(database(home, "state_5.sqlite"));
        write(home, &rollout(DAY, 1, A), "");
        write(home, &(rollout(DAY, 2, B) + ".zst"), "not zstd");
        // The name says C, the first record says D.
        write(home, &rollout(DAY, 3, C), meta(D, ""));
        write(home, &rollout(DAY, 4, C), meta(C, ""));
        write(home, &rollout(DAY, 5, E), meta(E, r#","forked_from_id":7"#));

        let found = checked(home, &[home]);
        assert!(found.inventory.notes.is_empty());
        assert_eq!(session(&found, A).blocked, ["a session file is empty"]);
        for id in [B, E] {
            assert_eq!(
                session(&found, id).blocked,
                ["the first record of a session file cannot be read"]
            );
        }
        for id in [C, D] {
            assert_eq!(session(&found, id).files.len(), 1);
            assert_eq!(
                session(&found, id).blocked,
                ["a file name and its first record name different sessions"]
            );
        }

        for (name, valid) in [
            (rollout("", 1, A), true),
            (rollout("", 1, &format!("{A}_{B}")) + ".zst", true),
            (rollout("", 1, &format!("{A}_x")), false),
            (rollout("", 1, &A.to_uppercase()), false),
            (rollout("", 1, "x"), false),
            (rollout("", 1, A) + ".tmp", false),
        ] {
            assert_eq!(thread_id(&name[1..]).is_some(), valid, "{name}");
        }
    }

    #[test]
    fn unknown_relations_in_a_header_are_refused() {
        let read = |more: &str| parse_header(meta(A, more).trim_end());
        for known in [
            r#","source":"cli","attached_thread":false"#,
            r#","source":{"custom":"x"}"#,
            &format!(r#","source":{{"subagent":"review"}},"parent_thread_id":"{B}""#),
        ] {
            assert!(read(known).is_some(), "{known}");
        }
        for unknown in [
            r#","source":7"#,
            r#","source":{"agent":{}}"#,
            r#","source":{"subagent":"review"}"#,
            r#","source":{"subagent":{"spawned":{}}}"#,
            r#","source":{"subagent":{"thread_spawn":{"parent":"x"}}}"#,
            &format!(
                r#","parent_thread_id":"{B}","source":{{"subagent":{{"thread_spawn":{{"parent_thread_id":"{C}"}}}}}}"#
            ),
            &format!(r#","forked_from_id":"{B}","attached_thread":"true""#),
            r#","attached_thread":true"#,
        ] {
            assert!(read(unknown).is_none(), "{unknown}");
        }
    }

    #[test]
    fn conflicting_files_block_their_session() {
        let temp = tempfile::tempdir().unwrap();
        let blocked = |key: &str, values: [&str; 2]| {
            for (second, ids) in [(1, A.to_owned()), (2, format!("{A}_{E}"))] {
                let payload = serde_json::json!({"id": A, key: values[usize::from(second) - 1]});
                let row = serde_json::json!({"type": "session_meta", "payload": payload});
                write(temp.path(), &rollout(DAY, second, &ids), format!("{row}\n"));
            }
            let found = checked(temp.path(), &[]);
            assert_eq!(found.inventory.sessions.len(), 1);
            let blocked = &found.inventory.sessions[0].blocked;
            blocked.iter().any(|r| r.contains("different projects"))
        };
        for key in ["cwd", "forked_from_id", "parent_thread_id"] {
            assert!(!blocked(key, [B, B]), "{key}");
            assert!(blocked(key, [B, C]), "{key}");
        }
        #[cfg(windows)]
        assert!(!blocked("cwd", [r"C:\p", r"\\?\c:\P\"]));
    }

    /// Name, time and content of every file. A live `-shm` is locked, so it has no content here.
    fn listing(folder: &Path) -> Vec<(PathBuf, SystemTime, Option<Vec<u8>>)> {
        let mut files: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                let content = fs::read(&path).ok();
                (path, modified, content)
            })
            .collect();
        files.sort();
        files
    }

    const DATABASE_FOLDER: &str = "MASKL_TEST_DATABASE_FOLDER";

    /// Not a test by itself: the next one starts it as a second process.
    #[test]
    fn database_process() {
        if let Some(folder) = std::env::var_os(DATABASE_FOLDER) {
            let _connection = database(Path::new(&folder), "state_5.sqlite");
            println!("database is open");
            // Ends by itself if the parent is gone.
            let _ = io::stdin().read(&mut [0]);
        }
    }

    #[test]
    fn reading_the_state_changes_no_file() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("a #1 100%41 š");
        let path = folder.join("state_5.sqlite");
        let read = |files: usize| {
            let before = listing(&folder);
            assert_eq!(before.len(), files);
            let state = read_state(&folder, &path);
            assert!(listing(&folder) == before, "{files} files");
            state
        };
        let expected = |state: State| {
            assert_eq!(state.threads.len(), 2);
            assert_eq!(state.threads[1].id, B);
            assert!(state.threads[1].archived && !state.threads[0].archived);
            assert_eq!(state.threads[1].attached_to.as_deref(), Some(A));
            assert_eq!(state.links[0].child_id, C);
        };

        // Codex is running, in a process of its own: SQLite shares its files within a process.
        let mut codex = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "codex::tests::database_process", "--nocapture"])
            .env(DATABASE_FOLDER, &folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(codex.stdout.take().unwrap()).lines();
        assert!(output.any(|line| line.unwrap().contains("database is open")));
        let live = read(3);
        // Codex ended without cleaning up: the rows are still only in the WAL.
        codex.kill().unwrap();
        codex.wait().unwrap();
        expected(live.unwrap());
        expected(read(3).unwrap());
        let shm = folder.join("state_5.sqlite-shm");
        let saved = fs::read(&shm).unwrap();
        fs::remove_file(&shm).unwrap();
        // The WAL has something that the database lacks.
        let (_, detail) = read(2).err().unwrap();
        assert!(detail.contains("-wal"), "{detail}");
        fs::write(&shm, saved).unwrap();
        // Codex ended normally.
        let connection = Connection::open(&path).unwrap();
        let checkpoint = "PRAGMA wal_checkpoint(PASSIVE)";
        connection.query_row(checkpoint, [], |_| Ok(())).unwrap();
        let wal = folder.join("state_5.sqlite-wal");
        let copied = fs::read(&wal).unwrap();
        drop(connection);
        expected(read(1).unwrap());
        // Codex ended after SQLite deleted the `-shm` file and before it deleted the WAL.
        assert!(copied.len() > 4096);
        fs::write(&wal, &copied).unwrap();
        expected(read(2).unwrap());
        fs::remove_file(&wal).unwrap();

        fs::write(folder.join("state_5.sqlite-journal"), "x").unwrap();
        assert!(read(2).is_err());
    }

    /// The WAL with the checksums that its content and magic number need.
    fn sealed(mut wal: Vec<u8>, magic: u32) -> Vec<u8> {
        let store = |place: &mut [u8], sum: (u32, u32)| {
            place[..4].copy_from_slice(&sum.0.to_be_bytes());
            place[4..].copy_from_slice(&sum.1.to_be_bytes());
        };
        let big_endian = magic & 1 == 1;
        wal[..4].copy_from_slice(&magic.to_be_bytes());
        let mut sum = wal_checksum(big_endian, (0, 0), &wal[..24]);
        store(&mut wal[24..32], sum);
        for frame in wal[32..].as_chunks_mut::<{ 24 + 4096 }>().0 {
            sum = wal_checksum(big_endian, sum, &frame[..8]);
            sum = wal_checksum(big_endian, sum, &frame[24..]);
            store(&mut frame[16..24], sum);
        }
        wal
    }

    #[test]
    fn a_wal_counts_only_as_far_as_sqlite_reads_it() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("live");
        let connection = database(&live, "state_5.sqlite");
        let files =
            || ["", "-wal"].map(|s| fs::read(live.join(format!("state_5.sqlite{s}"))).unwrap());
        // What MASKL says of these two files, and how many threads SQLite finds in them.
        let check = |database: &[u8], wal: &[u8]| {
            let copy = tempfile::tempdir_in(temp.path()).unwrap();
            let path = copy.path().join("state_5.sqlite");
            let wal_path = copy.path().join("state_5.sqlite-wal");
            fs::write(&path, database).unwrap();
            fs::write(&wal_path, wal).unwrap();
            let copied = is_copied(copy.path(), &path, &wal_path).unwrap();
            let connection = Connection::open(&path).unwrap();
            let count = "SELECT count(*) FROM threads";
            let threads: u32 = connection.query_row(count, [], |row| row.get(0)).unwrap();
            (copied, threads)
        };

        // The rows are only in the WAL.
        let [old, wal] = files();
        assert_eq!(wal[..4], 0x377f_0682_u32.to_be_bytes());
        assert!(sealed(wal.clone(), 0x377f_0682) == wal);
        assert_eq!(check(&old, &wal), (false, 2));
        // Damaged commits put back each old page, with the right salts.
        let mut damaged = wal.clone();
        let pages = (old.len() / 4096) as u32;
        for (page, content) in (1..).zip(old.as_chunks::<4096>().0) {
            damaged.extend(u32::to_be_bytes(page));
            damaged.extend(pages.to_be_bytes());
            damaged.extend(&wal[16..24]);
            damaged.extend([0; 8]);
            damaged.extend(content);
        }
        assert_eq!(check(&old, &damaged), (false, 2));
        // With valid checksums, the same commits do put them back.
        assert_eq!(
            check(&old, &sealed(damaged.clone(), 0x377f_0682)),
            (true, 0)
        );

        connection
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
            .unwrap();
        let [new, wal] = files();
        assert_eq!(check(&new, &wal), (true, 2));
        assert_eq!(check(&new, &damaged), (true, 2));
        let other_order = sealed(wal.clone(), 0x377f_0683);
        assert_eq!(check(&new, &other_order), (true, 2));
        assert_eq!(check(&old, &other_order), (false, 2));
        let unknown_magic = sealed(wal.clone(), 0x377f_0680);
        assert_eq!(check(&new, &unknown_magic), (false, 2));
        // Any damage to the header leaves the content of the WAL unknown.
        for at in [3, 7, 10, 12, 16, 24] {
            let mut wal = wal.clone();
            wal[at] ^= 0x10;
            let copy = tempfile::tempdir_in(temp.path()).unwrap();
            let [path, wal_path] = ["a", "a-wal"].map(|name| copy.path().join(name));
            fs::write(&path, &new).unwrap();
            fs::write(&wal_path, wal).unwrap();
            assert!(!is_copied(copy.path(), &path, &wal_path).unwrap(), "{at}");
        }

        // SQLite starts the WAL again from its beginning. The end is from its earlier use.
        connection
            .execute("DELETE FROM threads WHERE archived = 1", [])
            .unwrap();
        let [_, reused] = files();
        assert_eq!(reused.len(), wal.len());
        assert_eq!(check(&new, &reused), (false, 1));
        connection
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))
            .unwrap();
        let [new, reused] = files();
        assert_eq!(check(&new, &reused), (true, 1));
    }

    #[test]
    fn rows_are_found_in_every_text_encoding() {
        let temp = tempfile::tempdir().unwrap();
        for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
            let folder = temp.path().join(encoding);
            fs::create_dir(&folder).unwrap();
            let connection = Connection::open(folder.join("x.sqlite")).unwrap();
            connection
                .execute_batch(&format!(
                    "PRAGMA encoding = '{encoding}'; CREATE TABLE t (thread TEXT);
                     INSERT INTO t VALUES ('{A}'), ('{B}'), ('{A}{A}');"
                ))
                .unwrap();
            drop(connection);
            let found = rows(&codex_roots(temp.path(), &[&folder]), &[A]).unwrap();
            let found = found[0].rows.as_ref().unwrap();
            assert_eq!(found.len(), 1, "{encoding}");
            assert_eq!((found[0].id.as_str(), found[0].count), (A, 1));
        }
    }

    #[test]
    fn index_ids_without_a_session_or_a_name_are_kept() {
        let temp = tempfile::tempdir().unwrap();
        assert!(names(temp.path()).unwrap().is_empty());
        write(
            temp.path(),
            "session_index.jsonl",
            format!(
                "{{\"id\":\"{A}\",\"thread_name\":\"a\"}}\n{{\"id\":\"{A}\",\"thread_name\":\" \"}}\n{{\"id\":\"{B}\"}}\nbad\n"
            ),
        );
        let expected = [(A.into(), Some("a".into())), (B.into(), None)];
        assert_eq!(names(temp.path()).unwrap(), HashMap::from(expected));
    }

    #[test]
    fn unknown_databases_block_every_session_but_keep_the_list() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        write(&home, &rollout(DAY, 1, A), meta(A, ""));
        let blocked = |sqlite: &[&Path]| {
            let found = checked(&home, sqlite);
            assert_eq!(found.inventory.sessions[0].id, A);
            found.inventory.sessions[0].blocked.clone()
        };
        let [good, logs, column, table, newer, damaged] =
            ["good", "logs", "column", "table", "newer", "damaged"]
                .map(|name| temp.path().join(name));
        drop(database(&good, "state_5.sqlite"));
        fs::create_dir(&logs).unwrap();
        let missing = temp.path().join("missing");
        assert!(blocked(&[&good, &logs, &missing]).is_empty());
        assert_eq!(blocked(&[&logs]), ["no Codex state database was found"]);

        drop(database(&good, "state_4.sqlite"));
        let found = checked(&home, &[&good]);
        assert!(found.inventory.notes.is_empty());
        assert_eq!(found.inventory.unassigned.len(), 1);

        let unknown = ["the Codex state database has an unknown structure"];
        for (folder, change) in [
            (&column, "ALTER TABLE threads DROP COLUMN archived"),
            (&table, "DROP TABLE thread_spawn_edges"),
        ] {
            let connection = database(folder, "state_5.sqlite");
            connection.execute_batch(change).unwrap();
            drop(connection);
            // The second root is read too, not only the first.
            assert_eq!(blocked(&[&good, folder]), unknown);
        }
        drop(database(&newer, "state_6.sqlite"));
        assert_eq!(
            blocked(&[&good, &newer]),
            ["the Codex state database has a newer, unknown version"]
        );
        write(
            &damaged,
            "state_5.sqlite",
            "not a database, but long enough",
        );
        assert_eq!(
            blocked(&[&damaged]),
            ["the Codex state database cannot be read"]
        );
    }

    #[test]
    fn every_sqlite_folder_is_read() {
        let temp = tempfile::tempdir().unwrap();
        let [home, first, second] = ["home", "first", "second"].map(|name| temp.path().join(name));
        fs::create_dir(&home).unwrap();
        drop(database(&first, "state_5.sqlite"));
        drop(database(&second, "state_5.sqlite"));
        let read = |folders: &[&Path]| checked(&home, folders).state.threads.len();
        assert_eq!(read(&[&first, &first]), 2);
        assert_eq!(read(&[&first, &second]), 4);
    }
}
