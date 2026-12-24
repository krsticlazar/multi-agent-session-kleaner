//! Carries out a confirmed plan. Everything is checked again right before it changes, and what the
//! disk and the databases show afterwards decides the result, never an exit code.

use crate::{
    claude, codex,
    inventory::{self, Cache, ProviderData, key},
    model::{Root, RootKind, RootState, Session, ready_root},
    plan::{
        self, Acknowledgement, ConfirmedPlan, Contents, DryRun, Method, Operation, PlannedFile,
        PlannedFolder, Request, SAFE_PURGE, check_paths, purge_path, unpacked,
    },
    proc::Processes,
    run::{self, Outcome, Program},
    store::Env,
};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    slice,
    time::Duration,
};

/// Long, because a program that is stopped in the middle leaves an unknown state.
pub const TIMEOUT: Duration = Duration::from_secs(300);
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// How the executor reaches the outside world. There are no defaults.
pub struct Access<'a> {
    /// The programs inherit the environment of this process, so it must be the same one.
    pub env: Env<'a>,
    pub processes: &'a dyn Fn() -> Processes,
    /// Finds the provider's program and its version, see `run::find`.
    pub find: &'a dyn Fn() -> io::Result<Program>,
    /// An existing folder that belongs to no project, in which the programs run.
    pub folder: &'a Path,
    pub timeout: Duration,
    /// Called before each operation with the results so far, which the last check can still change.
    /// `false` stops the batch, and the rest is skipped.
    pub proceed: &'a dyn Fn(&[ItemResult]) -> bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Deleted,
    /// It moved to the archive. This frees no space.
    Archived,
    /// It moved back from the archive.
    Unarchived,
    /// Nothing was tried.
    Skipped,
    /// Some of it is gone.
    Partial,
    /// It was tried, and nothing is gone.
    Failed,
    Unsupported,
    /// It is not certain what happened.
    Unknown,
}

/// What happened to one operation of the plan, or to one blocked item.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemResult {
    /// The ID of the main session, or the project path for a purge.
    pub item: String,
    pub status: Status,
    /// Empty if there is nothing to explain.
    pub reason: String,
    /// What was found afterwards. `Operation::leftovers` has the traces that are not looked for.
    pub leftovers: Vec<String>,
    /// The measured length of its files before and after. `None` if it could not be measured, and
    /// for a blocked item. Space inside Codex's databases does not count: it is not given back.
    pub before: Option<u64>,
    pub after: Option<u64>,
}

impl ItemResult {
    pub fn reclaimed(&self) -> Option<u64> {
        Some(self.before?.saturating_sub(self.after?))
    }
}

/// The result of one operation, and whether something happened that the plan did not predict.
struct Done {
    status: Status,
    reason: String,
    leftovers: Vec<String>,
    surprise: bool,
}

impl Done {
    fn untouched(status: Status, reason: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason.into(),
            leftovers: Vec::new(),
            surprise: false,
        }
    }
}

/// Takes the plan, so that it can be executed only once. There is one result for each operation, in
/// the order of the plan, then one for each blocked item, so that a batch with blocked items never
/// looks like a full success. `cache` can come from an earlier inventory.
pub fn execute(plan: ConfirmedPlan, access: &Access, cache: Cache) -> Vec<ItemResult> {
    let mut executor = Executor {
        access,
        plan: &plan,
        cache,
        next: None,
    };
    let mut results: Vec<ItemResult> = Vec::new();
    let mut stopped: Option<String> = None;
    for (at, operation) in plan.operations.iter().enumerate() {
        let item = match &operation.method {
            Method::Purge { command, .. } => command.get(2).cloned().unwrap_or_default(),
            _ => operation.sessions[0].id.clone(),
        };
        if stopped.is_none() && !(access.proceed)(&results) {
            stopped = Some("you stopped the batch before this item".into());
        }
        let before = space(operation);
        let done = match &stopped {
            Some(reason) => Done::untouched(Status::Skipped, reason),
            None => executor.operation(operation, plan.operations.get(at + 1)),
        };
        if done.surprise {
            stopped = Some(format!("the batch stopped after {item}: {}", done.reason));
        }
        results.push(ItemResult {
            item,
            status: done.status,
            reason: done.reason,
            leftovers: done.leftovers,
            before,
            after: space(operation),
        });
    }

    let data = executor.collect();
    let listed: HashSet<&str> = data
        .projects
        .iter()
        .flat_map(|project| &project.sessions)
        .map(|session| session.id.as_str())
        .collect();
    let unseen = data.notes.iter().find(|note| !plan.notes.contains(note));
    // In another place, a session that is not listed proves nothing.
    let certain = unseen.is_none() && same_roots(&plan, &data).is_ok();
    for (result, operation) in results.iter_mut().zip(&plan.operations) {
        if archives(&operation.method).is_some() {
            // Its files have moved, so they are measured where they are now.
            let sessions = data.projects.iter().flat_map(|project| &project.sessions);
            let own = sessions.filter(|session| session.id == result.item);
            // None if it is not listed at all.
            result.after = own.map(Session::size).reduce(|a, b| a + b);
        }
        let mut sessions = operation.sessions.iter();
        // A project without sessions is known only from its settings entry.
        if operation.sessions.is_empty()
            && let Ok(entries) = &data.entries
        {
            let project = key(Path::new(&result.item));
            let there = entries.iter().any(|entry| key(Path::new(entry)) == project);
            if result.status == Status::Skipped && certain && !there {
                result.status = Status::Unknown;
                let reason = "its settings entry is gone, although MASKL did not run a purge";
                add_reason(&mut result.reason, reason);
            } else if result.status == Status::Deleted && there {
                result.status = Status::Partial;
                let reason = "its settings entry is there again after the purge";
                add_reason(&mut result.reason, reason);
            }
        }
        if result.status == Status::Skipped
            && certain
            && let Some(gone) = sessions.find(|session| !listed.contains(session.id.as_str()))
        {
            result.status = Status::Unknown;
            let reason = format!(
                "the data of {} is gone, although MASKL did not run anything for it",
                gone.id
            );
            add_reason(&mut result.reason, &reason);
        }
        if result.status != Status::Deleted {
            continue;
        }
        if let Some(back) = sessions.find(|session| listed.contains(session.id.as_str())) {
            result.status = Status::Partial;
            let reason = format!("{} is listed again after it was deleted", back.id);
            add_reason(&mut result.reason, &reason);
        } else if let Some(note) = unseen {
            result.status = Status::Unknown;
            let reason = format!("the last check is incomplete: {note}");
            add_reason(&mut result.reason, &reason);
        }
        if let Some(copies) = kept_copies(operation) {
            add_reason(&mut result.reason, &copies);
        }
    }
    results.extend(plan.blocked.iter().map(|blocked| ItemResult {
        item: blocked.item.clone(),
        status: Status::Skipped,
        reason: blocked.reasons.join("; "),
        leftovers: Vec::new(),
        before: None,
        after: None,
    }));
    results
}

/// Keeps what is already said.
fn add_reason(reason: &mut String, more: &str) {
    if !reason.is_empty() {
        reason.push_str("; ");
    }
    reason.push_str(more);
}

/// `claude purge PROJECT --dry-run`, for the preview and again right before the purge.
pub fn dry_run(
    program: &Program,
    data: &ProviderData,
    project: &Path,
    folder: &Path,
    timeout: Duration,
) -> Result<DryRun, String> {
    let mut paths = data.projects.iter().filter_map(|p| p.path.as_deref());
    // It can create the settings or copy damaged ones, and without them there is no such project.
    if !paths.any(|path| key(path) == key(project))
        && let Err(reason) = data.entries
    {
        return Err(format!("no dry run was made: {reason}"));
    }
    parse_dry_run(&run_dry_run(program, project, folder, timeout)?)
}

fn run_dry_run(
    program: &Program,
    project: &Path,
    folder: &Path,
    timeout: Duration,
) -> Result<run::Output, String> {
    // An older version may not know `--dry-run`, and anything but a path could be an option.
    if program.version.is_none_or(|version| version < SAFE_PURGE) {
        return Err(format!("a purge needs Claude Code {SAFE_PURGE} or newer"));
    }
    if !project.is_absolute() {
        return Err("the project path is not absolute".into());
    }
    let project = purge_path(project);
    let arguments: [&OsStr; 3] = ["purge".as_ref(), project.as_ref(), "--dry-run".as_ref()];
    Ok(run::run(
        &program.path,
        &arguments,
        folder,
        timeout,
        OUTPUT_LIMIT,
    ))
}

fn parse_dry_run(output: &run::Output) -> Result<DryRun, String> {
    if let Some((_, reason)) = problem(output) {
        return Err(format!("the dry run failed: {reason}"));
    }
    match (
        output.truncated,
        str::from_utf8(&output.stdout),
        str::from_utf8(&output.stderr),
    ) {
        (false, Ok(text), Ok(errors)) => DryRun::parse(text, errors),
        _ => Err("the output of the dry run cannot be read completely".into()),
    }
}

/// Whether the storage is where it was when the plan was made. A root can be a link, so its target
/// counts too.
fn same_roots(plan: &Contents, data: &ProviderData) -> Result<(), String> {
    let moved = || Err("the provider's data is in another place since the preview".to_owned());
    if plan.roots.len() != data.roots.len() {
        return moved();
    }
    let planned = plan.roots.iter().zip(&plan.targets);
    for ((old, old_target), (new, new_target)) in planned.zip(data.roots.iter().zip(&data.targets))
    {
        if old.kind != new.kind {
            return moved();
        }
        let (folder, was_there) = match (&old.state, &new.state) {
            (RootState::Ready(a), RootState::Ready(b)) if a == b => (b, true),
            // Codex creates a folder when it needs it.
            (RootState::Missing(a), RootState::Ready(b)) if a == b => (b, false),
            (a, b) if a == b => continue,
            _ => return moved(),
        };
        if new_target.is_none() || (was_there && old_target.is_none()) {
            let folder = folder.display();
            return Err(format!("the real place of {folder} cannot be found out"));
        }
        if was_there && old_target != new_target {
            return moved();
        }
    }
    Ok(())
}

/// What Claude Code can say after "No data", with a path of another project or without one.
const NOTES_AFTER_NO_DATA: [&str; 9] = [
    "Sessions stay for a folder with a similar name: ",
    "If that's this project's old path",
    THESE_STAY,
    "If no other project needs them",
    "Transcripts stay for sessions in ",
    "Git's worktree list can be wrong",
    "Check that each path belongs",
    "Memory stays in ",
    "It belongs to ",
];
const THESE_STAY: &str = "These stay, because they may belong to ";

/// Whether this is what the dry run of Claude Code 2.1.358 answers if it finds nothing of the
/// project, neither its own files nor entries in the shared ones. Then its notes about the data of
/// other projects, and `None` if it says anything else.
fn nothing_left(output: &run::Output, project: &Path, roots: &[Root]) -> Option<Vec<String>> {
    let home = ready_root(roots, RootKind::ClaudeHome)?;
    // Claude Code shows `\`, whatever it was given.
    let native = |text: &str| text.replace('/', "\\");
    let (shown, home) = (project.display(), home.display());
    let expected = format!("No Claude Code project data found for {shown} under {home}.");
    if !matches!(output.outcome, Outcome::Exited(1))
        || output.truncated
        || !output.stdout.is_empty()
    {
        return None;
    }
    let mut lines = str::from_utf8(&output.stderr).ok()?.lines();
    lines
        .next()
        .filter(|line| native(line) == native(&expected))?;
    let mut notes = Vec::new();
    let mut in_list = false;
    for line in lines {
        let note = line.trim();
        let path = Path::new(note);
        if !(in_list && path.is_absolute() && path.ends_with("memory")) {
            let known = NOTES_AFTER_NO_DATA.iter();
            let rest = known.filter_map(|known| note.strip_prefix(known)).next()?;
            let named = rest.split(", whose subfolders and worktrees").next()?;
            // Then something of the project itself is left.
            if key(Path::new(named.trim_end_matches(':'))) == key(project) {
                return None;
            }
            in_list = note.starts_with(THESE_STAY);
        }
        notes.push(note.replace(char::is_control, "\u{fffd}"));
    }
    Some(notes)
}

/// Why the program did not end well.
fn problem(output: &run::Output) -> Option<(Status, String)> {
    match &output.outcome {
        Outcome::Exited(0) => None,
        Outcome::Exited(code) => {
            let text = String::from_utf8_lossy(&output.stderr);
            let last = text.lines().rfind(|line| !line.trim().is_empty());
            let last = last.unwrap_or("no message").trim();
            let shown = last.replace(char::is_control, "\u{fffd}");
            Some((
                Status::Failed,
                format!("the program ended with code {code}: {shown}"),
            ))
        }
        Outcome::TimedOut => Some((
            Status::Unknown,
            "the program did not end in time and was stopped".into(),
        )),
        Outcome::NotStarted(error) => Some((
            Status::Failed,
            format!("the program could not be started: {error}"),
        )),
    }
}

struct Executor<'a> {
    access: &'a Access<'a>,
    plan: &'a Contents,
    cache: Cache,
    /// What the scan after one Codex deletion found of the operation that follows, and the databases
    /// at that time.
    next: Option<(codex::Stamps, Found)>,
}

impl Executor<'_> {
    /// `next` is the operation that follows in the plan.
    fn operation(&mut self, operation: &Operation, next: Option<&Operation>) -> Done {
        match &operation.method {
            Method::DeleteFiles => self.delete_files(operation),
            Method::Run(commands) => {
                let delete = |command: &Vec<String>| command.get(3).is_some_and(|c| c == "delete");
                if commands.iter().all(delete) {
                    self.delete_with_codex(operation, commands, next)
                } else if let (Some(archived), [command]) =
                    (archives(&operation.method), commands.as_slice())
                {
                    self.archive(operation, command, archived)
                } else {
                    Done::untouched(
                        Status::Unsupported,
                        "only deleting and archiving are supported",
                    )
                }
            }
            Method::Purge { command, .. } => self.purge(operation, command),
        }
    }

    fn collect(&mut self) -> ProviderData {
        let access = self.access;
        inventory::collect_one(
            access.env,
            self.plan.provider,
            &mut self.cache,
            access.processes,
        )
    }

    fn find(&self) -> Result<Program, String> {
        (self.access.find)().map_err(|error| format!("the program was not found: {error}"))
    }

    /// Plans the same request again, on what is there now. So the planner's rules decide, not a copy
    /// of them.
    fn plan_again(
        &mut self,
        program: &Program,
        request: &Request,
    ) -> Result<(ProviderData, Operation), String> {
        let data = self.collect();
        same_roots(self.plan, &data)?;
        let fresh = plan::plan(&data, program.version, request, &check_paths);
        if let Some(blocked) = fresh.blocked.first() {
            return Err(blocked.reasons.join("; "));
        }
        let mut needed = fresh.acknowledgements.iter();
        if let Some(new) = needed.find(|new| !self.plan.acknowledgements.contains(new)) {
            let what = match new {
                Acknowledgement::NewerVersion => "the program's version has changed",
                Acknowledgement::ProjectPurge => "it became the purge of a project",
                Acknowledgement::MemoryUnchecked => "the project's folder is gone",
            };
            return Err(format!("{what} since the preview"));
        }
        let mut warnings = fresh.warnings.iter();
        if let Some(new) = warnings.find(|warning| !self.plan.warnings.contains(warning)) {
            return Err(format!("this is new since the preview: {new}"));
        }
        let operation = fresh.operations.first().cloned();
        Ok((data, operation.ok_or("there is nothing to delete")?))
    }

    /// Checks a deletion again. `done` of its commands have already run.
    fn recheck(
        &mut self,
        program: &Program,
        planned: &Operation,
        done: usize,
    ) -> Result<ProviderData, String> {
        let id = [planned.sessions[0].id.clone()];
        let (data, fresh) = self.plan_again(program, &Request::Delete(&id))?;
        if is_rest(planned, &fresh, done) {
            Ok(data)
        } else {
            Err("it has changed since the preview".into())
        }
    }

    fn delete_with_codex(
        &mut self,
        operation: &Operation,
        commands: &[Vec<String>],
        next: Option<&Operation>,
    ) -> Done {
        // Only for this operation, also if it is skipped.
        let mut scanned = self.next.take();
        // The inventory and the rows before the first command.
        let mut before: Option<(ProviderData, Found)> = None;
        let mut failure = None;
        // The sessions that Codex says it deleted.
        let mut reported = Vec::new();
        for (at, command) in commands.iter().enumerate() {
            let checked = self
                .find()
                .and_then(|program| Ok((self.recheck(&program, operation, at)?, program)));
            let program = match checked {
                Ok((data, program)) => {
                    if let Some((before, _)) = &before {
                        if !lost_in_codex(operation, before, &data.codex_state).is_empty() {
                            let reason = "it was stopped before its next command";
                            failure = Some((Status::Failed, reason.into()));
                            break;
                        }
                    } else {
                        // Without readable databases, the result could not be checked.
                        let same = |(stamps, _): &(codex::Stamps, _)| {
                            codex::stamps(&data.roots).as_ref() == Some(stamps)
                        };
                        let found = match scanned.take().filter(same) {
                            Some((_, found)) => Ok(found),
                            None => scan(&[operation], &data.roots).map(|mut all| all.remove(0)),
                        };
                        match found {
                            Ok(found) => before = Some((data, found)),
                            Err(reason) => {
                                failure = Some((Status::Failed, reason));
                                break;
                            }
                        }
                    }
                    program
                }
                Err(reason) => {
                    failure = Some((Status::Failed, reason));
                    break;
                }
            };
            let access = self.access;
            let output = run::run(
                &program.path,
                &command[1..],
                access.folder,
                access.timeout,
                OUTPUT_LIMIT,
            );
            failure = problem(&output);
            if failure.is_some() {
                break;
            }
            reported.extend(command.last().map(String::as_str));
        }
        let Some((before, rows)) = before else {
            let reason = failure.map_or("there is nothing to run".into(), |(_, reason)| reason);
            return Done::untouched(Status::Skipped, reason);
        };
        let after = self.scan_with_next(operation, next, &before.roots);
        let done = verify_codex(operation, &before, &rows, after, &reported, failure);
        // After anything but a clean deletion, the next one starts with a scan of its own.
        if done.status != Status::Deleted || done.surprise {
            self.next = None;
        }
        done
    }

    /// Scans for both operations at once, and keeps what it found of `next` if no database changed
    /// in the meantime.
    fn scan_with_next(
        &mut self,
        operation: &Operation,
        next: Option<&Operation>,
        roots: &[Root],
    ) -> Result<Found, String> {
        let stamps = codex::stamps(roots);
        let operations: Vec<_> = [operation].into_iter().chain(next).collect();
        let mut found = scan(&operations, roots)?;
        let of_next = found.drain(1..).next();
        if stamps == codex::stamps(roots) {
            self.next = stamps.zip(of_next);
        }
        Ok(found.remove(0))
    }

    /// Moves one session into the archive, or back if `archived` is false.
    fn archive(&mut self, operation: &Operation, command: &[String], archived: bool) -> Done {
        let id = [operation.sessions[0].id.clone()];
        let request = if archived {
            Request::Archive(&id)
        } else {
            Request::Unarchive(&id)
        };
        let checked = self
            .find()
            .and_then(|program| Ok((self.plan_again(&program, &request)?, program)));
        let (before, program) = match checked {
            Ok(((data, fresh), program)) if is_rest(operation, &fresh, 0) => (data, program),
            Ok(_) => {
                return Done::untouched(Status::Skipped, "it has changed since the preview");
            }
            Err(reason) => return Done::untouched(Status::Skipped, reason),
        };
        let access = self.access;
        let output = run::run(
            &program.path,
            &command[1..],
            access.folder,
            access.timeout,
            OUTPUT_LIMIT,
        );
        let after = self.collect();
        verify_archive(operation, &before, &after, archived, problem(&output))
    }

    fn delete_files(&mut self, operation: &Operation) -> Done {
        let checked = self
            .find()
            .and_then(|program| self.recheck(&program, operation, 0));
        if let Err(reason) = checked {
            return Done::untouched(Status::Skipped, reason);
        }
        let failure = remove(&operation.files, &operation.folders, self.access.processes)
            .err()
            .map(|reason| (Status::Failed, reason));
        let left = remaining(operation);
        let total = operation.files.len() + operation.folders.len();
        let gone = total - left.len();
        checked_roots(operation, judge(gone, total, failure, left, Vec::new()))
    }

    fn purge(&mut self, operation: &Operation, command: &[String]) -> Done {
        let skipped = |reason: String| Done::untouched(Status::Skipped, reason);
        let access = self.access;
        let Some(project) = command.get(2).map(Path::new) else {
            return skipped("the plan names no project".into());
        };
        let program = match self.find() {
            Ok(program) => program,
            Err(reason) => return skipped(reason),
        };
        // Reads the session files now, so that little time passes between the dry run and the purge.
        let data = self.collect();
        let request = Request::Purge {
            project,
            dry_run: dry_run(&program, &data, project, access.folder, access.timeout),
        };
        let before = match self.plan_again(&program, &request) {
            // Everything, also the notes of the dry run and the files of the memory.
            Ok((data, fresh)) if fresh == *operation => data,
            Ok((_, fresh)) if fresh.method != operation.method => {
                return skipped("the dry run has changed since the preview".into());
            }
            Ok(_) => return skipped("the project's data has changed since the preview".into()),
            Err(reason) => return skipped(reason),
        };
        // A purge also removes the data of an open session.
        if let Some(reason) = (access.processes)().claude_running() {
            return skipped(reason.into());
        }
        let output = run::run(
            &program.path,
            &command[1..],
            access.folder,
            access.timeout,
            OUTPUT_LIMIT,
        );
        // A dry run makes a missing home again and then says that there is no data.
        if let Some(home) = ready_root(&before.roots, RootKind::ClaudeHome)
            && let Err(reason) = readable(home)
        {
            return unchecked_result(reason);
        }
        // Nor may a dry run make the settings again, which would then have no entry.
        if operation.sessions.is_empty()
            && let Err(reason) = claude::entries(&before.roots)
        {
            return unchecked_result(reason.into());
        }
        let left = remaining(operation);
        let total = operation.files.len() + operation.folders.len();
        let gone = total - left.len();

        let failure = problem(&output);
        let mut done = judge(gone, total, failure, left, lost(operation, &before));

        let again = |path| run_dry_run(&program, path, access.folder, access.timeout);
        let started = !matches!(output.outcome, Outcome::NotStarted(_));
        if matches!(done.status, Status::Failed | Status::Partial) && started {
            // The purge can have removed only what the inventory does not list.
            let now = again(project).and_then(|output| parse_dry_run(&output));
            let same = matches!((&operation.method, &now),
                (Method::Purge { dry_run, .. }, Ok(now)) if dry_run == now);
            if done.status == Status::Failed && !same {
                done.status = Status::Partial;
                done.reason += "; some of the project's other data is gone or cannot be checked";
            }
            if done.status == Status::Partial
                && let Ok(now) = now
            {
                done.leftovers.extend(still_there(&now, project));
                add_reason(&mut done.reason, &how_to_finish(project));
            }
        } else if done.status == Status::Deleted {
            // Claude Code can leave the entry and the prompts of another spelling of the path, and
            // its dry run then says that nothing is left.
            let mut spellings = vec![purge_path(project)];
            let sessions = operation.sessions.iter();
            let entries = before.entries.iter().flatten().map(Path::new);
            for other in sessions
                .filter_map(|s| s.project.as_deref())
                .chain(entries)
                .filter(|other| key(other) == key(project))
                .map(purge_path)
            {
                if !spellings.contains(&other) {
                    spellings.push(other);
                }
            }
            let (mut still, mut unchecked) = (Vec::new(), None);
            for path in &spellings {
                let output = again(path);
                let notes = output.as_ref().ok();
                if let Some(notes) = notes.and_then(|o| nothing_left(o, path, &before.roots)) {
                    for note in notes.iter().map(|note| format!("Claude Code says: {note}")) {
                        if !done.leftovers.contains(&note) {
                            done.leftovers.push(note);
                        }
                    }
                    continue;
                }
                match output.and_then(|output| parse_dry_run(&output)) {
                    Ok(now) => still.extend(still_there(&now, path)),
                    Err(reason) => unchecked = Some(reason),
                }
            }
            match (&before.entries, claude::entries(&before.roots)) {
                // The plan said that they are unknown.
                (Err(_), _) => {}
                (Ok(_), Err(reason)) => unchecked = Some(reason.into()),
                (Ok(_), Ok(now)) => {
                    let own = now.iter().filter(|k| key(Path::new(k)) == key(project));
                    for entry in own {
                        if !still.iter().any(|line: &String| line.contains(entry)) {
                            still.push(format!("projects[\"{entry}\"] is still in .claude.json"));
                        }
                    }
                }
            }
            if !still.is_empty() {
                done.status = Status::Partial;
                done.surprise = true;
                let reason = "not everything was removed from the shared files";
                add_reason(&mut done.reason, reason);
                add_reason(&mut done.reason, &how_to_finish(project));
                done.leftovers.extend(still);
            }
            if let Some(reason) = unchecked {
                done.status = Status::Unknown;
                done.surprise = true;
                let reason = format!("the result cannot be checked: {reason}");
                add_reason(&mut done.reason, &reason);
                if let Some(copies) = kept_copies(operation) {
                    add_reason(&mut done.reason, &copies);
                }
                let unchecked = "the prompts and the settings entry were not checked";
                done.leftovers.push(unchecked.into());
            }
        }
        checked_roots(operation, done)
    }
}

/// The settings entry and the prompts that a later dry run still lists.
fn still_there(now: &DryRun, path: &Path) -> Vec<String> {
    let line = |item| format!("{item} still has data of {}", path.display());
    now.shared().map(line).collect()
}

/// Without its sessions and its settings entry, MASKL does not list the project any more.
fn how_to_finish(project: &Path) -> String {
    let project = project.display().to_string();
    // The user may copy it into a shell, which would read these inside quotes.
    // PowerShell takes the curly quotes for `"`.
    const SPECIAL: [char; 8] = ['"', '\u{201c}', '\u{201d}', '\u{201e}', '$', '`', '%', '!'];
    let command = if project.contains(SPECIAL) {
        "`claude purge` with its folder".into()
    } else {
        format!("`claude purge \"{project}\"`")
    };
    format!("MASKL may no longer list the project; to remove the rest, run {command} in a terminal")
}

/// Whether the operation archives (`true`) or unarchives (`false`) a session.
fn archives(method: &Method) -> Option<bool> {
    let Method::Run(commands) = method else {
        return None;
    };
    match commands.first()?.get(3)?.as_str() {
        "archive" => Some(true),
        "unarchive" => Some(false),
        _ => None,
    }
}

/// The length of what is there now, without following links. Something that is gone has none.
fn size(path: &Path) -> io::Result<u64> {
    let metadata = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        metadata => metadata?,
    };
    if !metadata.is_dir() {
        return Ok(metadata.len());
    }
    fs::read_dir(path)?.map(|entry| size(&entry?.path())).sum()
}

fn space(operation: &Operation) -> Option<u64> {
    check_roots(operation).ok()?;
    let files = operation
        .files
        .iter()
        .map(|planned| size(&planned.file.path));
    files.sum::<io::Result<u64>>().ok()
}

/// What carries the ID of a deleted session but is not proven to be only its own, such as a copy of
/// the transcript that Claude Code set aside.
fn kept_copies(operation: &Operation) -> Option<String> {
    let kept = operation.kept.iter().map(|kept| &kept.path);
    let copies: Vec<_> = kept
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let mut sessions = operation.sessions.iter();
            sessions.any(|session| name.starts_with(&session.id)) && !is_gone(path)
        })
        .map(|path| path.display().to_string())
        .collect();
    (!copies.is_empty()).then(|| {
        let copies = copies.join(", ");
        format!("kept, and can hold the whole conversation: {copies}")
    })
}

/// Whether `fresh` is what is left of the plan after the first `done` commands.
fn is_rest(planned: &Operation, fresh: &Operation, done: usize) -> bool {
    let same_method = match (&planned.method, &fresh.method) {
        (Method::Run(all), Method::Run(rest)) => all.get(done..) == Some(rest),
        (planned, fresh) => planned == fresh,
    };
    let complete = done > 0
        || (
            planned.sessions.len(),
            planned.files.len(),
            planned.folders.len(),
        ) == (fresh.sessions.len(), fresh.files.len(), fresh.folders.len());
    same_method
        && complete
        && fresh.sessions.iter().all(|s| planned.sessions.contains(s))
        && fresh.files.iter().all(|file| planned.files.contains(file))
        && fresh.folders.iter().all(|f| planned.folders.contains(f))
}

/// Deletes the files one by one, then the empty folders, and stops at the first problem.
fn remove(
    files: &[PlannedFile],
    folders: &[PlannedFolder],
    processes: &dyn Fn() -> Processes,
) -> Result<(), String> {
    for (at, file) in files.iter().enumerate() {
        // The last file is the transcript. It stays if Claude Code was started in the meantime or
        // anything appeared in the session's folders.
        let last = at + 1 == files.len();
        if last && let Some(reason) = processes().claude_running() {
            return Err(reason.into());
        }
        check_paths(slice::from_ref(file), if last { folders } else { &[] })?;
        // Windows has no delete that also checks the file, so a very small gap remains here.
        let path = &file.file.path;
        fs::remove_file(path).map_err(|error| format!("{}: {error}", path.display()))?;
    }
    for folder in folders {
        check_paths(&[], slice::from_ref(folder))?;
        // Works only on an empty folder.
        fs::remove_dir(&folder.path)
            .map_err(|error| format!("{}: {error}", folder.path.display()))?;
    }
    Ok(())
}

/// A path below a root that is gone or cannot be read, such as a drive that was disconnected, is
/// not a deleted one.
fn check_roots(operation: &Operation) -> Result<(), String> {
    let files = operation.files.iter().map(|planned| &planned.root);
    let folders = operation.folders.iter().map(|planned| &planned.root);
    let roots: BTreeSet<_> = files.chain(folders).collect();
    roots.into_iter().try_for_each(|root| readable(root))
}

fn readable(root: &Path) -> Result<(), String> {
    fs::read_dir(root)
        .map(drop)
        .map_err(|error| format!("{} cannot be read: {error}", root.display()))
}

fn unchecked_result(reason: String) -> Done {
    Done {
        status: Status::Unknown,
        reason: format!("the result cannot be checked: {reason}"),
        leftovers: Vec::new(),
        surprise: true,
    }
}

/// Call it after everything else was checked.
fn checked_roots(operation: &Operation, done: Done) -> Done {
    match check_roots(operation) {
        Ok(()) => done,
        Err(reason) => unchecked_result(reason),
    }
}

/// Only a clear answer counts: a path that cannot be checked is still there.
fn is_gone(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn shown(path: PathBuf) -> String {
    format!("{} is still there", path.display())
}

/// The planned files and folders that still exist.
fn remaining(operation: &Operation) -> Vec<String> {
    let files = operation.files.iter().map(|planned| &planned.file.path);
    let folders = operation.folders.iter().map(|planned| &planned.path);
    let paths = files.chain(folders).filter(|path| !is_gone(path));
    paths.map(|path| shown(path.clone())).collect()
}

/// What the plan did not name and is gone too.
fn lost(operation: &Operation, before: &ProviderData) -> Vec<String> {
    let own: HashSet<_> = operation.sessions.iter().map(|s| s.id.as_str()).collect();
    let sessions = before.projects.iter().flat_map(|project| &project.sessions);
    let others = sessions.filter(|session| !own.contains(session.id.as_str()));
    let files = others
        .flat_map(|session| &session.files)
        .map(|file| &file.path);
    let planned: HashSet<_> = operation.files.iter().map(|f| &f.file.path).collect();
    let memories = before.memories.iter().flat_map(|memory| &memory.files);
    let memories = memories
        .map(|file| &file.path)
        .filter(|path| !planned.contains(path));
    files
        .chain(memories)
        .chain(operation.kept.iter().map(|kept| &kept.path))
        .filter(|path| is_gone(path))
        .map(|path| format!("{} is gone too, which the plan did not say", path.display()))
        .collect()
}

/// The same, with the sessions that only Codex's database lists.
fn lost_in_codex(operation: &Operation, before: &ProviderData, now: &codex::State) -> Vec<String> {
    let own = operation.sessions.iter().map(|s| s.id.as_str());
    let expected: HashSet<_> = own
        .chain(now.threads.iter().map(|t| t.id.as_str()))
        .collect();
    let threads = before.codex_state.threads.iter().map(|t| t.id.as_str());
    let mut lost = lost(operation, before);
    lost.extend(
        threads
            .filter(|id| !expected.contains(id))
            .map(|id| format!("Codex's database no longer lists {id}, which is not in the plan")),
    );
    lost
}

/// `gone` of `total` parts are gone. `left` and `lost` are everything else that was found.
fn judge(
    gone: usize,
    total: usize,
    failure: Option<(Status, String)>,
    left: Vec<String>,
    lost: Vec<String>,
) -> Done {
    // Without files, only the program says that something failed.
    let complete = gone == total && left.is_empty() && (total > 0 || failure.is_none());
    let unknown = matches!(failure, Some((Status::Unknown, _)));
    let status = if unknown {
        Status::Unknown
    } else if complete {
        Status::Deleted
    } else if gone == 0 {
        Status::Failed
    } else {
        Status::Partial
    };
    // A failure that left something behind is a normal result. Anything else is not.
    let surprise = unknown || !lost.is_empty() || complete == failure.is_some();
    let mut reasons: Vec<_> = failure.into_iter().map(|(_, reason)| reason).collect();
    if !complete && reasons.is_empty() {
        reasons.push("the deletion ended without an error, but something is still there".into());
    }
    if let Some(first) = lost.first() {
        let more = match lost.len() - 1 {
            0 => String::new(),
            more => format!(" (and {more} more)"),
        };
        reasons.push(format!("{first}{more}"));
    }
    Done {
        status,
        reason: reasons.join("; "),
        leftovers: left,
        surprise,
    }
}

/// Compares the session in both inventories. Both the files and the database must have moved it.
fn verify_archive(
    operation: &Operation,
    before: &ProviderData,
    after: &ProviderData,
    archived: bool,
    failure: Option<(Status, String)>,
) -> Done {
    let id = operation.sessions[0].id.as_str();
    // Only this session in the list, in one place, with the planned files.
    let place = |data: &ProviderData| {
        let sessions = data.projects.iter().flat_map(|project| &project.sessions);
        let sessions: Vec<_> = sessions.filter(|session| session.id == id).collect();
        let threads: Vec<_> = data
            .codex_state
            .threads
            .iter()
            .filter(|t| t.id == id)
            .collect();
        let ([session], [thread]) = (sessions.as_slice(), threads.as_slice()) else {
            return None;
        };
        let folder = if session.archived {
            "archived_sessions"
        } else {
            "sessions"
        };
        let folder = ready_root(&data.roots, RootKind::CodexHome)?.join(folder);
        let together = session.files.iter().all(|f| f.path.starts_with(&folder));
        let named = |a: &Path, b: &Path| {
            Path::new(&unpacked(a)).file_name() == Path::new(&unpacked(b)).file_name()
        };
        let same = session.files.len() == operation.files.len()
            && session.files.iter().all(|file| {
                operation.files.iter().any(|planned| {
                    let planned = &planned.file;
                    // Codex can compress a file at any time. The size says nothing then.
                    let packed = planned.path.extension() != file.path.extension();
                    named(&planned.path, &file.path) && (packed || planned.size == file.size)
                })
            });
        let path = unpacked(&thread.rollout_path);
        let linked = session
            .files
            .iter()
            .any(|file| unpacked(&file.path) == path);
        (same && linked && together && session.archived == thread.archived)
            .then_some(session.archived)
    };
    let place = place(after);
    let (moved, stayed) = (place == Some(archived), place == Some(!archived));

    let listed = |data: &ProviderData| -> BTreeSet<(String, bool)> {
        let sessions = data.projects.iter().flat_map(|project| &project.sessions);
        let others = sessions.filter(|session| session.id != id);
        others.map(|s| (s.id.clone(), s.archived)).collect()
    };
    let now = listed(after);
    let mut reasons: Vec<_> = failure.iter().map(|(_, reason)| reason.clone()).collect();
    if !moved && !stayed {
        reasons.push("the session files and Codex's database do not show one clear place".into());
    } else if stayed && failure.is_none() {
        reasons.push("the program ended without an error, but the session did not move".into());
    }
    // An incomplete inventory proves nothing.
    let unseen = after.notes.iter().find(|note| !before.notes.contains(note));
    reasons.extend(unseen.map(|note| format!("the result cannot be checked: {note}")));
    let changed: Vec<_> = listed(before).difference(&now).cloned().collect();
    reasons.extend(
        changed.iter().map(|(other, _)| {
            format!("{other} is gone or has moved too, which the plan did not say")
        }),
    );

    let unknown = unseen.is_some() || matches!(failure, Some((Status::Unknown, _)));
    let status = match (unknown, moved, stayed) {
        (true, ..) => Status::Unknown,
        (_, true, _) if archived => Status::Archived,
        (_, true, _) => Status::Unarchived,
        (_, _, true) => Status::Failed,
        _ => Status::Partial,
    };
    // Only a clean move and a clean refusal were predicted.
    let predicted = moved && failure.is_none() || stayed && failure.is_some();
    Done {
        status,
        reason: reasons.join("; "),
        leftovers: Vec::new(),
        surprise: unknown || !changed.is_empty() || !predicted,
    }
}

/// Codex's databases and the versions that MASKL was tested with. `true` if rows can stay.
const DATABASES: [(&str, u32, bool); 7] = [
    ("state", 5, false),
    ("thread_history", 1, false),
    ("goals", 1, false),
    ("queue", 1, false),
    ("turn_metadata", 1, true),
    ("memories", 1, true),
    // Codex can log the deletion itself, in one row.
    ("logs", 2, false),
];

/// Whether the rows of one session in one table can stay. A file that is not one of `DATABASES`,
/// such as the desktop app's, never decides whether the session is deleted.
fn can_stay(database: &Path, count: usize) -> bool {
    let Some((kind, version, tested, stays)) = known_database(database) else {
        return true;
    };
    // Codex does not clean the databases of its older versions.
    stays || version < tested || kind == "logs" && count == 1
}

/// Kind, version, tested version and whether rows can stay.
fn known_database(path: &Path) -> Option<(&str, u32, u32, bool)> {
    let (kind, version) = path.file_stem()?.to_str()?.rsplit_once('_')?;
    let (_, tested, stays) = DATABASES.iter().find(|(name, ..)| *name == kind)?;
    Some((kind, version.parse().ok()?, *tested, *stays))
}

/// What the databases still have of one operation.
struct Found {
    /// The ID and the description of rows that say the session is still there.
    unexpected: Vec<(String, String)>,
    leftovers: Vec<String>,
    /// By database, table and ID, only where Codex does not remove rows by itself.
    counts: HashMap<(PathBuf, String, String), usize>,
}

/// One result for each operation. Each file is read once.
fn scan(operations: &[&Operation], roots: &[Root]) -> Result<Vec<Found>, String> {
    let sessions = operations.iter().flat_map(|operation| &operation.sessions);
    let ids: Vec<_> = sessions.map(|session| session.id.as_str()).collect();
    let databases = codex::rows(roots, &ids)?;
    let found = operations.iter().map(|o| found(o, &databases));
    found.collect()
}

fn found(operation: &Operation, databases: &[codex::Database]) -> Result<Found, String> {
    let (mut unexpected, mut leftovers) = (Vec::new(), Vec::new());
    let mut counts = HashMap::new();
    for database in databases {
        let rows = match &database.rows {
            Ok(rows) => rows,
            Err(reason) if known_database(&database.path).is_none() => {
                leftovers.push(reason.clone());
                continue;
            }
            Err(reason) => return Err(reason.clone()),
        };
        let kind = known_database(&database.path).map(|(kind, ..)| kind);
        let steady = matches!(kind, Some("state" | "thread_history" | "goals" | "queue"));
        let own = |row: &&codex::Rows| operation.sessions.iter().any(|s| s.id == row.id);
        for codex::Rows { id, table, count } in rows.iter().filter(own) {
            let file = database.path.display();
            let line = format!("{count} row(s) of {id} in {file}, table {table}");
            if can_stay(&database.path, *count) {
                leftovers.push(line);
            } else {
                unexpected.push((id.clone(), line));
            }
            if steady {
                let place = (database.path.clone(), table.clone(), id.clone());
                counts.insert(place, *count);
            }
        }
    }
    Ok(Found {
        unexpected,
        leftovers,
        counts,
    })
}

fn verify_codex(
    operation: &Operation,
    before: &ProviderData,
    rows: &Found,
    after: Result<Found, String>,
    reported: &[&str],
    failure: Option<(Status, String)>,
) -> Done {
    let uncertain = |reason: String| {
        let failure = failure.iter().map(|(_, reason)| reason.clone());
        let reasons: Vec<_> = failure
            .chain([format!("the result cannot be checked: {reason}")])
            .collect();
        Done {
            status: Status::Unknown,
            reason: reasons.join("; "),
            leftovers: remaining(operation),
            surprise: true,
        }
    };
    let state = match codex::state(&before.roots) {
        Ok(state) => state,
        Err(reason) => return uncertain(reason),
    };
    let known: HashSet<_> = state.threads.iter().map(|t| t.id.as_str()).collect();

    let Found {
        unexpected,
        leftovers,
        counts,
    } = match after {
        Ok(found) => found,
        Err(reason) => return uncertain(reason),
    };
    let (mut gone, mut torn, mut denied) = (HashSet::new(), false, false);
    let mut left = Vec::new();
    for session in &operation.sessions {
        let id = session.id.as_str();
        let own = |path: &Path| {
            let name = path.file_name().and_then(OsStr::to_str);
            name.and_then(codex::thread_id) == Some(id)
        };
        let files = operation.files.iter().map(|planned| &planned.file.path);
        let (missing, present): (Vec<_>, Vec<_>) = files
            .filter(|path| own(path))
            .partition(|path| is_gone(path));
        let rows: Vec<_> = unexpected.iter().filter(|(of, _)| of == id).collect();
        if present.is_empty() && rows.is_empty() {
            gone.insert(id);
        } else {
            // It was refused as a whole, or something of it is gone.
            torn |= !missing.is_empty() || !known.contains(id);
            denied |= reported.contains(&id);
        }
        left.extend(present.into_iter().map(|path| shown(path.clone())));
        left.extend(rows.into_iter().map(|(_, line)| line.clone()));
    }

    let fewer = rows.counts.iter().any(|(place, count)| {
        let (path, _, id) = place;
        // A row of `state` can also name another session, and goes with that one.
        let shared = known_database(path).is_some_and(|(kind, ..)| kind == "state");
        !gone.contains(id.as_str())
            && (gone.is_empty() || !shared)
            && counts.get(place).is_none_or(|now| now < count)
    });
    torn |= fewer;

    let lost = lost_in_codex(operation, before, &state);
    let mut done = judge(gone.len(), operation.sessions.len(), failure, left, lost);
    if fewer {
        let reason = "some of its rows in Codex's databases are gone";
        add_reason(&mut done.reason, reason);
    }
    if torn && done.status == Status::Failed {
        done.status = Status::Partial;
    }
    done.surprise |= torn || denied;
    done.leftovers.extend(leftovers);
    if let Some(home) = ready_root(&before.roots, RootKind::CodexHome) {
        let index = home.join("session_index.jsonl");
        let index = index.display();
        match codex::names(home) {
            Ok(names) => {
                let ids = operation.sessions.iter().map(|s| &s.id);
                let listed = ids.filter(|id| names.contains_key(*id));
                let lines = listed.map(|id| format!("{index} still has an entry for {id}"));
                done.leftovers.extend(lines);
            }
            Err(error) => done
                .leftovers
                .push(format!("{index} cannot be read: {error}")),
        }
    }
    checked_roots(operation, done)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{
        model::{Origin, Provider},
        plan::{
            Plan, Version,
            tests::{A, B, C, D, Fixture, ids, tested, write},
        },
        proc::tests::{claude_app, claude_terminal, none},
        run::tests::build,
        store::{self, tests::junction},
    };
    use std::{
        cell::Cell,
        sync::OnceLock,
        time::{Instant, SystemTime},
    };

    /// Does what the file with the name of its last argument says, line by line. The file is in the
    /// folder in which the program runs.
    const FAKE: &str = r#"
use std::{env, fs, io::Write, process::exit, thread::sleep, time::Duration};

fn main() {
    let folder = env::current_dir().unwrap();
    let args: Vec<String> = env::args().skip(1).collect();
    let mut log = fs::File::options().append(true).create(true).open(folder.join("log")).unwrap();
    writeln!(log, "{}", args.join(" ")).unwrap();
    let script = folder.join(format!("{}.txt", args.last().unwrap()));
    for line in fs::read_to_string(script).unwrap().lines() {
        let parts: Vec<&str> = line.split('|').collect();
        match parts[0] {
            "show" => print!("{}", fs::read_to_string(parts[1]).unwrap()),
            "remove" => fs::remove_file(parts[1]).unwrap(),
            "remove folder" => fs::remove_dir_all(parts[1]).unwrap(),
            "rename" => fs::rename(parts[1], parts[2]).unwrap(),
            "copy" => drop(fs::copy(parts[1], parts[2]).unwrap()),
            "" => {}
            "sleep" => sleep(Duration::from_secs(60)),
            "complain" => {
                eprint!("{}", fs::read_to_string(parts[1]).unwrap());
                exit(1);
            }
            "fail" => {
                eprintln!("Error: refused\n");
                exit(1);
            }
            _ => exit(99),
        }
    }
}
"#;

    type OnFind = Box<dyn Fn(&Fixture, usize)>;

    pub struct Lab {
        pub fixture: Fixture,
        processes: Cell<fn() -> Processes>,
        /// Claude Code is started after this number of process lists.
        claude_after: usize,
        pub version: Cell<Version>,
        timeout: Duration,
        /// The user stops the batch when this number of operations has ended.
        stop_after: usize,
        /// Called each time that the program is looked up, with the number of earlier calls.
        on_find: OnFind,
        /// From the plan to its execution, as in the window.
        cache: Cell<Cache>,
    }

    impl Lab {
        fn new() -> Self {
            let fixture = Fixture::new();
            fs::create_dir(fixture.path("bin")).unwrap();
            Self {
                fixture,
                processes: Cell::new(none),
                claude_after: usize::MAX,
                version: Cell::new(Version(2, 1, 355)),
                timeout: Duration::from_secs(30),
                stop_after: usize::MAX,
                on_find: Box::new(|_, _| {}),
                cache: Cell::default(),
            }
        }

        /// A batch on Codex sessions, each on its own.
        pub fn codex(sessions: &[&str]) -> Self {
            let lab = Self::new();
            lab.version.set(Version(0, 179, 0));
            for id in sessions {
                lab.fixture.codex(id, false, "", "");
            }
            lab
        }

        pub fn script(&self, name: &str, lines: &[String]) {
            write(
                &self.fixture.path(&format!("bin/{name}.txt")),
                &(lines.join("\n") + "\n"),
            );
        }

        /// What Codex does for this session: `gone` lose their files, `rows` their rows. The
        /// databases of earlier calls must have been left as they are here.
        pub fn deletes(&self, id: &str, gone: &[&str], rows: &[&str]) {
            let mut lines: Vec<_> = gone
                .iter()
                .map(|id| format!("remove|{}", self.fixture.rollout(id).display()))
                .collect();
            let state = self.fixture.path("databases/state_5.sqlite");
            let after = self.fixture.path(&format!("bin/{id}.sqlite"));
            fs::copy(&state, &after).unwrap();
            let database = rusqlite::Connection::open(&after).unwrap();
            for id in rows {
                for sql in [
                    "DELETE FROM threads WHERE id = ?1",
                    "DELETE FROM thread_spawn_edges WHERE ?1 IN (parent_thread_id, child_thread_id)",
                ] {
                    database.execute(sql, [id]).unwrap();
                }
            }
            lines.push(format!("copy|{}|{}", after.display(), state.display()));
            self.script(id, &lines);
        }

        fn plan(&self, request: Request) -> Plan {
            let provider = match self.version.get().0 {
                0 => Provider::Codex,
                _ => Provider::Claude,
            };
            let mut cache = self.cache.take();
            let data = inventory::collect_one(&self.fixture.env(), provider, &mut cache, none);
            self.cache.set(cache);
            let plan = tested(&data, request);
            assert_eq!(plan.blocked, []);
            plan
        }

        pub fn program(&self) -> Program {
            // One for all: Windows checks each new program file, and all other starts wait.
            static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
            let program = PROGRAM.get_or_init(|| {
                let folder = std::env::current_exe().unwrap().with_file_name("fake");
                fs::create_dir_all(&folder).unwrap();
                build(&folder, FAKE)
            });
            Program {
                path: program.clone(),
                version: Some(self.version.get()),
            }
        }

        fn execute(&self, plan: &Plan) -> Vec<ItemResult> {
            let plan = plan
                .confirm(&[Acknowledgement::ProjectPurge, Acknowledgement::NewerVersion])
                .unwrap();
            let calls = Cell::new(0);
            let find = || {
                (self.on_find)(&self.fixture, calls.replace(calls.get() + 1));
                Ok(self.program())
            };
            let lists = Cell::new(0);
            let processes = || {
                if lists.replace(lists.get() + 1) < self.claude_after {
                    (self.processes.get())()
                } else {
                    claude_terminal()
                }
            };
            let access = Access {
                env: &self.fixture.env(),
                processes: &processes,
                find: &find,
                folder: &self.fixture.path("bin"),
                timeout: self.timeout,
                proceed: &|results| results.len() < self.stop_after,
            };
            execute(plan, &access, self.cache.take())
        }

        fn delete(&self, sessions: &[&str]) -> Vec<ItemResult> {
            self.execute(&self.plan(Request::Delete(&ids(sessions))))
        }

        /// The arguments of every start, without `--disable=plugins --no-daemon delete --force`.
        pub fn log(&self) -> Vec<String> {
            let log = fs::read_to_string(self.fixture.path("bin/log")).unwrap_or_default();
            let lines = log.lines().map(|line| {
                let id = line.strip_prefix("--disable=plugins --no-daemon delete --force ");
                id.unwrap_or(line).to_owned()
            });
            lines.collect()
        }

        fn dry_run(&self) -> Result<DryRun, String> {
            let project = self.fixture.path("my app");
            let folder = self.fixture.path("bin");
            let [_, data] = self.fixture.collect();
            dry_run(&self.program(), &data, &project, &folder, self.timeout)
        }

        fn purge(&self, dry_run: Result<DryRun, String>) -> Plan {
            let project = &self.fixture.path("my app");
            self.plan(Request::Purge { project, dry_run })
        }
    }

    fn statuses(results: &[ItemResult]) -> Vec<Status> {
        results.iter().map(|result| result.status).collect()
    }

    #[track_caller]
    fn assert_reason(result: &ItemResult, reason: &str) {
        assert!(result.reason.contains(reason), "{result:?}");
    }

    use Status::*;

    #[test]
    fn codex_sessions_are_deleted_and_known_leftovers_reported() {
        let lab = Lab::codex(&[A, C, D]);
        lab.fixture.codex(B, false, "subagent", A);
        for (name, rows) in [("turn_metadata_1", 3), ("logs_2", 1), ("logs_1", 2)] {
            let path = lab.fixture.path(&format!("databases/{name}.sqlite"));
            let database = rusqlite::Connection::open(path).unwrap();
            let sql = "CREATE TABLE t (body TEXT, \"odd \"\" name\" TEXT)";
            database.execute(sql, []).unwrap();
            for _ in 0..rows {
                let row = [&format!("{B} in a text"), B];
                database
                    .execute("INSERT INTO t VALUES (?1, ?2)", row)
                    .unwrap();
            }
        }
        lab.deletes(A, &[A, B], &[A, B]);
        lab.deletes(C, &[C], &[A, B, C]);
        let results = lab.delete(&[A, C]);
        assert_eq!(statuses(&results), [Deleted, Deleted], "{results:?}");
        assert_eq!(results[0].reason, "");
        assert_eq!(results[0].leftovers.len(), 3, "{results:?}");
        assert!(results[1].leftovers.is_empty());
        assert_eq!(lab.log(), [A, C]);
        assert!(lab.fixture.rollout(D).exists());
    }

    #[test]
    fn a_refused_command_does_not_change_other_results() {
        let lab = Lab::codex(&[A, B]);
        lab.script(A, &["fail".into()]);
        lab.deletes(B, &[B], &[B]);
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Failed, Deleted], "{results:?}");
        assert_reason(&results[0], "code 1: Error: refused");
        assert!(lab.fixture.rollout(A).exists());
    }

    #[test]
    fn a_stop_ends_the_batch_after_the_current_session() {
        let mut lab = Lab::codex(&[A, B, C]);
        lab.stop_after = 1;
        lab.deletes(A, &[A], &[A]);
        let results = lab.delete(&[A, B, C]);
        assert_eq!(
            statuses(&results),
            [Deleted, Skipped, Skipped],
            "{results:?}"
        );
        assert_reason(&results[2], "you stopped the batch");
        assert_eq!(lab.log(), [A]);
    }

    #[test]
    fn a_timeout_is_never_a_success() {
        let mut lab = Lab::codex(&[A, B]);
        lab.timeout = Duration::from_secs(3);
        // Codex deletes everything and then hangs.
        lab.deletes(A, &[A], &[A]);
        let path = lab.fixture.path(&format!("bin/{A}.txt"));
        let script = fs::read_to_string(&path).unwrap();
        fs::write(&path, script + "sleep\n").unwrap();
        let start = Instant::now();
        let results = lab.delete(&[A, B]);
        assert!(start.elapsed() < Duration::from_secs(30));
        assert_eq!(statuses(&results), [Unknown, Skipped], "{results:?}");
        assert_reason(&results[1], A);
        assert_eq!(lab.log(), [A]);
    }

    #[test]
    fn a_surprise_stops_the_batch() {
        type Prepare = fn(&Lab);
        let cases: [(Status, &str, Prepare); 6] = [
            // Exit code 0, but nothing happened.
            (Failed, "without an error", |lab| lab.script(A, &[])),
            (Partial, "without an error", |lab| lab.deletes(A, &[A], &[])),
            (Partial, "without an error", |lab| lab.deletes(A, &[], &[A])),
            // Rows in a table that Codex is expected to clean.
            (Partial, "without an error", |lab| {
                let path = lab.fixture.path("databases/goals_1.sqlite");
                let database = rusqlite::Connection::open(path).unwrap();
                let sql = format!("CREATE TABLE g (thread TEXT); INSERT INTO g VALUES ('{A}')");
                database.execute_batch(&sql).unwrap();
                lab.deletes(A, &[A], &[A]);
            }),
            (Deleted, "is gone too", |lab| lab.deletes(A, &[A, C], &[A])),
            (Deleted, "no longer lists", |lab| {
                lab.deletes(A, &[A], &[A, C])
            }),
        ];
        for (status, reason, prepare) in cases {
            let lab = Lab::codex(&[A, B, C]);
            prepare(&lab);
            let results = lab.delete(&[A, B]);
            assert_eq!(statuses(&results), [status, Skipped], "{results:?}");
            assert_reason(&results[0], reason);
            assert_reason(&results[1], "the batch stopped");
            assert_eq!(lab.log(), [A]);
            assert!(lab.fixture.rollout(B).exists());
        }
    }

    #[test]
    fn a_failed_command_that_took_rows_is_partial() {
        for takes in [true, false] {
            let lab = Lab::codex(&[A, B]);
            let history = lab.fixture.path("databases/thread_history_1.sqlite");
            let database = rusqlite::Connection::open(&history).unwrap();
            let sql =
                format!("CREATE TABLE h (thread TEXT); INSERT INTO h VALUES ('{A}'), ('{A}')");
            database.execute_batch(&sql).unwrap();
            drop(database);
            let after = lab.fixture.path("bin/history.sqlite");
            fs::copy(&history, &after).unwrap();
            if takes {
                // One of two rows.
                let database = rusqlite::Connection::open(&after).unwrap();
                let sql = "DELETE FROM h WHERE rowid = 1";
                database.execute(sql, []).unwrap();
            }
            let copy = format!("copy|{}|{}", after.display(), history.display());
            lab.script(A, &[copy, "fail".into()]);
            lab.deletes(B, &[B], &[B]);
            let results = lab.delete(&[A, B]);
            if takes {
                assert_eq!(statuses(&results), [Partial, Skipped], "{results:?}");
                assert_reason(&results[0], "rows in Codex's databases are gone");
            } else {
                assert_eq!(statuses(&results), [Failed, Deleted], "{results:?}");
            }
        }
    }

    /// A, which Codex deletes, and B. One table that Codex cleans and one that it does not, each with
    /// a row of A and two of B.
    fn two_with_rows() -> Lab {
        let lab = Lab::codex(&[A, B]);
        for name in ["thread_history_1", "turn_metadata_1"] {
            let path = lab.fixture.path(&format!("databases/{name}.sqlite"));
            let sql = format!(
                "CREATE TABLE h (thread TEXT); INSERT INTO h VALUES ('{A}'), ('{B}'), ('{B}')"
            );
            change(&path, &sql);
        }
        lab.deletes(A, &[A], &[A]);
        let script = lab.fixture.path(&format!("bin/{A}.txt"));
        let text = fs::read_to_string(&script).unwrap();
        fs::write(&script, text + &takes_history(&lab, "rowid = 1") + "\n").unwrap();
        lab
    }

    fn change(database: &Path, sql: &str) {
        let database = rusqlite::Connection::open(database).unwrap();
        database.execute_batch(sql).unwrap();
    }

    /// The line of a script that removes these rows of the history.
    fn takes_history(lab: &Lab, rows: &str) -> String {
        let after = lab.fixture.path(&format!("bin/{rows}.sqlite"));
        let history = lab.fixture.path("databases/thread_history_1.sqlite");
        fs::copy(&history, &after).unwrap();
        change(&after, &format!("DELETE FROM h WHERE {rows}"));
        format!("copy|{}|{}", after.display(), history.display())
    }

    #[test]
    fn one_scan_for_two_sessions_keeps_their_rows_apart() {
        let lab = two_with_rows();
        // Refused, but one of its two rows is gone.
        lab.script(B, &[takes_history(&lab, "rowid IN (1, 2)"), "fail".into()]);
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Deleted, Partial], "{results:?}");
        assert_reason(&results[1], "rows in Codex's databases are gone");
        assert_eq!(results[0].leftovers.len(), 1, "{results:?}");
        assert!(results[0].leftovers[0].starts_with(&format!("1 row(s) of {A}")));
        let mut lines = results[1].leftovers.iter();
        assert!(!lines.any(|line| line.contains(A)), "{results:?}");
    }

    #[test]
    fn a_change_between_two_sessions_is_seen() {
        type Change = fn(&Fixture);
        fn state(fixture: &Fixture, sql: &str) {
            let sql = format!("{sql} WHERE id = '{B}'");
            change(&fixture.path("databases/state_5.sqlite"), &sql);
        }
        let changes: [(Status, &str, Change); 7] = [
            (Skipped, "changed since the preview", |fixture| {
                let text = fs::read_to_string(fixture.rollout(B)).unwrap() + "{}\n";
                write(&fixture.rollout(B), &text);
            }),
            (Skipped, "does not list it", |fixture| {
                state(fixture, "DELETE FROM threads");
            }),
            (Skipped, "disagree on whether", |fixture| {
                state(fixture, "UPDATE threads SET archived = 1");
            }),
            (Skipped, "changed since the preview", |fixture| {
                fixture.codex(C, false, "subagent", B);
            }),
            // The recheck does not read this database, only the scan does.
            (Skipped, "history_1.sqlite cannot be read", |fixture| {
                let path = fixture.path("databases/thread_history_1.sqlite");
                fs::write(path, "not a database, but long enough").unwrap();
            }),
            (Skipped, "-journal file", |fixture| {
                let path = fixture.path("databases/thread_history_1.sqlite-journal");
                fs::write(path, "x").unwrap();
            }),
            // Not `Partial`: the row was gone before the command.
            (Failed, "refused", |fixture| {
                let path = fixture.path("databases/thread_history_1.sqlite");
                change(&path, "DELETE FROM h WHERE rowid = 2");
            }),
        ];
        for (status, reason, change) in changes {
            let mut lab = two_with_rows();
            lab.script(B, &["fail".into()]);
            lab.on_find = Box::new(move |fixture, call| {
                if call == 1 {
                    change(fixture);
                }
            });
            let results = lab.delete(&[A, B]);
            assert_eq!(statuses(&results), [Deleted, status], "{results:?}");
            assert_reason(&results[1], reason);
            assert_eq!(lab.log().len(), 1 + usize::from(status == Failed));
        }
    }

    #[test]
    fn a_skipped_session_that_is_gone_is_not_just_skipped() {
        let lab = Lab::codex(&[A, B, C]);
        lab.deletes(A, &[A, B], &[A, B]);
        let results = lab.delete(&[A, B, C]);
        assert_eq!(statuses(&results), [Deleted, Unknown, Skipped]);
        assert_reason(&results[1], "the batch stopped");
        assert_reason(&results[1], &format!("the data of {B} is gone"));
        assert_eq!(lab.log(), [A]);
    }

    #[test]
    fn entries_in_the_session_index_are_leftovers() {
        let lab = Lab::codex(&[A]);
        let index = lab.fixture.path("codex č 東/session_index.jsonl");
        let row = |id: &str| format!("{{\"id\":\"{id}\",\"thread_name\":\"a name\"}}\n");
        write(&index, &(row(A) + &row(B)));
        lab.deletes(A, &[A], &[A]);
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        let entry = format!("{} still has an entry for {A}", index.display());
        assert_eq!(results[0].leftovers, [entry]);

        // Codex leaves something that is not a file.
        let lab = Lab::codex(&[A]);
        let index = lab.fixture.path("codex č 東/session_index.jsonl");
        lab.deletes(A, &[A], &[A]);
        let script = lab.fixture.path(&format!("bin/{A}.txt"));
        let folder = lab.fixture.path("folder");
        fs::create_dir(&folder).unwrap();
        let text = fs::read_to_string(&script).unwrap();
        let rename = format!("rename|{}|{}\n", folder.display(), index.display());
        fs::write(&script, text + &rename).unwrap();
        let results = lab.delete(&[A]);
        // Only the last inventory makes it unknown.
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        assert_reason(&results[0], "the last check is incomplete");
        assert_eq!(results[0].leftovers.len(), 1, "{results:?}");
        assert!(results[0].leftovers[0].contains("session_index.jsonl cannot be read"));
    }

    #[test]
    fn storage_in_another_place_is_not_touched() {
        // The Claude home leads to another folder with the same files and times.
        let lab = claude();
        let home = lab.fixture.home("");
        let copies = ["first", "second"].map(|name| lab.fixture.path(name));
        fs::rename(&home, &copies[0]).unwrap();
        junction(&home, &copies[0]);
        let plan = lab.plan(Request::Delete(&ids(&[A, B])));
        fs::remove_dir(&home).unwrap();
        fs::rename(&copies[0], &copies[1]).unwrap();
        junction(&home, &copies[1]);
        let before = listing(&copies[1]);
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped, Skipped], "{results:?}");
        assert_reason(&results[0], "in another place");
        assert_eq!(listing(&copies[1]), before);

        // A target that cannot be found out is never the same.
        let [_, mut data] = lab.fixture.collect();
        let mut planned = Contents::clone(&tested(&data, Request::Delete(&ids(&[A]))));
        assert_eq!(same_roots(&planned, &data), Ok(()));
        planned.targets[0] = None;
        data.targets[0] = None;
        let folder = data.roots[0].ready().unwrap().display();
        let unknown = Err(format!("the real place of {folder} cannot be found out"));
        assert_eq!(same_roots(&planned, &data), unknown);

        // Codex gets another folder with an equal database, or one without the session.
        for equal in [true, false] {
            let lab = Lab::codex(&[A]);
            lab.deletes(A, &[A], &[A]);
            let plan = lab.plan(Request::Delete(&ids(&[A])));
            let other = lab.fixture.path("other");
            fs::create_dir(&other).unwrap();
            let source = if equal {
                lab.fixture.path("databases/state_5.sqlite")
            } else {
                fs::remove_file(lab.fixture.rollout(A)).unwrap();
                lab.fixture.path(&format!("bin/{A}.sqlite"))
            };
            fs::copy(source, other.join("state_5.sqlite")).unwrap();
            let config = format!("sqlite_home = '{}'\n", other.display());
            write(&lab.fixture.path("codex č 東/config.toml"), &config);
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [Skipped], "{results:?}");
            assert_reason(&results[0], "in another place");
            assert_eq!(lab.log(), [""; 0]);
        }
    }

    #[test]
    fn a_log_folder_can_appear_between_two_sessions() {
        let mut lab = Lab::codex(&[A, B]);
        let config = format!("log_dir = '{}'\n", lab.fixture.path("logs").display());
        write(&lab.fixture.path("codex č 東/config.toml"), &config);
        lab.deletes(A, &[A], &[A]);
        lab.deletes(B, &[B], &[A, B]);
        lab.on_find = Box::new(|fixture, call| {
            if call == 1 {
                fs::create_dir(fixture.path("logs")).unwrap();
            }
        });
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Deleted, Deleted], "{results:?}");
    }

    #[test]
    fn an_unreadable_database_makes_the_result_unknown() {
        let lab = Lab::codex(&[A, B]);
        let state = lab.fixture.path("databases/state_5.sqlite");
        let damaged = lab.fixture.path("bin/damaged");
        fs::write(&damaged, "not a database, but long enough").unwrap();
        let line = format!("copy|{}|{}", damaged.display(), state.display());
        lab.script(A, &[line]);
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Unknown, Skipped], "{results:?}");
        assert_reason(
            &results[0],
            "state_5.sqlite cannot be read: file is not a database",
        );
    }

    #[test]
    fn side_chats_go_first_and_a_failure_keeps_the_parent() {
        let lab = || {
            let lab = Lab::codex(&[A, C]);
            lab.fixture.codex(D, false, "side chat", A);
            lab
        };
        let good = lab();
        good.deletes(D, &[D], &[D]);
        good.deletes(A, &[A], &[A, D]);
        let results = good.delete(&[A]);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert_eq!(good.log(), [D, A]);

        let refused = lab();
        refused.script(D, &["fail".into()]);
        refused.deletes(C, &[C], &[C]);
        let results = refused.delete(&[A, C]);
        assert_eq!(statuses(&results), [Failed, Deleted], "{results:?}");
        assert_eq!(refused.log(), [D, C]);
        assert!(refused.fixture.rollout(A).exists());

        // Codex reports a success, but the side chat is still there.
        let silent = lab();
        silent.script(D, &[]);
        let results = silent.delete(&[A, C]);
        assert_eq!(statuses(&results), [Failed, Skipped], "{results:?}");
        assert_eq!(silent.log(), [D]);

        // Only the parent is refused. That is a clear state, so the batch goes on.
        let parent = lab();
        parent.deletes(D, &[D], &[D]);
        parent.script(A, &["fail".into()]);
        parent.deletes(C, &[C], &[C, D]);
        let results = parent.delete(&[A, C]);
        assert_eq!(statuses(&results), [Partial, Deleted], "{results:?}");

        // The side chat's command also takes an unrelated session.
        let damaged = lab();
        damaged.deletes(D, &[D, C], &[D, C]);
        damaged.deletes(A, &[A], &[A, C, D]);
        let results = damaged.delete(&[A]);
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_reason(&results[0], "is gone too");
        assert_eq!(damaged.log(), [D]);
        assert!(damaged.fixture.rollout(A).exists());

        // The parent changes while its side chat is deleted.
        let mut changed = lab();
        changed.deletes(D, &[D], &[D]);
        changed.on_find = Box::new(|fixture, call| {
            if call == 1 {
                write(&fixture.path("codex č 東/config.toml"), "sqlite_home = 5");
            }
        });
        let results = changed.delete(&[A]);
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_eq!(changed.log(), [D]);
    }

    #[test]
    fn a_codex_session_that_changed_after_the_preview_is_skipped() {
        type Change = fn(&Lab);
        let changes: [(&str, Change); 7] = [
            ("changed since the preview", |lab| {
                let path = lab.fixture.rollout(A);
                let text = fs::read_to_string(&path).unwrap() + "{}\n";
                fs::write(path, text).unwrap();
            }),
            ("changed since the preview", |lab| {
                let file = fs::File::options()
                    .write(true)
                    .open(lab.fixture.rollout(A))
                    .unwrap();
                file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
            }),
            ("changed since the preview", |lab| {
                lab.fixture.codex(C, false, "subagent", A);
            }),
            ("changed since the preview", |lab| {
                lab.fixture.codex(C, false, "side chat", A);
            }),
            ("is a fork", |lab| lab.fixture.codex(C, false, "fork", A)),
            ("older", |lab| lab.version.set(Version(0, 178, 0))),
            ("version has changed", |lab| {
                lab.version.set(Version(0, 181, 0))
            }),
        ];
        for (reason, change) in changes {
            let lab = Lab::codex(&[A]);
            let plan = lab.plan(Request::Delete(&ids(&[A])));
            change(&lab);
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [Skipped], "{reason}");
            assert_reason(&results[0], reason);
            assert_eq!(lab.log(), [""; 0]);
            assert!(lab.fixture.rollout(A).exists());
        }

        // Another process opens it.
        let lab = Lab::codex(&[A, B]);
        let plan = lab.plan(Request::Delete(&ids(&[A, B])));
        let lock = format!("codex č 東/thread-writer-locks/{A}.lock");
        let lock = lab.fixture.path(&lock);
        write(&lock, "");
        let held = fs::File::open(&lock).unwrap();
        held.try_lock().unwrap();
        lab.deletes(B, &[B], &[B]);
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped, Deleted], "{results:?}");
        assert_reason(&results[0], "it is open");
    }

    /// What Codex does to move this session: its file, its row, or both.
    fn moves(lab: &Lab, id: &str, archived: bool, file: bool, row: bool) {
        let active = lab.fixture.rollout(id);
        let folder = lab.fixture.path("codex č 東/archived_sessions");
        fs::create_dir_all(&folder).unwrap();
        let stored = folder.join(active.file_name().unwrap());
        let (from, to) = if archived {
            (active, stored)
        } else {
            (stored, active)
        };
        let state = lab.fixture.path("databases/state_5.sqlite");
        let after = lab.fixture.path(&format!("bin/{id}.sqlite"));
        fs::copy(&state, &after).unwrap();
        let database = rusqlite::Connection::open(&after).unwrap();
        let sql = "UPDATE threads SET archived = ?2, rollout_path = ?3 WHERE id = ?1";
        let values = (id, archived, to.to_str());
        database.execute(sql, values).unwrap();
        drop(database);
        let mut lines = Vec::new();
        if file {
            lines.push(format!("copy|{}|{}", from.display(), to.display()));
            lines.push(format!("remove|{}", from.display()));
        }
        if row {
            lines.push(format!("copy|{}|{}", after.display(), state.display()));
        }
        lab.script(id, &lines);
    }

    #[test]
    fn a_session_moves_to_the_archive_and_back() {
        let lab = Lab::codex(&[A, B]);
        let content = fs::read(lab.fixture.rollout(A)).unwrap();
        for (archived, status) in [(true, Archived), (false, Unarchived)] {
            moves(&lab, A, archived, true, true);
            let id = ids(&[A]);
            let plan = lab.plan(if archived {
                Request::Archive(&id)
            } else {
                Request::Unarchive(&id)
            });
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [status], "{results:?}");
            assert_eq!(results[0].reason, "");
            // Nothing is freed, and it stays in the list.
            assert_eq!(results[0].before, Some(content.len() as u64));
            assert_eq!(results[0].reclaimed(), Some(0));
            assert_eq!(lab.fixture.rollout(A).exists(), !archived);
        }
        assert_eq!(fs::read(lab.fixture.rollout(A)).unwrap(), content);
        assert_eq!(
            lab.log(),
            ["archive", "unarchive"]
                .map(|command| format!("--disable=plugins --no-daemon {command} {A}"))
        );
    }

    #[test]
    fn only_a_complete_move_is_archived() {
        type Prepare = fn(&Lab);
        let cases: [(Status, Status, &str, Prepare); 6] = [
            // A refusal is a normal result, so the batch goes on.
            (Failed, Archived, "refused", |lab| {
                lab.script(A, &["fail".into()])
            }),
            (Failed, Skipped, "did not move", |lab| lab.script(A, &[])),
            (Partial, Skipped, "one clear place", |lab| {
                moves(lab, A, true, true, false)
            }),
            (Partial, Skipped, "one clear place", |lab| {
                moves(lab, A, true, false, true)
            }),
            (Archived, Skipped, "moved too", |lab| {
                moves(lab, A, true, true, true);
                let script = lab.fixture.path(&format!("bin/{A}.txt"));
                let mut text = fs::read_to_string(&script).unwrap();
                text += &format!("remove|{}\n", lab.fixture.rollout(C).display());
                // The other session is gone from the database too.
                let state = lab.fixture.path(&format!("bin/{A}.sqlite"));
                let database = rusqlite::Connection::open(state).unwrap();
                let sql = "DELETE FROM threads WHERE id = ?1";
                database.execute(sql, [C]).unwrap();
                fs::write(script, text).unwrap();
            }),
            (Unknown, Skipped, "cannot be checked", |lab| {
                let damaged = lab.fixture.path("bin/damaged");
                fs::write(&damaged, "not a database, but long enough").unwrap();
                let state = lab.fixture.path("databases/state_5.sqlite");
                let line = format!("copy|{}|{}", damaged.display(), state.display());
                lab.script(A, &[line]);
            }),
        ];
        for (first, second, reason, prepare) in cases {
            let lab = Lab::codex(&[A, B, C]);
            moves(&lab, B, true, true, true);
            prepare(&lab);
            let results = lab.execute(&lab.plan(Request::Archive(&ids(&[A, B]))));
            assert_eq!(statuses(&results), [first, second], "{results:?}");
            assert_reason(&results[0], reason);
        }

        // One of two files moves back.
        let lab = Lab::codex(&[B]);
        lab.fixture.codex(A, true, "", "");
        let folder = lab.fixture.path("codex č 東/archived_sessions");
        let name = lab.fixture.rollout(A);
        let first = folder.join(name.file_name().unwrap());
        let second = format!("rollout-2026-12-13T12-00-00-{A}_{C}.jsonl");
        fs::copy(first, folder.join(second)).unwrap();
        moves(&lab, A, false, true, true);
        let results = lab.execute(&lab.plan(Request::Unarchive(&ids(&[A]))));
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_reason(&results[0], "one clear place");

        let mut lab = Lab::codex(&[A]);
        lab.timeout = Duration::from_secs(3);
        lab.script(A, &["sleep".into()]);
        let results = lab.execute(&lab.plan(Request::Archive(&ids(&[A]))));
        assert_eq!(statuses(&results), [Unknown], "{results:?}");

        // It changed after the preview.
        let lab = Lab::codex(&[A]);
        let plan = lab.plan(Request::Archive(&ids(&[A])));
        let path = lab.fixture.rollout(A);
        let text = fs::read_to_string(&path).unwrap() + "{}\n";
        fs::write(path, text).unwrap();
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped], "{results:?}");
        assert_eq!(lab.log(), [""; 0]);
    }

    #[test]
    fn a_kept_copy_is_said_next_to_deleted() {
        let lab = claude();
        let copy = lab
            .fixture
            .home(&format!("projects/p/{A}.jsonl.superseded.1"));
        write(&copy, "the whole conversation");
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Deleted, Deleted], "{results:?}");
        assert_reason(&results[0], "can hold the whole conversation");
        assert_reason(&results[0], copy.to_str().unwrap());
        // Not on the other one, and the shared memory is not a copy.
        assert_eq!(results[1].reason, "");
        assert!(copy.exists());
    }

    #[test]
    fn space_is_measured_and_blocked_items_are_reported() {
        use std::os::windows::fs::OpenOptionsExt;
        let lab = claude();
        let [_, data] = lab.fixture.collect();
        let plan = tested(&data, Request::Delete(&ids(&[A, B, C])));
        assert_eq!(plan.blocked.len(), 1);
        let transcript = plan.operations[0].files.last().unwrap().clone();
        let mut options = fs::File::options();
        let held = options.read(true).share_mode(1);
        let held = held.open(&transcript.file.path).unwrap();
        let results = lab.execute(&plan);
        assert_eq!(
            statuses(&results),
            [Partial, Deleted, Skipped],
            "{results:?}"
        );
        let planned = plan.operations[0].reclaimed;
        assert_eq!(results[0].before, Some(planned));
        assert_eq!(results[0].after, Some(transcript.file.size));
        assert_eq!(results[1].reclaimed(), Some(plan.operations[1].reclaimed));
        assert_eq!(results[2].item, C);
        assert_eq!(results[2].reclaimed(), None);
        drop(held);

        let lab = purge_lab();
        let plan = lab.purge(lab.dry_run());
        let results = lab.execute(&plan);
        // With the memory.
        assert_eq!(results[0].reclaimed(), Some(plan.reclaimed()));
    }

    pub fn claude() -> Lab {
        let lab = Lab::new();
        lab.fixture.claude_project();
        lab
    }

    /// Every path below the fixture.
    fn listing(folder: &Path) -> BTreeSet<PathBuf> {
        let mut found = BTreeSet::new();
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                found.extend(listing(&path));
            }
            found.insert(path);
        }
        found
    }

    #[test]
    fn claude_sessions_lose_exactly_the_listed_files() {
        let lab = claude();
        let root = lab.fixture.path("");
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let operation = &plan.operations[0];
        let mut expected = listing(&root);
        for path in operation.files.iter().map(|f| &f.file.path) {
            assert!(expected.remove(path));
        }
        for folder in &operation.folders {
            assert!(expected.remove(&folder.path));
        }
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert_eq!(
            (results[0].reason.as_str(), results[0].leftovers.len()),
            ("", 0)
        );
        assert_eq!(listing(&root), expected);
        assert!(expected.contains(&lab.fixture.home(&format!("projects/p/{B}.jsonl"))));
        // Claude Code itself is never started for this.
        assert_eq!(lab.log(), [""; 0]);
    }

    #[test]
    fn a_claude_session_that_changed_after_the_preview_is_skipped() {
        type Change = fn(&Lab);
        let changes: [(&str, Change); 7] = [
            ("changed since the preview", |lab| {
                let path = lab.fixture.home(&format!("tasks/{A}/1.json"));
                write(&path, "123456");
            }),
            ("changed since the preview", |lab| {
                write(&lab.fixture.home(&format!("tasks/{A}/2.json")), "x");
            }),
            ("changed since the preview", |lab| {
                write(&lab.fixture.home(&format!("session-env/{A}/x.sh")), "x");
            }),
            ("changed since the preview", |lab| {
                fs::remove_file(lab.fixture.home(&format!("debug/{A}.txt"))).unwrap();
            }),
            ("is a link", |lab| {
                let outside = lab.fixture.path("outside");
                write(&outside.join("precious.txt"), "x");
                junction(&lab.fixture.home(&format!("tasks/{A}/link")), &outside);
            }),
            // An equal folder behind a junction.
            ("unexpected type", |lab| {
                let folder = lab.fixture.home(&format!("tasks/{A}"));
                fs::rename(&folder, lab.fixture.path("moved")).unwrap();
                junction(&folder, &lab.fixture.path("moved"));
            }),
            ("quit the app", |lab| lab.processes.set(claude_app)),
        ];
        for (reason, change) in changes {
            let lab = claude();
            let plan = lab.plan(Request::Delete(&ids(&[A, B])));
            change(&lab);
            let before = listing(&lab.fixture.path(""));
            let results = lab.execute(&plan);
            assert_eq!(results[0].status, Skipped, "{results:?}");
            assert_reason(&results[0], reason);
            let mut after = listing(&lab.fixture.path(""));
            if results[1].status == Deleted {
                after.insert(lab.fixture.home(&format!("projects/p/{B}.jsonl")));
            } else {
                // The running app blocks every session.
                assert_reason(&results[1], reason);
            }
            assert_eq!(after, before);
        }
    }

    #[test]
    fn a_locked_file_keeps_the_transcript() {
        use std::os::windows::fs::OpenOptionsExt;
        let lab = claude();
        let plan = lab.plan(Request::Delete(&ids(&[A, B])));
        let files = &plan.operations[0].files;
        let transcript = &files.last().unwrap().file.path;
        let lock = |path: &Path| {
            // Others may read it, but not delete it.
            let mut options = fs::File::options();
            options.read(true).share_mode(1).open(path).unwrap()
        };
        let locked = &files[files.len() - 2].file.path;
        let held = lock(locked);
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Partial, Deleted], "{results:?}");
        assert_reason(&results[0], locked.to_str().unwrap());
        assert!(results[0].leftovers.contains(&shown(transcript.clone())));
        assert!(transcript.exists());
        drop(held);
        // It is still listed, so it can be tried again.
        let held = lock(transcript);
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Failed], "{results:?}");
        drop(held);
        assert_eq!(statuses(&lab.delete(&[A])), [Deleted]);
    }

    #[test]
    fn a_file_that_appears_during_the_deletion_keeps_the_transcript() {
        let lab = claude();
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let operation = &plan.operations[0];
        let late = lab.fixture.home(&format!("tasks/{A}/late.json"));
        write(&late, "x");
        let error = remove(&operation.files, &operation.folders, &none).unwrap_err();
        assert!(error.contains("late.json is not in the plan"), "{error}");
        let transcript = &operation.files.last().unwrap().file.path;
        assert_eq!(remaining(operation).len(), 1 + operation.folders.len());
        assert!(transcript.exists() && late.exists());
    }

    #[test]
    fn a_transcript_that_grew_after_the_recheck_is_not_deleted() {
        let lab = claude();
        let plan = lab.plan(Request::Delete(&ids(&[A])));
        let operation = &plan.operations[0];
        let transcript = &operation.files.last().unwrap().file.path;
        let grown = fs::read_to_string(transcript).unwrap() + "more";
        write(transcript, &grown);
        let error = remove(&operation.files, &operation.folders, &none).unwrap_err();
        assert!(error.contains("has changed"), "{error}");
        assert_eq!(fs::read_to_string(transcript).unwrap(), grown);
    }

    #[test]
    fn claude_code_that_starts_late_keeps_the_transcript_and_the_project() {
        for (id, status) in [(A, Partial), (B, Failed)] {
            let mut lab = claude();
            lab.claude_after = 1;
            let results = lab.delete(&[id]);
            assert_eq!(statuses(&results), [status], "{results:?}");
            assert_reason(&results[0], "Claude Code is running");
            let transcript = lab.fixture.home(&format!("projects/p/{id}.jsonl"));
            assert!(transcript.exists());
        }

        let mut lab = purge_lab();
        lab.claude_after = 2;
        let plan = lab.purge(lab.dry_run());
        let before = listing(&lab.fixture.home(""));
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped], "{results:?}");
        assert_reason(&results[0], "Claude Code is running");
        assert_eq!(listing(&lab.fixture.home("")), before);
        assert!(!lab.log().iter().any(|line| line.ends_with("--yes")));
    }

    #[test]
    fn a_session_that_comes_back_is_not_deleted() {
        let mut lab = claude();
        lab.on_find = Box::new(|fixture, call| {
            // A client writes A again while B is next.
            if call == 1 {
                fixture.claude("my app", A);
            }
        });
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Partial, Deleted], "{results:?}");
        assert_reason(&results[0], "listed again");
    }

    /// `bare_project` with a program that purges its memory, prompts and entry.
    pub fn bare_lab() -> Lab {
        let lab = Lab::new();
        lab.fixture.bare_project();
        let all = "project transcripts (.jsonl) and memory/";
        let text = lab.fixture.bare_dry_run(Some(all), &[], "");
        write(&lab.fixture.path("bin/plan"), &text);
        let show = format!("show|{}", lab.fixture.path("bin/plan").display());
        lab.script("--dry-run", &[show]);
        write(&lab.fixture.path("bin/settings"), r#"{"projects": {}}"#);
        lab.script(
            "--yes",
            &[
                format!("remove folder|{}", lab.fixture.bare_folder().display()),
                new_settings(&lab),
            ],
        );
        nothing_after(&lab);
        lab
    }

    fn new_settings(lab: &Lab) -> String {
        let (new, old) = (
            lab.fixture.path("bin/settings"),
            lab.fixture.home(".claude.json"),
        );
        format!("copy|{}|{}", new.display(), old.display())
    }

    #[test]
    fn a_project_without_sessions_is_purged_and_checked() {
        let edit = |lab: &Lab, change: &dyn Fn(String) -> String| {
            let script = lab.fixture.path("bin/--yes.txt");
            fs::write(&script, change(fs::read_to_string(&script).unwrap())).unwrap();
        };
        let lab = bare_lab();
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert!(!lab.fixture.bare_folder().exists());

        // The program says that all went well, but the entry is still there.
        let lab = bare_lab();
        edit(&lab, &|text| text.replace(&(new_settings(&lab) + "\n"), ""));
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_reason(&results[0], "claude purge");

        // Or the settings are gone or damaged, and no dry run may make new ones.
        for settings in ["", "{"] {
            let lab = bare_lab();
            write(&lab.fixture.path("bin/settings"), settings);
            let results = lab.execute(&lab.purge(lab.dry_run()));
            assert_eq!(statuses(&results), [Unknown], "{results:?}");
            assert!(lab.log().last().unwrap().ends_with("--yes"));
        }

        // Nothing changed, with memory and without any file.
        for memory in [true, false] {
            let lab = bare_lab();
            if !memory {
                fs::remove_dir_all(lab.fixture.bare_folder()).unwrap();
                let text = lab.fixture.bare_dry_run(None, &[], "");
                fs::write(lab.fixture.path("bin/plan"), text).unwrap();
            }
            lab.script("--yes", &["fail".into()]);
            let results = lab.execute(&lab.purge(lab.dry_run()));
            assert_eq!(statuses(&results), [Failed], "{results:?}");
        }
    }

    #[test]
    fn a_project_without_sessions_needs_readable_settings() {
        let lab = bare_lab();
        let plan = lab.purge(lab.dry_run());
        let settings = lab.fixture.home(".claude.json");
        let saved = fs::read(&settings).unwrap();
        let started = lab.log().len();
        for (file, text) in [(".claude.json", "{"), (".config.json", "{}")] {
            write(&lab.fixture.home(file), text);
            assert!(
                lab.dry_run()
                    .unwrap_err()
                    .starts_with("no dry run was made")
            );
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [Skipped], "{results:?}");
            fs::write(&settings, &saved).unwrap();
        }
        fs::remove_file(lab.fixture.home(".config.json")).unwrap();
        // Another program removed the entry.
        fs::write(&settings, r#"{"projects": {}}"#).unwrap();
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        assert!(
            !lab.log()[started..]
                .iter()
                .any(|line| line.ends_with("--yes"))
        );
        assert!(lab.fixture.bare_folder().join("memory/MEMORY.md").exists());
    }

    /// `claude_project` with a program that purges it.
    pub fn purge_lab() -> Lab {
        let lab = claude();
        let text = lab.fixture.dry_run(" and memory/", &[], "");
        write(&lab.fixture.path("bin/plan"), &text);
        let show = format!("show|{}", lab.fixture.path("bin/plan").display());
        lab.script("--dry-run", &[show]);
        let folder = |name: &str| format!("remove folder|{}", lab.fixture.home(name).display());
        let debug = lab.fixture.home(&format!("debug/{A}.txt"));
        lab.script(
            "--yes",
            &[
                folder("projects/p"),
                folder(&format!("tasks/{A}")),
                format!("remove|{}", debug.display()),
                // Now the dry run has a form that MASKL does not know.
                format!("remove|{}", lab.fixture.path("bin/plan").display()),
                format!(
                    "copy|{}|{}",
                    lab.fixture.path("bin/log").display(),
                    lab.fixture.path("bin/plan").display()
                ),
            ],
        );
        lab
    }

    #[test]
    fn a_purge_repeats_its_dry_run() {
        let lab = purge_lab();
        let upload = lab.fixture.home(&format!("uploads/{A}/a.png"));
        write(&upload, "x");
        let plan = lab.purge(lab.dry_run());
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        assert_reason(&results[0], "the result cannot be checked: the dry run");
        assert_reason(&results[0], "can hold the whole conversation");
        let project = lab.fixture.path("my app").display().to_string();
        assert_eq!(results[0].item, project);
        assert_eq!(
            lab.log(),
            ["--dry-run", "--dry-run", "--yes", "--dry-run"]
                .map(|mode| format!("purge {project} {mode}"))
        );
        let unchecked = "the prompts and the settings entry were not checked";
        assert_eq!(results[0].leftovers, [unchecked]);
        // The dry run did not list it.
        let temp = lab.fixture.path(&format!("tmp/claude/2fee/{A}/x.output"));
        assert!(temp.exists());
    }

    #[test]
    fn only_the_exact_reply_means_nothing_is_left() {
        let lab = purge_lab();
        let (project, home) = (lab.fixture.path("my app"), lab.fixture.home(""));
        let sentence = |project: &Path, home: &Path| {
            let (project, home) = (project.display(), home.display());
            format!("No Claude Code project data found for {project} under {home}.\n")
        };
        let good = sentence(&project, &home);
        nothing_after(&lab);
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        assert_eq!(results[0].reason, "");
        assert_eq!(results[0].leftovers, [""; 0]);

        let [_, data] = lab.fixture.collect();
        let check = |code, stdout: &str, stderr: &str, truncated| {
            let output = run::Output {
                outcome: Outcome::Exited(code),
                stdout: stdout.into(),
                stderr: stderr.into(),
                truncated,
            };
            nothing_left(&output, &project, &data.roots).is_some()
        };
        assert!(check(1, "", &good, false));
        for (code, stdout, stderr, truncated) in [
            (0, "", good.clone(), false),
            (2, "", good.clone(), false),
            (1, "\n", good.clone(), false),
            (1, "", good.clone(), true),
            (1, "", String::new(), false),
            (1, "", format!("{good}Warning: x\n"), false),
            (1, "", format!("Warning: x\n{good}"), false),
            (1, "", sentence(&home, &home), false),
            (1, "", sentence(&project, &project), false),
        ] {
            assert!(!check(code, stdout, &stderr, truncated), "{code} {stderr}");
        }
    }

    #[test]
    fn known_notes_about_other_projects_do_not_hide_that_nothing_is_left() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let roots = [store::root(
            RootKind::ClaudeHome,
            Origin::Environment,
            home.into(),
        )];
        let check = |project: &str, before: &str, notes: &str| {
            let home = home.display();
            let project = Path::new(project);
            let shown = project.display().to_string().replace('/', "\\");
            let output = run::Output {
                outcome: Outcome::Exited(1),
                stdout: Vec::new(),
                stderr: format!(
                    "{before}No Claude Code project data found for {shown} under {home}.\n{notes}"
                )
                .into(),
                truncated: false,
            };
            nothing_left(&output, project, &roots)
        };
        // Printed by Claude Code 2.1.358, with shorter folders.
        let similar = r"Sessions stay for a folder with a similar name: D:\t\project\my_app
  If that's this project's old path, run `claude purge <path>` for it too.
These stay, because they may belong to D:\t\project\my_app:
  D:\t\claude\projects\D--t-project-my-app\memory
  If no other project needs them, delete them by hand.
";
        let subfolder = r"Memory stays in D:\t\claude\projects\D--t-project-repo\memory
  It belongs to D:\t\project\repo, whose subfolders and worktrees share it.
";
        let repository = r"Transcripts stay for sessions in D:\t\project\side
Git's worktree list can be wrong or miss some worktrees, such as removed ones.
Check that each path belongs to this project, then run `claude purge <path>`.
";
        let parent = r"Memory stays in D:\t\claude\projects\D--t-project-parent-below\memory
  It belongs to D:\t\project\parent\below, whose subfolders and worktrees may share it.
";
        for (project, notes) in [
            (r"D:\t\project\my-app", similar),
            ("D:/t/project/my-app", similar),
            (r"D:\t\project\repo\sub", subfolder),
            (r"D:\t\project\repo", repository),
            // The note names a folder below it.
            (r"D:\t\project\parent", parent),
        ] {
            let found = check(project, "", notes).unwrap();
            assert_eq!(found.len(), notes.lines().count());
            assert_eq!(check(project, "Warning: x\n", notes), None);
            for more in [
                "Something new",
                "  dir:    D:\\x",
                "",
                "D:\\x\\memory",
                "  2 prompt(s) typed in this project",
            ] {
                assert_eq!(check(project, "", &format!("{notes}{more}\n")), None);
            }
        }
        // A listed path must be a memory folder.
        let other = similar.replace(r"my-app\memory", r"my-app\x.jsonl");
        assert_eq!(check(r"D:\t\project\my-app", "", &other), None);
        let relative = similar.replace(r"  D:\t\claude", "  claude");
        assert_eq!(check(r"D:\t\project\my-app", "", &relative), None);
        // A note about the purged project itself.
        for (project, notes) in [
            (r"D:\t\project\my_app", similar),
            (r"d:\t\project\repo", subfolder),
            (r"D:\t\project\side", repository),
            (r"D:\t\project\parent\below", parent),
        ] {
            assert_eq!(check(project, "", notes), None, "{project}");
        }
    }

    #[test]
    fn a_purge_is_checked_for_every_spelling_of_the_project() {
        let lab = purge_lab();
        lab.fixture.claude("MY APP", C);
        let project = lab.fixture.path("my app");
        let home = lab.fixture.home("");
        let (shown, home) = (project.display(), home.display());
        let reply = lab.fixture.path("bin/reply");
        // The right answer for one spelling proves nothing for the other one.
        write(
            &reply,
            &format!("No Claude Code project data found for {shown} under {home}.\n"),
        );
        lab.script("purged", &[format!("complain|{}", reply.display())]);
        let script = lab.fixture.path("bin/--yes.txt");
        let copy = format!(
            "copy|{}|{}\n",
            lab.fixture.path("bin/purged.txt").display(),
            lab.fixture.path("bin/--dry-run.txt").display()
        );
        let text = fs::read_to_string(&script).unwrap();
        fs::write(&script, text + &copy).unwrap();
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        let other = lab.fixture.path("MY APP");
        let log = lab.log();
        assert_eq!(
            log[log.len() - 2..],
            [&project, &other].map(|path| format!("purge {} --dry-run", path.display()))
        );
        assert_eq!(log.iter().filter(|l| l.ends_with("--yes")).count(), 1);
    }

    #[test]
    fn a_changed_project_is_not_purged() {
        let rewrite = |lab: &Lab, text: &str| write(&lab.fixture.path("bin/plan"), text);
        type Change<'a> = (&'a str, &'a dyn Fn(&Lab));
        let changes: [Change; 10] = [
            // Only one more note.
            ("new since the preview", &|lab| {
                let text = lab.fixture.dry_run(" and memory/", &[], "Something new\n");
                rewrite(lab, &text);
            }),
            ("settings entry of D:/other", &|lab| {
                let item = "  config: projects[\"D:/other\"]";
                rewrite(lab, &lab.fixture.dry_run(" and memory/", &[item], ""));
            }),
            ("unknown form", &|lab| rewrite(lab, "")),
            ("dry run failed", &|lab| {
                lab.script("--dry-run", &["fail".into()])
            }),
            // The dry run does not show the size of the memory.
            ("data has changed", &|lab| {
                write(&lab.fixture.home("projects/p/memory/MEMORY.md"), "123456");
            }),
            // Another file of the same size.
            ("data has changed", &|lab| {
                let path = lab.fixture.home("projects/p/memory/MEMORY.md");
                write(&path, "54321");
                let file = fs::File::options().write(true).open(path).unwrap();
                file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
            }),
            ("data has changed", &|lab| lab.fixture.claude("my app", C)),
            ("2.1.352 can purge", &|lab| {
                lab.version.set(Version(2, 1, 352))
            }),
            ("quit the app", &|lab| lab.processes.set(claude_app)),
            ("not certain", &|lab| lab.processes.set(claude_terminal)),
        ];
        for (reason, change) in changes {
            let lab = purge_lab();
            let plan = lab.purge(lab.dry_run());
            change(&lab);
            let before = listing(&lab.fixture.home(""));
            let results = lab.execute(&plan);
            assert_eq!(statuses(&results), [Skipped], "{reason}: {results:?}");
            assert_reason(&results[0], reason);
            assert_eq!(listing(&lab.fixture.home("")), before);
            assert!(!lab.log().iter().any(|line| line.ends_with("--yes")));
        }
    }

    #[test]
    fn a_purge_must_also_clean_the_shared_files() {
        let lab = purge_lab();
        let other = lab.fixture.home(&format!("projects/other/{C}.jsonl"));
        let row = serde_json::json!(
            {"type": "user", "sessionId": C, "cwd": lab.fixture.path("other")}
        );
        write(&other, &format!("{row}\n"));
        let plan = lab.purge(lab.dry_run());
        // The dry run keeps listing the settings entry and the prompts.
        let script = lab.fixture.path("bin/--yes.txt");
        let text = fs::read_to_string(&script).unwrap();
        let mut lines: Vec<_> = text.lines().take(3).map(str::to_owned).collect();
        lines.push(format!("remove|{}", other.display()));
        lab.script("--yes", &lines);
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_eq!(results[0].leftovers.len(), 2, "{results:?}");
        assert!(results[0].leftovers[1].contains("history.jsonl"));
        // Both problems are said.
        assert_reason(&results[0], &format!("{C}.jsonl is gone too"));
        assert_reason(&results[0], "removed from the shared files");
    }

    /// After `--yes`, the dry run says that nothing is left.
    fn nothing_after(lab: &Lab) {
        let (project, home) = (lab.fixture.path("my app"), lab.fixture.home(""));
        let (project, home) = (project.display(), home.display());
        let reply = lab.fixture.path("bin/reply");
        write(
            &reply,
            &format!("No Claude Code project data found for {project} under {home}.\n"),
        );
        lab.script("purged", &[format!("complain|{}", reply.display())]);
        let script = lab.fixture.path("bin/--yes.txt");
        let copy = format!(
            "copy|{}|{}\n",
            lab.fixture.path("bin/purged.txt").display(),
            lab.fixture.path("bin/--dry-run.txt").display()
        );
        let text = fs::read_to_string(&script).unwrap();
        fs::write(&script, text + &copy).unwrap();
    }

    #[test]
    fn a_purge_reads_the_settings_and_other_memories_again() {
        type Prepare = fn(&Lab);
        let cases: [(Status, &str, Prepare); 4] = [
            (Deleted, "", |_| {}),
            // The dry run says nothing about an entry that is still there.
            (Partial, "claude purge", |lab| {
                let project = lab.fixture.path("my app");
                lab.fixture.settings(&[project.to_str().unwrap()]);
            }),
            (Unknown, ".claude.json is missing", |lab| {
                let settings = lab.fixture.home(".claude.json");
                add(lab, &format!("remove|{}", settings.display()));
            }),
            (Deleted, "MEMORY.md is gone too", |lab| {
                let other = lab.fixture.home("projects/other/memory/MEMORY.md");
                write(&other, "x");
                add(lab, &format!("remove|{}", other.display()));
            }),
        ];
        fn add(lab: &Lab, line: &str) {
            let script = lab.fixture.path("bin/--yes.txt");
            let text = fs::read_to_string(&script).unwrap();
            fs::write(&script, format!("{line}\n{text}")).unwrap();
        }
        for (status, reason, prepare) in cases {
            let lab = purge_lab();
            nothing_after(&lab);
            prepare(&lab);
            let results = lab.execute(&lab.purge(lab.dry_run()));
            assert_eq!(statuses(&results), [status], "{results:?}");
            assert_reason(&results[0], reason);
        }
    }

    #[test]
    fn the_command_to_finish_a_purge_can_be_copied_safely() {
        let text = |path: &str| how_to_finish(Path::new(path));
        assert!(text(r"D:\my app").contains(r#"`claude purge "D:\my app"`"#));
        for path in [r"D:\$(calc)", r"D:\a`b", r"D:\%TEMP%", "D:\\a\u{201d}b"] {
            assert!(!text(path).contains(path));
        }
    }

    #[test]
    fn a_failed_purge_that_took_the_memory_is_partial() {
        let lab = purge_lab();
        let memory = lab.fixture.home("projects/p/memory");
        let remove = format!("remove folder|{}", memory.display());
        lab.script("--yes", &[remove, "fail".into()]);
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        assert_reason(&results[0], "code 1: Error: refused");
        // It names what is still there and how to finish.
        assert_reason(&results[0], "to remove the rest, run `claude purge \"");
        let mut left = results[0].leftovers.iter();
        assert!(left.any(|line| line.contains("history.jsonl still has data of")));
    }

    #[test]
    fn a_missing_root_is_not_a_deletion() {
        let lab = Lab::codex(&[A, B]);
        lab.deletes(A, &[], &[A]);
        let script = lab.fixture.path(&format!("bin/{A}.txt"));
        let rename = |home: &Path| {
            let away = lab.fixture.path("away");
            format!("rename|{}|{}\n", home.display(), away.display())
        };
        let text = fs::read_to_string(&script).unwrap();
        fs::write(&script, text + &rename(&lab.fixture.path("codex č 東"))).unwrap();
        let results = lab.delete(&[A, B]);
        assert_eq!(statuses(&results), [Unknown, Skipped], "{results:?}");
        assert_reason(&results[0], "cannot be checked");
        assert_eq!(results[0].reclaimed(), None);

        // The same after an archive.
        let lab = Lab::codex(&[A]);
        moves(&lab, A, true, true, true);
        let script = lab.fixture.path(&format!("bin/{A}.txt"));
        let (home, away) = (lab.fixture.path("codex č 東"), lab.fixture.path("away"));
        let text = fs::read_to_string(&script).unwrap();
        let rename = format!("rename|{}|{}\n", home.display(), away.display());
        fs::write(&script, text + &rename).unwrap();
        let results = lab.execute(&lab.plan(Request::Archive(&ids(&[A]))));
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        assert!(results[0].before.is_some());
        assert_eq!(results[0].reclaimed(), None);

        let lab = purge_lab();
        let plan = lab.purge(lab.dry_run());
        let (home, away) = (lab.fixture.home(""), lab.fixture.path("away"));
        lab.script(
            "--yes",
            &[format!("rename|{}|{}", home.display(), away.display())],
        );
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Unknown], "{results:?}");
        // A dry run would make the home again.
        assert!(lab.log().last().unwrap().ends_with("--yes"));
        let [_, claude] = lab.fixture.collect();
        assert!(claude.notes[0].contains("home is missing"));
    }

    #[test]
    fn only_codex_databases_decide() {
        let lab = Lab::codex(&[A]);
        let path = lab.fixture.path("databases/.codex-global-state.sqlite");
        let database = rusqlite::Connection::open(path).unwrap();
        let sql = format!("CREATE TABLE t (a TEXT, b TEXT); INSERT INTO t VALUES ('{A}', '{A}')");
        database.execute_batch(&sql).unwrap();
        drop(database);
        write(
            &lab.fixture.path("databases/other_1.sqlite"),
            "not a database, but long enough",
        );
        lab.deletes(A, &[A], &[A]);
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Deleted], "{results:?}");
        let leftovers = &results[0].leftovers;
        assert_eq!(leftovers.len(), 2, "{results:?}");
        assert!(leftovers.iter().any(|line| line.starts_with("1 row(s) of")));
        assert!(
            leftovers
                .iter()
                .any(|l| l.contains("other_1.sqlite cannot"))
        );

        // One that decides must be readable before the first command.
        let lab = Lab::codex(&[A]);
        write(
            &lab.fixture.path("databases/goals_1.sqlite"),
            "not a database, but long enough",
        );
        let results = lab.delete(&[A]);
        assert_eq!(statuses(&results), [Skipped], "{results:?}");
        assert_reason(&results[0], "goals_1.sqlite cannot be read");
        assert_eq!(lab.log(), [""; 0]);
    }

    #[test]
    fn another_newer_version_must_be_accepted_again() {
        let lab = Lab::codex(&[A]);
        let [data, _] = lab.fixture.collect();
        let (seen, request) = (Version(0, 181, 0), Request::Delete(&ids(&[A])));
        let plan = plan::plan(&data, Some(seen), &request, &check_paths);
        lab.version.set(Version(0, 182, 0));
        let results = lab.execute(&plan);
        assert_eq!(statuses(&results), [Skipped], "{results:?}");
        assert_reason(&results[0], "0.182.0 is newer");
        lab.version.set(seen);
        lab.deletes(A, &[A], &[A]);
        assert_eq!(statuses(&lab.execute(&plan)), [Deleted]);
    }

    #[test]
    fn a_purge_is_judged_by_what_is_left() {
        let lab = purge_lab();
        lab.script("--yes", &["fail".into()]);
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Failed], "{results:?}");

        let debug = lab.fixture.home(&format!("debug/{A}.txt"));
        lab.script("--yes", &[format!("remove|{}", debug.display())]);
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Partial], "{results:?}");

        // Everything but the memory, and a file of another project.
        let lab = purge_lab();
        let memory = lab.fixture.home("projects/p/memory/MEMORY.md");
        let script = lab.fixture.path("bin/--yes.txt");
        let (saved, text) = (lab.fixture.path("bin/saved"), fs::read_to_string(&script));
        fs::copy(&memory, &saved).unwrap();
        let other = lab.fixture.home(&format!("projects/other/{C}.jsonl"));
        let row = serde_json::json!(
            {"type": "user", "sessionId": C, "cwd": lab.fixture.path("other")}
        );
        write(&other, &format!("{row}\n"));
        let memory_folder = memory.parent().unwrap();
        let text = text.unwrap().replace(
            &format!("remove folder|{}", lab.fixture.home("projects/p").display()),
            &[A, B]
                .map(|id| lab.fixture.home(&format!("projects/p/{id}.jsonl")))
                .map(|path| format!("remove|{}", path.display()))
                .join("\n"),
        );
        let agents = lab.fixture.home(&format!("projects/p/{A}"));
        let more = format!(
            "remove folder|{}\nremove|{}\n",
            agents.display(),
            other.display()
        );
        fs::write(&script, text + &more).unwrap();
        let results = lab.execute(&lab.purge(lab.dry_run()));
        assert_eq!(statuses(&results), [Partial], "{results:?}");
        let left = [memory.clone(), memory_folder.to_path_buf()].map(shown);
        assert_eq!(results[0].leftovers, left);
        assert_reason(&results[0], &format!("{C}.jsonl is gone too"));
    }
}
