//! Operates MASKL's window on a sandbox as a user does, and reads the results from it.
//!
//! The window runs the providers in the same neutral folder as the released program. That folder is
//! outside the sandbox, so the tests also check that the providers record nothing about it.

use super::{Entry, Sandbox, claude_purge::slashes, process, resolve, snapshot};
use crate::{
    model::Provider,
    ui::screen::{App, action_tests::*, name},
};
use eframe::egui::Role;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

/// Every text and name in the window.
fn texts(window: &Harness<App>) -> Vec<String> {
    let nodes = window.query_all_by_label_contains("");
    nodes
        .filter_map(|node| {
            let node = node.accesskit_node();
            node.label().or_else(|| node.value())
        })
        .collect()
}

/// Clicks the only thing with a wanted name.
#[track_caller]
fn press(window: &mut Harness<App>, wanted: impl Fn(&str) -> bool) {
    let mut found = texts(window);
    found.retain(|text| wanted(text));
    let [label] = found.as_slice() else {
        panic!("expected one match, found {found:?}");
    };
    click(window, label);
}

/// Opens every project and session, so that all rows are there.
fn expand(window: &mut Harness<App>) {
    while let Some(label) = texts(window).iter().find(|t| t.starts_with("Expand ")) {
        // Two sessions can have the same name.
        let button = window.get_all_by_label(label).next().unwrap();
        button.click();
        window.run_steps(3);
    }
}

fn wait_for_scan(window: &mut Harness<App>) {
    let start = Instant::now();
    while shows(window, "Reading session data") {
        assert!(start.elapsed() < Duration::from_secs(60), "endless scan");
        thread::sleep(Duration::from_millis(5));
        window.step();
    }
    window.run_steps(3);
}

/// Deletes, archives (`Some(true)`) or unarchives (`Some(false)`) the sessions with these IDs, or
/// purges the project whose path is the only target. Returns item, status and reason of each.
pub fn operate(
    root: &Path,
    provider: Provider,
    targets: &[String],
    archive: Option<bool>,
) -> Vec<[String; 3]> {
    let mut window = real_window();
    let window = &mut window;
    click(window, "Refresh");
    wait_for(window, "Select all");
    // The other provider may still be being read.
    wait_for_scan(window);
    let tab = format!("{}: ", name(provider));
    press(window, |label| label.starts_with(&tab));

    let project = Path::new(&targets[0]);
    let purge = project.is_absolute();
    let confirm = if purge {
        let row = format!(", {}, ", targets[0]);
        press(window, |label| {
            label.starts_with("Details of ") && label.contains(&row)
        });
        // The bottom bar has a button with the same name; the one of the details comes last.
        click_confirm(window, "Purge project data and memory");
        let name = project.file_name().unwrap().to_str().unwrap();
        format!("Purge Claude Code data of {name}")
    } else {
        expand(window);
        for id in targets {
            press(window, |label| {
                label.starts_with("Select ") && label.contains(id)
            });
        }
        let (button, verb) = match archive {
            Some(true) => ("Archive selected", "Archive"),
            Some(false) => ("Unarchive selected", "Unarchive"),
            None => ("Delete selected", "Permanently delete"),
        };
        click(window, button);
        let plural = if targets.len() == 1 { "" } else { "s" };
        format!("{verb} {} session{plural}", targets.len())
    };

    // The confirmation. It must name nothing but the targets and the sandbox.
    wait_for(window, "What will happen?");
    click(window, "What will happen?");
    wait_for(window, "Program");
    let plan = texts(window);
    println!("confirmation: {plan:#?}");
    assert!(!plan.iter().any(|line| line.starts_with("Left out")));
    let mut commands = 0;
    for line in &plan {
        if let Some(command) = line.strip_prefix("Command: ") {
            assert!(targets.iter().any(|t| command.contains(t)), "{line}");
            commands += 1;
        }
        let path = ["File: ", "Folder: "]
            .iter()
            .find_map(|p| line.strip_prefix(p));
        if let Some(path) = path {
            assert!(Path::new(path).starts_with(root), "{line}");
        }
    }
    // MASKL deletes the files of a Claude Code session itself.
    let by_command = purge || provider == Provider::Codex;
    assert_eq!(commands, if by_command { targets.len() } else { 0 });
    let boxes: Vec<_> = window
        .query_all_by_role(Role::CheckBox)
        .map(|node| node.accesskit_node().label().unwrap())
        .collect();
    println!("acknowledgements: {boxes:?}");
    assert_eq!(boxes.iter().any(|label| label.contains("a purge")), purge);
    for label in &boxes {
        click(window, label);
    }
    wait_until_enabled(window, &confirm);
    click_confirm(window, &confirm);

    wait_for(window, "Back to sessions");
    click(window, "Details");
    let lines = texts(window);
    println!("results: {lines:#?}");
    assert!(lines.iter().any(|line| line == "Everything was done"));
    // The last checks could read everything.
    let unread = |line: &&String| line.starts_with("Left: ") && line.contains("not checked");
    assert_eq!(lines.iter().find(unread), None);
    if archive.is_none() {
        assert!(shows(window, "freed (measured)") && !shows(window, "not measured"));
    }
    let results = lines.iter().filter_map(|line| {
        let (status, item) = line.split_once(": ")?;
        let known = ["Deleted", "Archived", "Unarchived"].contains(&status);
        let is_item = |t: &&String| item == *t || item.ends_with(&format!("({t})"));
        let target = targets.iter().find(is_item).filter(|_| known)?;
        // `Everything was done` means that no result has a reason.
        Some([target.clone(), status.to_owned(), String::new()])
    });
    let results = results.collect();

    // The list shows the new state.
    click(window, "Back to sessions");
    wait_for_scan(window);
    expand(window);
    let rows = texts(window);
    for target in targets {
        let mut rows = rows.iter().filter(|row| row.contains(target));
        match archive {
            None => assert_eq!(rows.next(), None, "it is still listed"),
            Some(archived) => {
                let row = rows.next().expect("it is not listed");
                assert_eq!(row.contains("Archived · "), archived, "{row}");
            }
        }
    }
    results
}

/// How often `text` names `folder` itself, as a path or as Claude Code's name for the project, and
/// not something below it or next to it.
fn count_mentions(text: &str, folder: &str) -> usize {
    let text = slashes(text).to_lowercase();
    let path = slashes(folder).to_lowercase();
    let project = path.replace([':', '/'], "-");
    let count = |needle: &str| {
        let after = text.match_indices(needle).map(|(at, _)| {
            let rest = &text[at + needle.len()..];
            rest.strip_prefix('/').unwrap_or(rest)
        });
        after
            .filter(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || "/-_.".contains(c)))
            .count()
    };
    count(&path) + count(&project)
}

/// Every path in the sandbox that names the neutral folder in its own name or content.
pub fn neutral_traces(sandbox: &Sandbox) -> BTreeMap<PathBuf, usize> {
    let folder = env::var_os("SystemRoot").unwrap();
    let home = PathBuf::from(env::var_os("USERPROFILE").unwrap());
    // The providers must find no settings there, and must leave none.
    process::isolated(
        &resolve(Path::new(&folder)).unwrap(),
        &resolve(&home).unwrap(),
    )
    .unwrap();
    traces_of(sandbox, folder.to_str().unwrap())
}

fn traces_of(sandbox: &Sandbox, folder: &str) -> BTreeMap<PathBuf, usize> {
    let files = snapshot(sandbox.root()).unwrap();
    let counts = files.into_iter().map(|(path, state)| {
        let mut count = count_mentions(&path.to_string_lossy(), folder);
        if matches!(state, Entry::File { .. }) {
            let content = fs::read(sandbox.root().join(&path)).unwrap();
            count += count_mentions(&String::from_utf8_lossy(&content), folder);
        }
        (path, count)
    });
    counts.filter(|(_, count)| *count > 0).collect()
}

pub fn assert_no_new_traces(before: &BTreeMap<PathBuf, usize>, after: &BTreeMap<PathBuf, usize>) {
    println!("\n== names the neutral folder, before: {before:#?}\nafter: {after:#?}");
    let old = |path| before.get(path).copied().unwrap_or(0);
    let new: Vec<_> = after.iter().filter(|(p, n)| **n > old(*p)).collect();
    assert!(new.is_empty(), "the neutral folder was recorded: {new:?}");
}

#[test]
fn traces_of_the_neutral_folder_are_found() {
    let sandbox = Sandbox::new().unwrap();
    let write = |path: &str, text: &str| {
        let path = sandbox.root().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    write(
        "claude/debug/log",
        r"C:\Windows\System32 and C:\WindowsApps",
    );
    write("claude/projects/C--Windows-Temp/x", "");
    assert!(traces_of(&sandbox, r"C:\WINDOWS").is_empty());
    write("claude/.claude.json", r#"{"projects":{"C:/Windows":{}}}"#);
    write("claude/history.jsonl", r#"{"project":"C:\\Windows"}"#);
    write("codex/config.toml", r"[projects.'c:\windows\']");
    write("claude/projects/C--Windows/x.jsonl", "");
    let found: Vec<_> = traces_of(&sandbox, r"C:\WINDOWS").into_keys().collect();
    let expected = [
        "claude/.claude.json",
        "claude/history.jsonl",
        "claude/projects/C--Windows",
        "codex/config.toml",
    ];
    assert_eq!(found, expected.map(PathBuf::from));
}
