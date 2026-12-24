//! Runs `codex delete`, `archive` and `unarchive` on disposable sessions and reports what changes.

use super::{
    Entry, Sandbox, Snapshot,
    claude_delete::{inside, is_session_id, mentions, print_diff, print_list},
    diff,
    executor::{self, Answer, Driver, Mode},
    mock, process, snapshot,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs,
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

type Row =
    unsafe extern "system" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;

// From the SQLite that MASKL's modules bring into this program. Windows' own would clash with it.
unsafe extern "system" {
    fn sqlite3_open_v2(
        name: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_exec(
        db: *mut c_void,
        sql: *const c_char,
        row: Option<Row>,
        out: *mut c_void,
        error: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_errmsg(db: *mut c_void) -> *const c_char;
    fn sqlite3_close(db: *mut c_void) -> c_int;
}

struct Db(*mut c_void);

impl Drop for Db {
    fn drop(&mut self) {
        unsafe { sqlite3_close(self.0) };
    }
}

impl Db {
    const READ_ONLY: c_int = 1;

    fn open(path: &Path, flags: c_int) -> Self {
        let name = CString::new(path.to_str().unwrap()).unwrap();
        let mut db = Self(std::ptr::null_mut());
        let code = unsafe { sqlite3_open_v2(name.as_ptr(), &mut db.0, flags, std::ptr::null()) };
        assert_eq!(code, 0, "cannot open {}", path.display());
        db
    }

    /// Returns the first column of every row.
    fn query(&self, sql: &str) -> Result<Vec<String>, String> {
        unsafe extern "system" fn row(
            out: *mut c_void,
            _: c_int,
            values: *mut *mut c_char,
            _: *mut *mut c_char,
        ) -> c_int {
            // `out` is the vector below; SQLite passes at least one column.
            unsafe {
                let value = *values;
                let text = if value.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(value).to_string_lossy().into_owned()
                };
                (*out.cast::<Vec<String>>()).push(text);
            }
            0
        }
        let sql = CString::new(sql).unwrap();
        let mut rows = Vec::<String>::new();
        let code = unsafe {
            sqlite3_exec(
                self.0,
                sql.as_ptr(),
                Some(row),
                (&raw mut rows).cast(),
                std::ptr::null_mut(),
            )
        };
        if code == 0 {
            Ok(rows)
        } else {
            let message = unsafe { CStr::from_ptr(sqlite3_errmsg(self.0)) };
            Err(message.to_string_lossy().into_owned())
        }
    }
}

/// `<database>: <table>` to the full text of its matching rows.
type Rows = BTreeMap<String, Vec<String>>;

/// For each group of needles, the rows with a needle in any column. Reads a copy of the database
/// and its WAL, because even a read-only connection may write next to the original.
fn rows(database: &Path, label: &str, groups: &[[&str; 2]]) -> Vec<Rows> {
    let folder = tempfile::tempdir().unwrap();
    let copy = folder.path().join("copy.sqlite");
    fs::copy(database, &copy).unwrap();
    let mut wal = database.as_os_str().to_owned();
    wal.push("-wal");
    if Path::new(&wal).exists() {
        fs::copy(&wal, folder.path().join("copy.sqlite-wal")).unwrap();
    }
    let db = Db::open(&copy, Db::READ_ONLY);
    let tables = db
        .query("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap();
    let mut found = vec![Rows::new(); groups.len()];
    for table in tables {
        let columns = db.query(&format!("SELECT name FROM pragma_table_info('{table}')"));
        for (group, found) in groups.iter().zip(&mut found) {
            let read = columns.clone().and_then(|columns| {
                let text: Vec<_> = columns.iter().map(|c| format!(r#"quote("{c}")"#)).collect();
                let hits: Vec<_> = columns
                    .iter()
                    .flat_map(|c| {
                        group.map(|needle| {
                            format!(r#"instr(CAST("{c}" AS BLOB), CAST('{needle}' AS BLOB)) > 0"#)
                        })
                    })
                    .collect();
                db.query(&format!(
                    r#"SELECT {} FROM "{table}" WHERE {} ORDER BY 1"#,
                    text.join(" || ',' || "),
                    hits.join(" OR ")
                ))
            });
            let key = format!("{label}: {table}");
            let rows = read.unwrap_or_else(|error| panic!("unreadable table {key}: {error}"));
            if !rows.is_empty() {
                found.insert(key, rows);
            }
        }
    }
    found
}

#[test]
fn rows_include_the_wal() {
    const READ_WRITE_CREATE: c_int = 2 | 4;
    let sandbox = Sandbox::new().unwrap();
    let path = sandbox.root().join("sqlite/fixture.sqlite");
    let writer = Db::open(&path, READ_WRITE_CREATE);
    writer
        .query(
            "PRAGMA journal_mode = WAL; CREATE TABLE t (id TEXT, body BLOB, n INTEGER);
             INSERT INTO t VALUES ('one', NULL, 1), ('two', CAST('has one' AS BLOB), 2),
             ('three', NULL, 3);",
        )
        .unwrap();
    // The writer still locks its shared-memory file, so `snapshot` cannot read this folder.
    let wal = sandbox.root().join("sqlite/fixture.sqlite-wal");
    let content = || (fs::read(&path).unwrap(), fs::read(&wal).unwrap());
    let before = content();
    assert!(!before.1.is_empty());
    let found = rows(
        &path,
        "db",
        &[["one", "absent"], ["three", "two"], ["x", "y"]],
    );
    assert_eq!(found[0]["db: t"].len(), 2);
    assert_eq!(
        found[1]["db: t"],
        ["'three',NULL,3", "'two',X'686173206F6E65',2"]
    );
    assert!(found[2].is_empty());
    assert!(content() == before);
}

struct Session {
    label: String,
    id: String,
    /// Occurs in the session's first prompt and nowhere else.
    marker: String,
    folder: PathBuf,
}

/// Rollout files of session `id`, active or archived, plain or compressed.
fn rollouts<'a>(files: &'a Snapshot, id: &str) -> BTreeMap<&'a PathBuf, &'a Entry> {
    files
        .iter()
        .filter(|(path, _)| {
            let name = path.file_name().unwrap().to_string_lossy();
            path.starts_with("codex") && name.starts_with("rollout-") && name.contains(id)
        })
        .collect()
}

/// Whether `row` is the `threads` row of session `id`, not one that only mentions it. A fork's row
/// matches its source too. `id` is the first column; if that changes, `assert_gone` fails.
fn is_thread_row(table: &str, row: &str, id: &str) -> bool {
    table.ends_with(": threads") && row.starts_with(&format!("'{id}',"))
}

#[test]
fn thread_row_belongs_to_its_first_column() {
    let fork = "'fork','source'";
    assert!(is_thread_row("db: threads", fork, "fork"));
    assert!(!is_thread_row("db: threads", fork, "source"));
    assert!(!is_thread_row("db: thread_items", fork, "fork"));
}

/// The only tables that may keep rows of a deleted session. Codex cleans them in the background
/// and sometimes exits first.
const LEFTOVERS: [&str; 2] = [
    "turn_metadata_1.sqlite: turns",
    "turn_metadata_1.sqlite: facts",
];

/// Whether `command` on the sessions `ids` may have `kind` (added, changed, removed) `path`.
fn expected(command: &str, kind: &str, path: &Path, ids: &[&str]) -> bool {
    let name = path.file_name().unwrap().to_string_lossy();
    // SQLite's own files. The rows are compared separately.
    if path.starts_with("sqlite") || path.starts_with("custom-sqlite") {
        return name.ends_with(".sqlite-shm")
            || name.ends_with(".sqlite-wal")
            || name.ends_with(".sqlite") && kind == "changed";
    }
    // Codex's log about its Windows sandbox. One file per day.
    if path.starts_with("codex/.sandbox") {
        return name.starts_with("sandbox.") && name.ends_with(".log") && kind != "removed";
    }
    // Helper scripts of one Codex process. A later process removes them if it could not.
    if path.starts_with("codex/tmp/arg0-windows") {
        return true;
    }
    // Stale locks. Codex also removes those of other sessions that no process has open.
    if path.starts_with("codex/thread-writer-locks") {
        return kind == "removed" && name.strip_suffix(".lock").is_some_and(is_session_id);
    }
    // The names of all sessions. `check` and `assert_gone` compare its lines.
    if path == Path::new("codex/session_index.jsonl") {
        return command == "delete" && kind == "changed";
    }
    let rollout = (path.starts_with("codex/sessions")
        || path.starts_with("codex/archived_sessions"))
        && name.starts_with("rollout-")
        && ids.iter().any(|id| name.contains(id));
    match command {
        "delete" => rollout && kind == "removed",
        // The turn that caused the refusal ends in the meantime.
        "refused delete" => rollout && kind == "changed",
        // The file moves. The first archive also creates the folder.
        _ => {
            rollout && kind != "changed"
                || path == Path::new("codex/archived_sessions") && kind == "added"
        }
    }
}

#[test]
fn only_known_changes_are_expected() {
    let id = "00000000-0000-4000-8000-00000000000a";
    let other = "00000000-0000-4000-8000-00000000000b";
    let rollout = format!("codex/sessions/2026/01/01/rollout-time-{id}.jsonl");
    let archived = format!("codex/archived_sessions/rollout-time-{id}.jsonl");
    let foreign = rollout.replace(id, other);
    let lock = format!("codex/thread-writer-locks/{other}.lock");
    for (command, kind, path, allowed) in [
        ("delete", "removed", rollout.as_str(), true),
        ("delete", "changed", &rollout, false),
        ("delete", "removed", &foreign, false),
        ("refused delete", "changed", &rollout, true),
        ("refused delete", "removed", &rollout, false),
        ("archive", "added", &archived, true),
        ("archive", "added", "codex/archived_sessions", true),
        ("delete", "removed", "codex/archived_sessions", false),
        ("delete", "removed", &lock, true),
        ("delete", "added", &lock, false),
        ("delete", "removed", "codex/thread-writer-locks", false),
        ("delete", "removed", "sqlite/state_5.sqlite-wal", true),
        ("delete", "changed", "sqlite/state_5.sqlite", true),
        ("delete", "removed", "sqlite/state_5.sqlite", false),
        ("delete", "changed", "codex/.sandbox/sandbox.x.log", true),
        ("delete", "changed", "codex/config.toml", false),
        ("delete", "changed", "codex/history.jsonl", false),
        ("delete", "changed", "codex/session_index.jsonl", true),
        ("delete", "removed", "codex/session_index.jsonl", false),
        ("archive", "changed", "codex/session_index.jsonl", false),
        ("delete", "added", "project/one/file", false),
        ("delete", "removed", "temp/file", false),
    ] {
        assert_eq!(
            expected(command, kind, Path::new(path), &[id]),
            allowed,
            "{command}: {kind} {path}"
        );
    }
}

struct State {
    files: Snapshot,
    /// In the order of `Lab::sessions`.
    rows: Vec<Rows>,
    /// Lines of `codex/session_index.jsonl`, which only interactive sessions get.
    index: Vec<String>,
}

impl State {
    fn index_of(&self, id: &str) -> Vec<&String> {
        self.index.iter().filter(|line| line.contains(id)).collect()
    }
}

struct Lab {
    sandbox: Sandbox,
    mock: mock::Mock,
    bodies: Arc<Mutex<Vec<String>>>,
    sessions: Vec<Session>,
    driver: Driver,
}

impl Lab {
    /// `top` goes first in config.toml.
    fn new(
        top: impl Fn(&Sandbox) -> String,
        reply: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self::within(Sandbox::new().unwrap(), top, reply)
    }

    fn within(
        sandbox: Sandbox,
        top: impl Fn(&Sandbox) -> String,
        reply: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        crate::version("codex");
        for folder in ["one", "two"] {
            fs::create_dir(sandbox.root().join("project").join(folder)).unwrap();
        }
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&bodies);
        let mock = mock::Mock::start_with(move |body| {
            log.lock().unwrap().push(body.to_owned());
            reply(body)
        })
        .unwrap();
        crate::configure_codex_mock(&sandbox, &mock);
        let config = sandbox.root().join("codex/config.toml");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(&config, top(&sandbox) + &text).unwrap();
        Self {
            sandbox,
            mock,
            bodies,
            sessions: Vec::new(),
            driver: Driver::Executor,
        }
    }

    /// Sessions A and B in one folder, C in another.
    fn trio(top: impl Fn(&Sandbox) -> String) -> Self {
        let mut lab = Self::new(top, |_| None);
        lab.create("A", "one", &[]);
        lab.create("B", "one", &[]);
        lab.create("C", "two", &[]);
        lab.isolated();
        lab
    }

    fn codex(&self, folder: &Path, args: &[&str]) -> process::RunOutput {
        println!("\ncommand: codex {args:?}\nin: {}", folder.display());
        let output = process::run_in(
            &self.sandbox,
            folder,
            "codex",
            args,
            Duration::from_secs(90),
            &[("MASKL_MOCK_API_KEY", "mock-key")],
        )
        .unwrap();
        println!(
            "exit: {} (timeout: {})\nstdout:\n{}\nstderr:\n{}",
            output.status,
            output.timed_out,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.timed_out);
        output
    }

    fn exec(&self, folder: &Path, args: &[&str]) -> process::RunOutput {
        let mut all = vec!["exec", "--skip-git-repo-check", "--sandbox", "read-only"];
        all.extend(args);
        self.codex(folder, &all)
    }

    fn create(&mut self, label: &str, folder: &str, args: &[&str]) -> Vec<(String, PathBuf)> {
        self.record(label, folder, |lab, folder, prompt| {
            let mut all = args.to_vec();
            all.push(prompt);
            assert_answered(&lab.exec(folder, &all));
        })
    }

    /// Records the thread that got the prompt given to `run`. Returns every new thread.
    fn record(
        &mut self,
        label: &str,
        folder: &str,
        run: impl FnOnce(&Self, &Path, &str),
    ) -> Vec<(String, PathBuf)> {
        let folder = self.sandbox.root().join("project").join(folder);
        let marker = format!("marker-{label}-{:016x}", RandomState::new().hash_one(label));
        let prompt = format!("Session {marker}");
        let before = snapshot(self.sandbox.root()).unwrap();
        run(self, &folder, &prompt);
        let after = snapshot(self.sandbox.root()).unwrap();
        print_diff(&format!("session {label}"), &before, &after);
        let added: Vec<_> = diff(&before, &after)
            .added
            .into_iter()
            .filter(|path| {
                path.starts_with("codex/sessions") && path.extension().is_some_and(|e| e == "jsonl")
            })
            .map(|path| {
                let stem = path.file_stem().unwrap().to_str().unwrap();
                let id = stem[stem.len() - 36..].to_owned();
                assert!(is_session_id(&id), "unexpected rollout {path:?}");
                (id, path)
            })
            .collect();
        let own: Vec<_> = added
            .iter()
            .filter(|(_, path)| {
                // A side chat may start with a copy of its parent.
                let text = self.read(path);
                let header: serde_json::Value =
                    serde_json::from_str(text.lines().next().unwrap()).unwrap();
                let source = &header["payload"]["forked_from_id"];
                let new_fork = added.iter().any(|(id, _)| source == id.as_str());
                text.contains(&prompt) && !text.contains(SIDE_PROMPT) && !new_fork
            })
            .collect();
        let [(id, _)] = own.as_slice() else {
            panic!("expected one new rollout with the prompt, found {own:?}");
        };
        self.add(label, id.clone(), marker, folder);
        added
    }

    /// Types `lines` into one interactive session, waiting for the answer to each, then `/exit`.
    fn terminal(&self, folder: &Path, lines: &[&str]) {
        self.terminal_before_exit(folder, lines, || {});
    }

    fn terminal_before_exit(&self, folder: &Path, lines: &[&str], before_exit: impl FnOnce()) {
        let mut before_exit = Some(before_exit);
        let args = ["--no-daemon", "--sandbox", "read-only"];
        println!(
            "\ninteractive: codex {args:?}\nin: {}\ntyped: {lines:?}",
            folder.display()
        );
        // Each line takes three steps: type it, press Enter, wait.
        let (mut step, mut mark, mut since, mut retries) = (0, 0, Instant::now(), 0);
        let output = process::run_terminal(
            &self.sandbox,
            folder,
            "codex",
            &args,
            Duration::from_secs(150),
            &[("MASKL_MOCK_API_KEY", "mock-key")],
            |screen| {
                let waited = |seconds| since.elapsed() >= Duration::from_secs(seconds);
                let line = lines.get(step / 3).copied();
                let keys = match (step % 3, line) {
                    _ if step / 3 > lines.len() => None,
                    // A key, not a prompt: only wait for its effect.
                    (1 | 2, Some(LEAVE_SIDE)) => waited(2).then_some(""),
                    (0, _) => (waited(1) && screen.contains("AskCodextodoanything"))
                        .then_some(line.unwrap_or("/exit")),
                    // Enter is sent alone, once the text shows, so that it is not taken for a paste.
                    (1, _) => {
                        let typed = line.unwrap_or("/exit").replace(' ', "");
                        let shown = screen.get(mark..).is_some_and(|new| new.contains(&typed));
                        (waited(1) && shown || waited(3)).then_some("\r")
                    }
                    // Goes on without an answer too, so that the session always ends by itself.
                    (_, Some(line)) => {
                        let sent = self.sent(line.trim_start_matches("/side "));
                        // Enter can be lost, and the next line must not join this one.
                        if !sent && waited(5 * (retries + 1)) && !waited(30) {
                            retries += 1;
                            return Some("\r".to_owned());
                        }
                        (waited(8) && sent || waited(30)).then_some("")
                    }
                    // The first Enter may only have picked the command from the menu.
                    (_, None) => waited(5).then_some("\r"),
                }?;
                if step == lines.len() * 3 {
                    before_exit.take().unwrap()();
                }
                (step, mark, since, retries) = (step + 1, screen.len(), Instant::now(), 0);
                Some(keys.to_owned())
            },
        )
        .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let shown = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let skip = shown.chars().count().saturating_sub(6000);
        println!(
            "exit: {} (timeout: {}, step: {step})\nend of the terminal output:\n{}",
            output.status,
            output.timed_out,
            shown.chars().skip(skip).collect::<String>()
        );
        assert!(!output.timed_out, "stopped in step {step}");
        assert!(output.status.success());
    }

    fn add(&mut self, label: &str, id: String, marker: String, folder: PathBuf) {
        println!("\nsession {label}: {id}");
        self.sessions.push(Session {
            label: label.to_owned(),
            id,
            marker,
            folder,
        });
    }

    fn read(&self, path: &Path) -> String {
        String::from_utf8_lossy(&fs::read(self.sandbox.root().join(path)).unwrap()).into_owned()
    }

    /// Nothing may have reached the real home, including sessions that are gone.
    fn isolated(&self) {
        let ids: Vec<_> = self.sessions.iter().map(|s| s.id.as_str()).collect();
        let files = snapshot(self.sandbox.root()).unwrap();
        crate::assert_isolated(&self.sandbox, &files, &ids);
    }

    fn state(&self) -> State {
        let files = snapshot(self.sandbox.root()).unwrap();
        let groups: Vec<_> = self
            .sessions
            .iter()
            .map(|s| [s.id.as_str(), s.marker.as_str()])
            .collect();
        let mut all = vec![Rows::new(); groups.len()];
        for path in files.keys() {
            if path.extension().is_some_and(|e| e == "sqlite") {
                let found = rows(
                    &self.sandbox.root().join(path),
                    &path.to_string_lossy(),
                    &groups,
                );
                for (all, found) in all.iter_mut().zip(found) {
                    all.extend(found);
                }
            }
        }
        let index = Path::new("codex/session_index.jsonl");
        let index = if files.contains_key(index) {
            self.read(index).lines().map(str::to_owned).collect()
        } else {
            Vec::new()
        };
        State {
            files,
            rows: all,
            index,
        }
    }

    /// Runs `command` on one session of this sandbox, always by UUID.
    fn act(&self, command: &str, session: usize) -> process::RunOutput {
        let session = &self.sessions[session];
        assert!(is_session_id(&session.id));
        // `--no-daemon` is a root option: the subcommands reject it after their name.
        let mut args = vec!["--no-daemon", command];
        if command == "delete" {
            args.push("--force");
        }
        args.push(&session.id);
        self.codex(&session.folder, &args)
    }

    /// Runs `command` on `affected[0]`, reports the changes and requires every session outside
    /// `affected` to be untouched.
    fn step(&self, command: &str, affected: &[usize]) -> (process::RunOutput, State, State) {
        let before = self.state();
        let output = self.act(command, affected[0]);
        let after = self.state();
        self.report(command, affected, &before, &after);
        (output, before, after)
    }

    fn report(&self, command: &str, affected: &[usize], before: &State, after: &State) {
        self.show(command, affected, before, after);
        self.check(command, affected, before, after);
    }

    fn show(&self, command: &str, affected: &[usize], before: &State, after: &State) {
        let title = format!("{command} {}", self.sessions[affected[0]].label);
        print_diff(&title, &before.files, &after.files);
        println!("\n== {title}: rows (session | table | before | after)");
        for (n, session) in self.sessions.iter().enumerate() {
            let tables: BTreeSet<_> = before.rows[n].keys().chain(after.rows[n].keys()).collect();
            for table in tables {
                let count = |state: &State| state.rows[n].get(table).map_or(0, Vec::len);
                println!(
                    "  {} | {table} | {} | {}",
                    session.label,
                    count(before),
                    count(after)
                );
            }
        }
        let root = self.sandbox.root();
        for &n in affected {
            let session = &self.sessions[n];
            for (what, needle) in [("ID", &session.id), ("marker", &session.marker)] {
                print_list(
                    &format!("{title}: files with the {what} of {}", session.label),
                    mentions(root, &after.files, needle),
                );
            }
        }
        for (when, state) in [("before", before), ("after", after)] {
            print_list(
                &format!("{title}: session_index.jsonl {when}"),
                &state.index,
            );
        }
        self.show_history(&title, affected);
    }

    /// Prints each `history.jsonl` line with an ID or marker. The prompts are the test's own.
    fn show_history(&self, title: &str, affected: &[usize]) {
        let Ok(text) = fs::read_to_string(self.sandbox.root().join("codex/history.jsonl")) else {
            return println!("\ncodex/history.jsonl: not produced");
        };
        println!("\ncodex/history.jsonl: {} line(s)", text.lines().count());
        for &n in affected {
            let Session {
                label, id, marker, ..
            } = &self.sessions[n];
            print_list(
                &format!("{title}: history.jsonl lines of {label} (has ID, has marker, line)"),
                text.lines()
                    .map(|line| {
                        (
                            line.contains(id.as_str()),
                            line.contains(marker.as_str()),
                            line,
                        )
                    })
                    .filter(|(id, marker, _)| *id || *marker),
            );
        }
    }

    /// Fails on every change that is not known to belong to `command`.
    fn check(&self, command: &str, affected: &[usize], before: &State, after: &State) {
        let ids: Vec<_> = affected
            .iter()
            .map(|&n| self.sessions[n].id.as_str())
            .collect();
        let changes = diff(&before.files, &after.files);
        let unexpected: Vec<_> = [
            ("added", changes.added),
            ("changed", changes.changed),
            ("removed", changes.removed),
        ]
        .into_iter()
        .flat_map(|(kind, paths)| paths.into_iter().map(move |path| (kind, path)))
        .filter(|(kind, path)| !expected(command, kind, path, &ids))
        .collect();
        assert!(unexpected.is_empty(), "{command}: {unexpected:?}");
        let others = |state: &State| {
            let mut lines = state.index.clone();
            lines.retain(|line| !ids.iter().any(|id| line.contains(id)));
            lines
        };
        assert_eq!(others(before), others(after), "session_index.jsonl");
        for n in 0..self.sessions.len() {
            if !affected.contains(&n) {
                self.assert_untouched(n, affected, before, after);
            }
        }
    }

    /// Ignores only the `threads` rows that belong to `affected`.
    fn assert_untouched(&self, n: usize, affected: &[usize], before: &State, after: &State) {
        let Session { label, id, .. } = &self.sessions[n];
        assert_eq!(
            rollouts(&before.files, id),
            rollouts(&after.files, id),
            "rollout of {label}"
        );
        assert_eq!(before.index_of(id), after.index_of(id), "name of {label}");
        for table in before.rows[n].keys() {
            let kept = |state: &State| {
                let mut rows = state.rows[n].get(table).cloned().unwrap_or_default();
                rows.retain(|row| {
                    !affected.iter().any(|&a| {
                        let id = &self.sessions[a].id;
                        // A side chat's log lines can name its parent too, and go with the chat.
                        is_thread_row(table, row, id)
                            || table.ends_with(": logs") && row.contains(id)
                    })
                });
                rows
            };
            let (rows, now) = (kept(before), kept(after));
            if table.ends_with(": logs") {
                // The command may log about other sessions, but may not remove their lines.
                assert!(rows.iter().all(|row| now.contains(row)), "{label}: {table}");
            } else {
                assert!(rows == now, "rows of {label} changed in {table}");
            }
        }
    }

    fn assert_gone(&self, n: usize, before: &State, after: &State) {
        let Session { label, id, .. } = &self.sessions[n];
        assert!(rollouts(&after.files, id).is_empty(), "rollout of {label}");
        assert!(after.index_of(id).is_empty(), "name of {label}");
        let mut tables = before.rows[n].iter();
        assert!(
            tables.any(|(table, rows)| rows.iter().any(|row| is_thread_row(table, row, id))),
            "{label} had no row, so this proves nothing"
        );
        let mut left = after.rows[n].keys().cloned().collect::<Vec<_>>();
        left.retain(|table| !LEFTOVERS.iter().any(|known| table.ends_with(known)));
        assert!(left.is_empty(), "{label} still has rows in {left:?}");
    }

    /// If the delete that led to `after` left rows, records whether a second delete or a later run
    /// removes them.
    fn follow_leftovers(&self, affected: &[usize], after: &State) {
        if affected.iter().all(|&n| after.rows[n].is_empty()) {
            return println!("\nleftover rows: none, so no second delete");
        }
        let (output, _, _) = self.step("delete", affected);
        println!("\nleftover rows: second delete: {}", output.status);
        let folder = &self.sessions[affected[0]].folder;
        assert_answered(&self.exec(folder, &["Later run."]));
        let state = self.state();
        for &n in affected {
            print_list(
                &format!(
                    "leftover rows of {} after a later run (table, rows)",
                    self.sessions[n].label
                ),
                state.rows[n]
                    .iter()
                    .map(|(table, rows)| (table, rows.len())),
            );
        }
    }

    /// Deletes `affected[0]` and requires all of `affected` to be gone.
    fn delete(&self, affected: &[usize]) {
        let (output, before, after) = self.step("delete", affected);
        assert!(output.status.success());
        for &n in affected {
            self.assert_gone(n, &before, &after);
        }
        self.follow_leftovers(affected, &after);
    }

    /// Lets MASKL plan the deletion of these sessions and, depending on `mode`, carry it out.
    fn executor(&self, mode: Mode, sessions: &[usize]) -> Answer {
        let ids: Vec<_> = sessions
            .iter()
            .map(|&n| self.sessions[n].id.as_str())
            .collect();
        executor::run(&self.sandbox, self.driver, "codex", &ids, mode, &[])
    }

    /// Selects `sessions` in MASKL and requires exactly `affected` to be gone.
    fn execute(&self, sessions: &[usize], affected: &[usize]) {
        let before = self.state();
        let answer = self.executor(Mode::Execute, sessions);
        let after = self.state();
        self.report("delete", affected, &before, &after);
        answer.assert_deleted(sessions.len());
        for &n in affected {
            self.assert_gone(n, &before, &after);
        }
    }

    fn resume(&self, n: usize, prompt: &str) -> process::RunOutput {
        let session = &self.sessions[n];
        self.bodies.lock().unwrap().clear();
        self.exec(&session.folder, &["resume", &session.id, prompt])
    }

    fn sent(&self, marker: &str) -> bool {
        let bodies = self.bodies.lock().unwrap();
        bodies.iter().any(|body| body.contains(marker))
    }

    fn assert_resumes(&self, n: usize) {
        assert_answered(&self.resume(n, "Continue."));
        assert!(
            self.sent(&self.sessions[n].marker),
            "the earlier conversation was not loaded"
        );
    }

    /// The last step of every case.
    fn finish(&self) {
        println!("\nmock requests: {:?}", self.mock.requests());
        self.isolated();
    }
}

fn assert_answered(output: &process::RunOutput) {
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Hello from mock."));
}

/// Starts the prompt of every side chat and occurs nowhere else.
const SIDE_PROMPT: &str = "Side marker-";

/// F12, set as the key back to the main conversation, because a side chat refuses `/exit`. The
/// default, Ctrl+/, depends on the keyboard layout.
const LEAVE_SIDE: &str = "\x1b[24~";

/// Answers the interactive folder question in advance, in the sandbox only.
fn trust(sandbox: &Sandbox) -> String {
    let folders = ["one", "two"].map(|name| {
        let folder = sandbox.root().join("project").join(name);
        format!("'{}' = {{ trust_level = \"trusted\" }}", folder.display())
    });
    format!("projects = {{ {} }}\n", folders.join(", "))
}

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;

#[test]
#[ignore]
fn codex_single_session_delete() {
    let lab = Lab::trio(|_| String::new());
    // The plan's spelling. It must fail without touching A.
    let before = lab.state();
    let session = &lab.sessions[A];
    let output = lab.codex(
        &session.folder,
        &["delete", "--force", "--no-daemon", &session.id],
    );
    assert!(!output.status.success(), "the subcommand took --no-daemon");
    lab.assert_untouched(A, &[], &before, &lab.state());

    lab.delete(&[A]);
    lab.assert_resumes(B);
    lab.assert_resumes(C);
    let before = lab.state();
    let output = lab.resume(A, "Continue.");
    print_diff("resume A", &before.files, &lab.state().files);
    println!("resume of deleted A: {}", output.status);
    assert!(!lab.sent(&session.marker), "deleted conversation was sent");
    lab.finish();
}

#[test]
#[ignore]
fn codex_archive_unarchive_delete() {
    let lab = Lab::trio(|_| String::new());
    let id = &lab.sessions[A].id;
    let assert_in = |state: &State, folder: &str| {
        let files = rollouts(&state.files, id);
        assert!(!files.is_empty() && files.keys().all(|path| path.starts_with(folder)));
    };
    let (output, before, archived) = lab.step("archive", &[A]);
    assert!(output.status.success());
    assert_in(&archived, "codex/archived_sessions");
    let (output, _, active) = lab.step("unarchive", &[A]);
    assert!(output.status.success());
    assert_in(&active, "codex/sessions");
    let content = |state: &State| {
        let files = rollouts(&state.files, id);
        files.values().map(|e| format!("{e:?}")).collect::<Vec<_>>()
    };
    assert_eq!(content(&before), content(&active));
    lab.assert_resumes(A);

    let (output, _, archived) = lab.step("archive", &[A]);
    assert!(output.status.success());
    assert_in(&archived, "codex/archived_sessions");
    lab.delete(&[A]);
    lab.assert_resumes(B);
    lab.assert_resumes(C);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_missing_rollout() {
    let lab = Lab::trio(|_| String::new());
    let files = snapshot(lab.sandbox.root()).unwrap();
    let paths = rollouts(&files, &lab.sessions[A].id);
    assert!(!paths.is_empty());
    for path in paths.keys() {
        let (full, metadata) = inside(&lab.sandbox, path).unwrap();
        assert!(metadata.is_file());
        fs::remove_file(full).unwrap();
    }
    let (output, before, after) = lab.step("delete", &[A]);
    println!("delete with a missing rollout: {}", output.status);
    if output.status.success() {
        lab.assert_gone(A, &before, &after);
        lab.follow_leftovers(&[A], &after);
    }
    lab.assert_resumes(B);
    lab.assert_resumes(C);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_custom_sqlite_home() {
    let lab = Lab::trio(|sandbox| {
        let folder = sandbox.root().join("custom-sqlite");
        fs::create_dir(&folder).unwrap();
        format!("sqlite_home = '{}'\n", folder.display())
    });
    let files = snapshot(lab.sandbox.root()).unwrap();
    let databases: Vec<_> = files
        .keys()
        .filter(|path| path.extension().is_some_and(|e| e == "sqlite"))
        .collect();
    print_list("databases", &databases);
    assert!(!databases.is_empty());
    // The setting wins over the harness's CODEX_SQLITE_HOME.
    assert!(databases.iter().all(|p| p.starts_with("custom-sqlite")));
    lab.delete(&[A]);
    lab.assert_resumes(B);
    lab.assert_resumes(C);
    lab.finish();
}

/// C's project folder is gone. MASKL deletes C; D, from the same folder, stays.
#[test]
#[ignore]
fn codex_executor_deletes_a_session_without_its_folder() {
    let mut lab = Lab::trio(|_| String::new());
    lab.create("D", "two", &[]);
    lab.isolated();
    let folder = lab.sessions[C].folder.clone();
    let gone = lab.sandbox.guard().check(&folder).unwrap();
    fs::remove_dir_all(gone).unwrap();
    lab.execute(&[C], &[C]);
    assert!(!folder.exists(), "the project folder came back");
    lab.assert_resumes(A);
    lab.assert_resumes(B);
    // Only to resume D: Codex starts in that folder.
    fs::create_dir(&folder).unwrap();
    lab.assert_resumes(3);
    lab.finish();
}

/// The Codex home and the project folder have spaces and Unicode in their paths.
#[test]
#[ignore]
fn codex_executor_handles_spaces_and_unicode() {
    let sandbox = Sandbox::named(" š č 東 ").unwrap();
    let mut lab = Lab::within(sandbox, |_| String::new(), |_| None);
    let name = "my project š č 東";
    fs::create_dir(lab.sandbox.root().join("project").join(name)).unwrap();
    lab.create("A", name, &[]);
    lab.create("B", name, &[]);
    lab.isolated();
    let home = lab.sandbox.root().join("codex");
    for path in [&home, &lab.sessions[A].folder] {
        let path = path.to_str().unwrap();
        assert!(path.contains(" š č 東 "), "{path}");
    }
    let id = &lab.sessions[A].id;
    let content = |state: &State| {
        let files = rollouts(&state.files, id);
        files.values().map(|e| format!("{e:?}")).collect::<Vec<_>>()
    };
    let mut before = lab.state();
    for (mode, status, folder) in [
        (Mode::Archive, "Archived", "codex/archived_sessions"),
        (Mode::Unarchive, "Unarchived", "codex/sessions"),
    ] {
        let answer = lab.executor(mode, &[A]);
        let after = lab.state();
        lab.report("archive", &[A], &before, &after);
        answer.assert_all(status, 1);
        let files = rollouts(&after.files, id);
        assert!(!files.is_empty() && files.keys().all(|path| path.starts_with(folder)));
        assert_eq!(content(&before), content(&after));
        before = after;
    }
    lab.assert_resumes(A);
    lab.execute(&[A], &[A]);
    lab.assert_resumes(B);
    lab.finish();
}

/// Makes the session delegate to a child, and that child to a grandchild. Asks for no other tool.
fn delegate(body: &str) -> Option<String> {
    const NAMESPACE: &str = "multi_agent_v1";
    if !body.contains(r#""spawn_agent""#) {
        return None;
    }
    let (role, next) = [("Session", "Child"), ("Child", "Grandchild")]
        .into_iter()
        .find(|(role, _)| body.contains(&format!("{role} marker-")))?;
    let start = body.find(&format!("{role} marker-"))? + role.len() + 1;
    let marker = body.get(start..start + "marker-P-0123456789abcdef".len())?;
    let (spawn, wait) = (format!("call_spawn_{role}"), format!("call_wait_{role}"));
    if !body.contains(&spawn) {
        let input = format!(r#"{{"message":"{next} {marker}"}}"#);
        return Some(mock::function_call(
            &spawn,
            NAMESPACE,
            "spawn_agent",
            &input,
        ));
    }
    if body.contains(&wait) {
        return None;
    }
    // The spawn result is JSON inside a JSON string.
    let (_, rest) = body.split_once(r#"agent_id\":\""#)?;
    let id = rest.get(..36).filter(|id| is_session_id(id))?;
    let input = format!(r#"{{"targets":["{id}"],"timeout_ms":60000}}"#);
    Some(mock::function_call(&wait, NAMESPACE, "wait_agent", &input))
}

#[test]
fn delegate_spawns_then_waits() {
    let marker = "marker-P-0123456789abcdef";
    let id = "00000000-0000-4000-8000-00000000000a";
    let tools = r#""name":"spawn_agent""#;
    let session = format!("{tools} Session {marker}");
    assert!(delegate(&format!("Session {marker}")).is_none());
    assert!(delegate(&format!("{tools} Grandchild {marker}")).is_none());
    assert!(
        delegate(&session)
            .unwrap()
            .contains(&format!("Child {marker}"))
    );
    let spawned = format!(r#"{session} call_spawn_Session Child {marker} {{\"agent_id\":\"{id}\""#);
    let wait = delegate(&spawned).unwrap();
    assert!(wait.contains("wait_agent") && wait.contains(id));
    assert!(delegate(&format!("{spawned} call_wait_Session")).is_none());
}

/// P with a child and a grandchild (0 to 2), then B (3), which has relatives of its own.
fn nested() -> Lab {
    let mut lab = Lab::new(|_| "agents.max_depth = 2\n".to_owned(), delegate);
    let threads = lab.create("P", "one", &[]);
    let Session { marker, folder, .. } = &lab.sessions[0];
    let (marker, folder) = (marker.clone(), folder.clone());
    for role in ["Child", "Grandchild"] {
        let marker = format!("{role} {marker}");
        // A parent's rollout quotes the prompt it sent, and the parent is already known.
        let own: Vec<_> = threads
            .iter()
            .filter(|(id, path)| {
                lab.sessions.iter().all(|s| s.id != *id) && lab.read(path).contains(&marker)
            })
            .collect();
        let [(id, _)] = own.as_slice() else {
            panic!("not produced: {role}, rollouts {threads:?}");
        };
        let id = id.clone();
        lab.add(role, id, marker, folder.clone());
    }
    // Not a relative of P. It delegates too, so its own children must also survive.
    let others = lab.create("B", "one", &[]);
    let known: Vec<_> = lab.sessions.iter().map(|s| s.id.clone()).collect();
    for (id, _) in others.into_iter().filter(|(id, _)| !known.contains(id)) {
        lab.add("agent of B", id.clone(), id, folder.clone());
    }
    lab.isolated();
    let edges = lab.state().rows[0]
        .iter()
        .filter(|(table, _)| table.ends_with(": thread_spawn_edges"))
        .flat_map(|(_, rows)| rows.clone())
        .collect::<Vec<_>>();
    print_list("spawn edges of P", edges);
    lab
}

#[test]
#[ignore]
fn codex_executor_deletes_one_and_many() {
    deletes_one_and_many(Driver::Executor);
}

#[test]
#[ignore]
fn codex_gui_deletes_one_and_many() {
    deletes_one_and_many(Driver::Window);
}

fn deletes_one_and_many(driver: Driver) {
    let mut lab = Lab::trio(|_| String::new());
    lab.driver = driver;
    lab.create("D", "two", &[]);
    lab.execute(&[A], &[A]);
    lab.execute(&[B, 3], &[B, 3]);
    lab.assert_resumes(C);
    lab.finish();
}

#[test]
#[ignore]
fn codex_executor_deletes_nested_subagents() {
    let lab = nested();
    lab.execute(&[0], &[0, 1, 2]);
    lab.assert_resumes(3);
    lab.finish();
}

/// The preview is blocked if the path in Codex's database does not match the session file.
#[test]
#[ignore]
fn codex_executor_deletes_an_archived_session() {
    let lab = Lab::trio(|_| String::new());
    for command in ["archive", "unarchive", "archive"] {
        let (output, _, _) = lab.step(command, &[A]);
        assert!(output.status.success());
        let answer = lab.executor(Mode::Preview, &[A]);
        assert!(answer.blocked.is_empty(), "after {command}: {answer:?}");
    }
    lab.execute(&[A], &[A]);
    lab.assert_resumes(B);
    lab.assert_resumes(C);
    lab.finish();
}

/// A is closed in the preview and open when its turn comes.
#[test]
#[ignore]
fn codex_executor_skips_a_locked_session() {
    let held = Arc::new(AtomicBool::new(false));
    let holding = Arc::clone(&held);
    let mut lab = Lab::new(
        |_| String::new(),
        move |body| {
            if body.contains("Hold the session.") && !holding.swap(true, Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(40));
            }
            None
        },
    );
    lab.create("A", "one", &[]);
    lab.create("B", "one", &[]);
    lab.isolated();
    let before = lab.state();
    let answer = thread::scope(|scope| {
        let pause = || thread::sleep(Duration::from_millis(50));
        let executor = scope.spawn(|| lab.executor(Mode::Wait, &[A, B]));
        while !executor::is_planned(&lab.sandbox) {
            assert!(!executor.is_finished(), "the executor made no plan");
            pause();
        }
        let run = scope.spawn(|| lab.resume(A, "Hold the session."));
        while !held.load(Ordering::Relaxed) {
            assert!(!run.is_finished(), "the session never reached the mock");
            pause();
        }
        executor::go(&lab.sandbox);
        assert_answered(&run.join().unwrap());
        executor.join().unwrap()
    });
    let after = lab.state();
    lab.show("delete", &[B], &before, &after);
    let [[_, first, reason], [_, second, _]] = answer.results.as_slice() else {
        panic!("expected two results: {answer:?}");
    };
    assert_eq!([first, second], ["Skipped", "Deleted"], "{answer:?}");
    assert!(reason.contains("it is open"), "{reason}");
    assert!(!rollouts(&after.files, &lab.sessions[A].id).is_empty());
    lab.assert_gone(B, &before, &after);
    lab.assert_resumes(A);
    // Closed again, it can go.
    lab.execute(&[A], &[A]);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_nested_subagents() {
    let lab = nested();
    lab.delete(&[0, 1, 2]);
    lab.assert_resumes(3);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_forked_subagent() {
    const CHILD_PROMPT: &str = "Forked child proof.";
    let spawned = AtomicBool::new(false);
    let mut lab = Lab::new(
        |_| "agents.max_depth = 1\n".to_owned(),
        move |body| {
            if !body.contains(r#""spawn_agent""#) || !body.contains("Session marker-P-") {
                return None;
            }
            if !spawned.swap(true, Ordering::Relaxed) {
                return Some(mock::function_call(
                    "call_spawn_fork",
                    "multi_agent_v1",
                    "spawn_agent",
                    &format!(r#"{{"message":"{CHILD_PROMPT}","fork_context":true}}"#),
                ));
            }
            if body.contains("call_wait_fork") {
                return None;
            }
            let (_, rest) = body.split_once(r#"agent_id\":\""#)?;
            let id = rest.get(..36).filter(|id| is_session_id(id))?;
            Some(mock::function_call(
                "call_wait_fork",
                "multi_agent_v1",
                "wait_agent",
                &format!(r#"{{"targets":["{id}"],"timeout_ms":60000}}"#),
            ))
        },
    );
    let threads = lab.create("P", "one", &[]);
    let parent = &lab.sessions[0];
    let children: Vec<_> = threads.iter().filter(|(id, _)| *id != parent.id).collect();
    let [(id, path)] = children.as_slice() else {
        panic!("expected one forked child, found {threads:?}");
    };
    let text = lab.read(path);
    let header: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let payload = &header["payload"];
    assert_eq!(header["type"], "session_meta");
    assert_eq!(payload["id"], id.as_str());
    assert_eq!(payload["forked_from_id"], parent.id.as_str());
    let nested = &payload["source"]["subagent"]["thread_spawn"]["parent_thread_id"];
    let direct = &payload["parent_thread_id"];
    assert!(nested == parent.id.as_str() || direct == parent.id.as_str());
    for link in [nested, direct] {
        assert!(link.is_null() || link == parent.id.as_str());
    }
    println!("forked child {id}: parent and fork source {}", parent.id);
    lab.add(
        "forked child",
        id.clone(),
        CHILD_PROMPT.into(),
        parent.folder.clone(),
    );
    lab.create("B", "two", &[]);
    lab.isolated();
    let before = lab.state();
    let output = lab.act("delete", 0);
    let after = lab.state();
    if output.status.success() {
        lab.report("delete", &[0, 1], &before, &after);
        lab.assert_gone(0, &before, &after);
        lab.assert_gone(1, &before, &after);
        lab.follow_leftovers(&[0, 1], &after);
    } else {
        lab.report("refused delete", &[0, 1], &before, &after);
        lab.assert_untouched(0, &[], &before, &after);
        lab.assert_untouched(1, &[], &before, &after);
        println!("trying child first, then parent");
        lab.delete(&[1]);
        lab.delete(&[0]);
    }
    lab.assert_resumes(2);
    lab.finish();
}

#[test]
#[ignore]
fn codex_dump_open_writer_lock() {
    let mut lab = Lab::new(trust, |_| None);
    let dump = |lab: &Lab, folder: &Path, id: &str| {
        let output = process::run_in(
            &lab.sandbox,
            folder,
            "maskl",
            &["--dump"],
            Duration::from_secs(30),
            &[],
        )
        .unwrap();
        assert!(!output.timed_out && output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let prefix = format!("session {id}: ");
        let lines: Vec<_> = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix(&prefix))
            .collect();
        let [line] = lines.as_slice() else {
            panic!("expected one dump line for sandbox session {id}");
        };
        let state = line.split(',').next().unwrap();
        println!("sandbox session {id}: {state}");
        state.to_owned()
    };
    let mut open_id = None;
    lab.record("A", "one", |lab, folder, prompt| {
        lab.terminal_before_exit(folder, &[prompt], || {
            assert!(lab.sent(prompt));
            let locks = Path::new("codex/thread-writer-locks");
            let (locks, _) = inside(&lab.sandbox, locks).unwrap();
            let ids: Vec<_> = fs::read_dir(locks)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter_map(|name| name.strip_suffix(".lock").map(str::to_owned))
                .filter(|id| is_session_id(id))
                .collect();
            let [id] = ids.as_slice() else {
                panic!("expected one sandbox writer lock, found {ids:?}");
            };
            assert_eq!(dump(lab, folder, id), "alive");
            open_id = Some(id.clone());
        });
    });
    let session = &lab.sessions[0];
    assert_eq!(open_id.as_deref(), Some(session.id.as_str()));
    let closed = dump(&lab, &session.folder, &session.id);
    assert!(matches!(closed.as_str(), "dead" | "unknown"));
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_fork() {
    let mut lab = Lab::new(|_| String::new(), |_| None);
    lab.create("A", "one", &[]);
    let id = lab.sessions[A].id.clone();
    lab.create("F", "one", &["fork", &id]);
    lab.isolated();
    let (output, before, after) = lab.step("delete", &[A]);
    println!("delete of a forked session: {}", output.status);
    if output.status.success() {
        lab.assert_gone(A, &before, &after);
    } else {
        lab.assert_untouched(A, &[], &before, &after);
    }
    lab.assert_resumes(1);
    assert!(
        lab.sent(&lab.sessions[A].marker),
        "the fork lost its history"
    );
    if !output.status.success() {
        lab.delete(&[1]);
        lab.assert_resumes(A);
        lab.delete(&[A]);
    }
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_of_running_session() {
    let held = Arc::new(AtomicBool::new(false));
    let holding = Arc::clone(&held);
    let mut lab = Lab::new(
        |_| String::new(),
        move |body| {
            if body.contains("Hold the session.") {
                holding.store(true, Ordering::Relaxed);
                thread::sleep(Duration::from_secs(25));
            }
            None
        },
    );
    lab.create("A", "one", &[]);
    lab.create("B", "one", &[]);
    lab.isolated();
    let before = lab.state();
    thread::scope(|scope| {
        let run = scope.spawn(|| lab.resume(A, "Hold the session."));
        while !held.load(Ordering::Relaxed) {
            assert!(!run.is_finished(), "the session never reached the mock");
            thread::sleep(Duration::from_millis(50));
        }
        let output = lab.act("delete", A);
        assert!(!output.status.success(), "deleted a running session");
        assert_answered(&run.join().unwrap());
    });
    lab.report("refused delete", &[A], &before, &lab.state());
    lab.assert_resumes(A);
    lab.delete(&[A]);
    lab.assert_resumes(B);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_of_compressed_session() {
    // The delay gives Codex's background compression time to finish.
    let mut lab = Lab::new(
        |_| String::new(),
        |_| {
            thread::sleep(Duration::from_secs(3));
            None
        },
    );
    lab.create("A", "one", &[]);
    let files = snapshot(lab.sandbox.root()).unwrap();
    let paths = rollouts(&files, &lab.sessions[A].id);
    let [path] = paths.keys().collect::<Vec<_>>()[..] else {
        panic!("expected one rollout, found {paths:?}");
    };
    // Codex compresses rollouts that are a week old. Only the timestamp is changed here.
    let (full, metadata) = inside(&lab.sandbox, path).unwrap();
    assert!(metadata.is_file());
    fs::OpenOptions::new()
        .write(true)
        .open(&full)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60))
        .unwrap();
    lab.create("B", "one", &["--enable", "local_thread_store_compression"]);
    assert!(
        !full.exists() && full.with_extension("jsonl.zst").exists(),
        "not produced: Codex did not compress the rollout"
    );
    lab.isolated();
    lab.delete(&[A]);
    lab.assert_resumes(B);
    lab.finish();
}

/// A and B have the same attached image. Each delete takes only its own session's copy, and the
/// user's image file stays.
#[test]
#[ignore]
fn codex_executor_deletes_sessions_with_an_image() {
    let mut lab = Lab::new(|_| String::new(), |_| None);
    let image = lab.sandbox.root().join("project/one/image.png");
    fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icon.png"),
        &image,
    )
    .unwrap();
    let args = ["--image", image.to_str().unwrap(), "--"];
    lab.create("A", "one", &args);
    lab.create("B", "one", &args);
    lab.isolated();

    const URL: &str = "data:image/png;base64,";
    assert!(lab.sent(URL), "the image did not reach the model");
    let state = lab.state();
    let mut rollout = rollouts(&state.files, &lab.sessions[A].id).into_keys();
    let text = lab.read(rollout.next().unwrap());
    let start = text.find(URL).expect("the rollout has no image") + URL.len();
    let data = text[start..].split('"').next().unwrap();
    println!("image in the rollout: {} characters", data.len());
    let part = &data[data.len() / 2..][..60];
    // Copies of the image, as text or as the same file.
    let own = Path::new("project/one/image.png");
    let copies = |title: &str, state: &State, owners: &[usize]| {
        let mut found = mentions(lab.sandbox.root(), &state.files, part);
        let same = state
            .files
            .iter()
            .filter(|(path, entry)| *path != own && **entry == state.files[own]);
        found.extend(same.map(|(path, _)| (path.clone(), "same file")));
        print_list(title, &found);
        assert_eq!(found.len(), owners.len());
        for &n in owners {
            let id = &lab.sessions[n].id;
            assert!(found.iter().any(|(path, _)| {
                path.starts_with("codex/sessions") && path.to_string_lossy().contains(id.as_str())
            }));
        }
    };
    copies("copies of the image before the deletes", &state, &[A, B]);
    lab.execute(&[A], &[A]);
    let state = lab.state();
    copies("copies of the image after the delete of A", &state, &[B]);
    lab.assert_resumes(B);
    assert!(lab.sent(part), "B lost its image");
    lab.execute(&[B], &[B]);
    copies("copies of the image after both deletes", &lab.state(), &[]);
    lab.finish();
}

#[test]
#[ignore]
fn codex_interactive_session_delete() {
    let mut lab = Lab::new(trust, |_| None);
    for label in ["A", "B"] {
        lab.record(label, "one", |lab, folder, prompt| {
            lab.terminal(folder, &[prompt]);
        });
    }
    lab.isolated();
    lab.show_history("before the delete", &[A, B]);
    let before = lab.state();
    for session in &lab.sessions {
        assert_eq!(before.index_of(&session.id).len(), 1, "{}", session.label);
    }
    let output = lab.act("delete", A);
    let after = lab.state();
    lab.show("delete", &[A], &before, &after);
    // Interactive leftovers are new ground, so record everything before a check can fail.
    lab.assert_resumes(B);
    assert!(output.status.success());
    lab.check("delete", &[A], &before, &after);
    lab.assert_gone(A, &before, &after);
    lab.follow_leftovers(&[A], &after);
    lab.finish();
}

/// Interactive sessions have a name in `session_index.jsonl`, which must stay.
#[test]
#[ignore]
fn codex_executor_archives_an_interactive_session() {
    archives_an_interactive_session(Driver::Executor);
}

#[test]
#[ignore]
fn codex_gui_archives_an_interactive_session() {
    archives_an_interactive_session(Driver::Window);
}

fn archives_an_interactive_session(driver: Driver) {
    let mut lab = Lab::new(trust, |_| None);
    lab.driver = driver;
    for label in ["A", "B"] {
        lab.record(label, "one", |lab, folder, prompt| {
            lab.terminal(folder, &[prompt]);
        });
    }
    lab.isolated();
    let id = &lab.sessions[A].id;
    let start = lab.state();
    assert_eq!(start.index_of(id).len(), 1, "not an interactive session");
    let content = |state: &State| {
        let files = rollouts(&state.files, id);
        files.values().map(|e| format!("{e:?}")).collect::<Vec<_>>()
    };
    let mut before = start;
    for (mode, status, folder) in [
        (Mode::Archive, "Archived", "codex/archived_sessions"),
        (Mode::Unarchive, "Unarchived", "codex/sessions"),
        (Mode::Archive, "Archived", "codex/archived_sessions"),
    ] {
        let answer = lab.executor(mode, &[A]);
        let after = lab.state();
        lab.report("archive", &[A], &before, &after);
        answer.assert_all(status, 1);
        let files = rollouts(&after.files, id);
        assert!(!files.is_empty() && files.keys().all(|path| path.starts_with(folder)));
        assert_eq!(content(&before), content(&after));
        assert_eq!(before.index_of(id), after.index_of(id));
        before = after;
        if mode == Mode::Unarchive {
            lab.assert_resumes(A);
            before = lab.state();
        }
    }
    lab.assert_resumes(B);
    lab.execute(&[A], &[A]);
    lab.finish();
}

#[test]
#[ignore]
fn codex_delete_with_side_chat() {
    let mut lab = Lab::new(
        |sandbox| {
            let key = "tui.keymap.global.toggle_side_conversation = \"f12\"\n";
            trust(sandbox) + key
        },
        |_| None,
    );
    let marker = format!("marker-side-{:016x}", RandomState::new().hash_one("side"));
    let command = format!("/side Side {marker}");
    assert!(command.contains(SIDE_PROMPT));
    let threads = lab.record("A", "one", |lab, folder, prompt| {
        lab.terminal(folder, &[prompt, &command, LEAVE_SIDE]);
    });
    let Session { id, folder, .. } = &lab.sessions[A];
    let side: Vec<_> = threads.iter().filter(|(other, _)| other != id).collect();
    let [(side, _)] = side.as_slice() else {
        panic!("not produced: a saved side chat, rollouts {threads:?}");
    };
    let folder = folder.clone();
    lab.add("side chat", side.clone(), marker, folder);
    lab.isolated();
    let (output, before, after) = lab.step("delete", &[A]);
    println!("delete of a session with a side chat: {}", output.status);
    if output.status.success() {
        lab.assert_gone(A, &before, &after);
        lab.follow_leftovers(&[A], &after);
    } else {
        lab.assert_untouched(A, &[], &before, &after);
        lab.delete(&[1]);
        lab.delete(&[A]);
    }
    lab.finish();
}

/// Records whether `--no-daemon` keeps a delete away from a server that has the session open.
#[test]
#[ignore]
fn codex_delete_while_a_server_runs() {
    // Codex does not discover a server when either side is elevated.
    const ELEVATED: &str = "([Security.Principal.WindowsPrincipal]\
        [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(544)";
    let mut lab = Lab::new(|_| String::new(), |_| None);
    lab.create("A", "one", &[]);
    lab.create("B", "one", &[]);
    lab.isolated();
    let elevated = process::run(
        &lab.sandbox,
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ELEVATED],
        Duration::from_secs(30),
    )
    .unwrap();
    let elevated = String::from_utf8_lossy(&elevated.stdout).trim().to_owned();
    println!("\nelevated terminal: {elevated}");
    let before = lab.state();
    lab.bodies.lock().unwrap().clear();
    let Session {
        id, marker, folder, ..
    } = &lab.sessions[A];
    let control = lab.sandbox.root().join("codex/app-server-control");
    let socket = control.join("app-server-control.sock");
    // The harness returns from each command only when it can read the whole sandbox, so after the
    // server's end. That is why the steps are spaced by time and run in threads.
    let (server, own, shared, explicit) = thread::scope(|scope| {
        let pause = |seconds| thread::sleep(Duration::from_secs(seconds));
        let server = scope.spawn(|| {
            process::run_in(
                &lab.sandbox,
                folder,
                "codex",
                &["app-server", "--listen", "unix://"],
                Duration::from_secs(55),
                &[("MASKL_MOCK_API_KEY", "mock-key")],
            )
            .unwrap()
        });
        while fs::symlink_metadata(&socket).is_err() {
            assert!(!server.is_finished(), "not produced: a running server");
            thread::sleep(Duration::from_millis(50));
        }
        let load = scope.spawn(|| {
            let args = ["exec", "--remote", "unix://", "resume", id, "Continue."];
            lab.codex(folder, &args)
        });
        while !lab.sent(marker) {
            assert!(!load.is_finished(), "the server never resumed A");
            thread::sleep(Duration::from_millis(50));
        }
        pause(5);
        let own = scope.spawn(|| lab.act("delete", A));
        pause(10);
        // The control: without the flag, Codex uses the server in this sandbox's CODEX_HOME.
        let shared = scope.spawn(|| lab.codex(folder, &["delete", "--force", id]));
        pause(10);
        // Shows whether the server itself can delete A, if the control did not reach it.
        let explicit = scope.spawn(|| {
            let args = ["delete", "--remote", "unix://", "--force", id];
            lab.codex(folder, &args)
        });
        assert_answered(&load.join().unwrap());
        (
            server.join().unwrap(),
            own.join().unwrap(),
            shared.join().unwrap(),
            explicit.join().unwrap(),
        )
    });
    println!(
        "\nserver: {} (still running at its timeout: {})\n{}",
        server.status,
        server.timed_out,
        String::from_utf8_lossy(&server.stderr)
    );
    assert!(server.timed_out, "the server ended early");
    let [own, shared, explicit] = [own, shared, explicit].map(|output| output.status.success());
    println!(
        "with --no-daemon: success {own}\nwithout it: success {shared}\n\
         through --remote: success {explicit}"
    );
    println!(
        "--no-daemon stays away from the server: {}",
        match (own, shared, elevated.as_str()) {
            (false, true, _) => "proven",
            (_, _, "True") => "unproven, needs a terminal that is not elevated",
            _ => "unproven",
        }
    );
    // The server writes files of its own, so only the sessions are checked.
    let mut after = lab.state();
    lab.show("delete", &[A], &before, &after);
    lab.assert_untouched(B, &[A], &before, &after);
    if own || shared || explicit {
        // The server can log about A after its delete removed the earlier lines. Shown, not hidden.
        after.rows[A].retain(|table, rows| {
            let logs = table.ends_with(": logs");
            if logs {
                print_list(&format!("leftover rows of A in {table}"), rows);
            }
            !logs
        });
        lab.assert_gone(A, &before, &after);
    }
    lab.assert_resumes(B);
    lab.finish();
}
