//! Runs `codex delete`, `archive` and `unarchive` on disposable sessions and reports what changes.
//!
//! Side chats are not covered: only the interactive TUI creates them.

use super::{
    Entry, Sandbox, Snapshot,
    claude_delete::{inside, is_session_id, mentions, print_diff, print_list},
    diff, mock, process, snapshot,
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
    time::{Duration, SystemTime},
};

type Row =
    unsafe extern "system" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;

// Windows ships SQLite, so the tests need no extra crate.
#[link(name = "winsqlite3", kind = "raw-dylib")]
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
            match read {
                Ok(rows) if rows.is_empty() => {}
                Ok(rows) => drop(found.insert(key, rows)),
                Err(error) => drop(found.insert(format!("{key} (unreadable: {error})"), vec![])),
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

struct State {
    files: Snapshot,
    /// In the order of `Lab::sessions`.
    rows: Vec<Rows>,
}

struct Lab {
    sandbox: Sandbox,
    mock: mock::Mock,
    bodies: Arc<Mutex<Vec<String>>>,
    sessions: Vec<Session>,
}

impl Lab {
    /// `top` goes first in config.toml.
    fn new(
        top: impl Fn(&Sandbox) -> String,
        reply: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        crate::version("codex");
        let sandbox = Sandbox::new().unwrap();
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

    /// Runs one new session and records the thread that got its prompt. Returns every new thread.
    fn create(&mut self, label: &str, folder: &str, args: &[&str]) -> Vec<(String, PathBuf)> {
        let folder = self.sandbox.root().join("project").join(folder);
        let marker = format!("marker-{label}-{:016x}", RandomState::new().hash_one(label));
        let prompt = format!("Session {marker}");
        let before = snapshot(self.sandbox.root()).unwrap();
        let mut all = args.to_vec();
        all.push(&prompt);
        let output = self.exec(&folder, &all);
        assert_answered(&output);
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
            .filter(|(_, path)| self.read(path).contains(&prompt))
            .collect();
        let [(id, _)] = own.as_slice() else {
            panic!("expected one new rollout with the prompt, found {own:?}");
        };
        self.add(label, id.clone(), marker, folder);
        added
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
        State { files, rows: all }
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
        println!(
            "\ncodex/history.jsonl: {}",
            if after.files.contains_key(Path::new("codex/history.jsonl")) {
                "present"
            } else {
                "not produced"
            }
        );
        let changes = diff(&before.files, &after.files);
        for path in [changes.added, changes.changed, changes.removed].concat() {
            assert!(
                !path.starts_with("project") && !path.starts_with("claude"),
                "{path:?} changed"
            );
        }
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
        for table in before.rows[n].keys() {
            let kept = |state: &State| {
                let mut rows = state.rows[n].get(table).cloned().unwrap_or_default();
                rows.retain(|row| {
                    !affected
                        .iter()
                        .any(|&a| is_thread_row(table, row, &self.sessions[a].id))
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
        let has_row = |state: &State| {
            let mut tables = state.rows[n].iter();
            tables.any(|(table, rows)| rows.iter().any(|row| is_thread_row(table, row, id)))
        };
        assert!(
            has_row(before),
            "{label} had no row, so this proves nothing"
        );
        assert!(!has_row(after), "{label} still has a row");
    }

    /// Deletes `affected[0]` and requires all of `affected` to be gone.
    fn delete(&self, affected: &[usize]) {
        let (output, before, after) = self.step("delete", affected);
        assert!(output.status.success());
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

#[test]
#[ignore]
fn codex_delete_with_nested_subagents() {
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
    lab.delete(&[0, 1, 2]);
    lab.assert_resumes(3);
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
