//! `--plan`: what an action would do, as text. It ends with the plan: nothing here can confirm one,
//! and only a confirmed plan can be carried out.

use crate::{
    dump::connect_output,
    inventory::{self, Cache},
    model::Provider,
    plan::{self, Acknowledgement, Method, Plan, Request, Role, Version, check_paths},
    proc::Processes,
};
use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    path::Path,
};

const USAGE: &str = "\
MASKL prints a plan; it archives and deletes nothing. Usage:
  maskl --plan claude delete SESSION-ID...
  maskl --plan claude delete-project FOLDER
  maskl --plan codex delete|archive|unarchive SESSION-ID...
  maskl --plan codex delete-project FOLDER
The preview of a purge is only in the app.
";

pub fn run(arguments: impl Iterator<Item = OsString>) -> io::Result<()> {
    connect_output()?;
    let arguments: Option<Vec<String>> = arguments.map(|a| a.into_string().ok()).collect();
    let plan = arguments.as_deref().and_then(make);
    let text = plan.as_ref().map_or(USAGE.into(), describe);
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()?;
    plan.map(drop)
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

/// `None` if the arguments are not understood.
fn make(arguments: &[String]) -> Option<Plan> {
    let [flag, provider, action, items @ ..] = arguments else {
        return None;
    };
    let provider = match provider.as_str() {
        "claude" => Provider::Claude,
        "codex" => Provider::Codex,
        _ => return None,
    };
    let request = match (action.as_str(), items) {
        ("delete-project", [folder]) => Request::DeleteProject(Path::new(folder)),
        ("delete", [_, ..]) => Request::Delete(items),
        ("archive", [_, ..]) => Request::Archive(items),
        ("unarchive", [_, ..]) => Request::Unarchive(items),
        _ => return None,
    };
    if flag != "--plan" {
        return None;
    }
    let data = inventory::collect_one(
        &|name| env::var_os(name),
        provider,
        &mut Cache::default(),
        Processes::read,
    );
    Some(plan::plan(&data, version(provider), &request, &check_paths))
}

/// Runs the provider's program with `--version`, and never with anything else.
#[cfg(windows)]
fn version(provider: Provider) -> Option<Version> {
    crate::run::find(provider, &crate::run::neutral_folder())
        .ok()?
        .version
}

#[cfg(not(windows))]
fn version(_: Provider) -> Option<Version> {
    None
}

fn describe(plan: &Plan) -> String {
    let mut out = String::new();
    // A path can hold codes that control a terminal, and also line breaks.
    let mut line = |text: String| {
        out.push_str(&text.replace(char::is_control, "\u{fffd}"));
        out.push('\n');
    };
    line(
        "MASKL plan. Nothing was archived or deleted. Sizes are estimates: file lengths, not space on disk."
            .into(),
    );
    for note in &plan.notes {
        line(format!("note: {note}"));
    }
    for warning in &plan.warnings {
        line(format!("warning: {warning}"));
    }
    for acknowledgement in &plan.acknowledgements {
        let needed = match acknowledgement {
            Acknowledgement::NewerVersion => "the newer version",
            Acknowledgement::ProjectPurge => "that a purge removes more than sessions",
            Acknowledgement::MemoryUnchecked => "that a Git worktree may still use the memory",
        };
        line(format!("must be accepted: {needed}"));
    }
    for operation in &plan.operations {
        line(String::new());
        line(format!("operation: {}", operation.sessions[0].id));
        for session in &operation.sessions {
            let role = match session.role {
                Role::Session => "session",
                Role::Subagent => "subagent",
                Role::SideChat => "side chat",
            };
            let project = session.project.as_deref().map(Path::display);
            let project = project.map_or("unknown".into(), |path| path.to_string());
            let (id, size) = (&session.id, session.size);
            line(format!("  {role}: {id}, {size} bytes, project {project}"));
        }
        match &operation.method {
            Method::DeleteFiles => {
                line("  MASKL deletes these files, then the empty folders".into());
            }
            Method::Run(commands) => {
                for command in commands {
                    line(format!("  command: {}", command.join(" ")));
                }
            }
            Method::Purge { command, .. } => line(format!("  command: {}", command.join(" "))),
        }
        for planned in &operation.files {
            let file = &planned.file;
            line(format!(
                "  file: {}, {} bytes",
                file.path.display(),
                file.size
            ));
        }
        for folder in &operation.folders {
            line(format!("  folder: {}", folder.path.display()));
        }
        line(format!("  memory: {}", operation.memory));
        for change in &operation.shared_changes {
            line(format!("  also: {change}"));
        }
        for kept in &operation.kept {
            line(format!("  kept: {}, {}", kept.path.display(), kept.reason));
        }
        for leftover in &operation.leftovers {
            line(format!("  leftover: {leftover}"));
        }
        line(format!("  space: {} bytes", operation.reclaimed));
    }
    line(String::new());
    for blocked in &plan.blocked {
        line(format!(
            "blocked: {}: {}",
            blocked.item,
            blocked.reasons.join("; ")
        ));
    }
    line(format!(
        "total: {} operations, {} blocked, {} bytes",
        plan.operations.len(),
        plan.blocked.len(),
        plan.reclaimed()
    ));
    out
}
