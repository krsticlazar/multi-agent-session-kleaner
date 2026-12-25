use std::{
    fs,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{SyncSender, sync_channel},
    },
    time::{Duration, Instant, SystemTime},
};

use eframe::egui::{Event, Key, OutputCommand, ViewportCommand, ViewportEvent, ViewportId};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};

use super::{
    tests::{ask, close_help, harness},
    *,
};
use crate::{
    execute::tests::{Lab, bare_lab, claude, purge_lab},
    plan::{
        Version,
        tests::{A, B, C, ids, write},
    },
    proc::tests::{none, with_a_secret},
    update::windows::{lock_job, lock_update},
};

/// The window on the lab's fake programs and data. After the plan, each lookup of the program waits
/// for two messages, so that a test decides when the next item goes on: the first send returns once
/// the lookup is reached, after the check for a stop, and the second lets it go.
fn window<'a>(lab: &Lab) -> (Harness<'a, App>, SyncSender<()>) {
    let (go, wait) = sync_channel(0);
    let wait = Mutex::new((false, wait));
    let program = lab.program();
    let world = World {
        env: Box::new(lab.fixture.env()),
        processes: none,
        open: Box::new(|url| panic!("{url} was opened")),
        find: Box::new(move |_, _| {
            let mut wait = wait.lock().unwrap();
            if std::mem::replace(&mut wait.0, true) {
                // An error means that the test does not care.
                let _ = wait.1.recv();
                let _ = wait.1.recv();
            }
            Ok(run::Program {
                path: program.path.clone(),
                version: program.version,
            })
        }),
        folder: lab.fixture.path("bin"),
        lock: {
            let exe = lab.fixture.path("maskl.exe");
            Box::new(move || lock_job(&exe))
        },
    };
    let mut app = App::new(false, world);
    app.current = usize::from(lab.version.get().0 == 2);
    app.picked = true;
    for (i, data) in lab.fixture.collect().into_iter().enumerate() {
        let loaded = Loaded::new(data);
        app.tabs[i].arrange(&loaded);
        app.loaded[i] = Some(loaded);
    }
    // High, because only visible lines can be found.
    let mut harness = harness(app, 680.0);
    harness.set_size(egui::vec2(680.0, 6000.0));
    harness.step();
    (harness, go)
}

/// The window as `App::start` makes it, before its first scan. Only the process list is replaced,
/// because the user's own sessions may be running. The provider tests run it with the environment
/// of a sandbox.
#[allow(dead_code)]
pub fn real_window<'a>() -> Harness<'a, App> {
    let world = World {
        processes: none,
        ..World::real()
    };
    let mut harness = harness(App::new(false, world), 680.0);
    harness.set_size(egui::vec2(680.0, 6000.0));
    harness.step();
    harness
}

#[track_caller]
pub fn wait_for(harness: &mut Harness<App>, label: &str) {
    let start = Instant::now();
    while harness.query_all_by_label_contains(label).next().is_none() {
        assert!(start.elapsed() < Duration::from_secs(60), "no {label:?}");
        std::thread::sleep(Duration::from_millis(5));
        harness.step();
    }
    // The panels take their final sizes.
    harness.run_steps(2);
}

pub fn click(harness: &mut Harness<App>, label: &str) {
    harness.get_by_label(label).click();
    harness.run_steps(3);
}

pub fn shows(harness: &Harness<App>, label: &str) -> bool {
    harness.query_all_by_label_contains(label).next().is_some()
}

/// Waits for the plan and opens all of it. One that can do nothing is open from the start.
fn wait_for_plan(harness: &mut Harness<App>) {
    let start = Instant::now();
    while !shows(harness, "What will happen?") && !shows(harness, "Nothing can be") {
        assert!(start.elapsed() < Duration::from_secs(60), "no plan");
        std::thread::sleep(Duration::from_millis(5));
        harness.step();
    }
    harness.run_steps(2);
    if !shows(harness, "Nothing can be") {
        click(harness, "What will happen?");
    }
    assert!(shows(harness, "Program"));
    // Longer than the confirm button waits, so that a test of a refusal does not pass by that.
    harness.run_steps(4);
}

fn is_disabled(harness: &Harness<App>, button: &str) -> bool {
    let button = harness.get_all_by_label(button).last().unwrap();
    button.accesskit_node().is_disabled()
}

#[track_caller]
pub fn wait_until_enabled(harness: &mut Harness<App>, button: &str) {
    for _ in 0..20 {
        if !is_disabled(harness, button) {
            return;
        }
        harness.step();
    }
    panic!("{button:?} stays disabled");
}

fn select_and(harness: &mut Harness<App>, action: &str) {
    click(harness, "Select all");
    click(harness, action);
    wait_for_plan(harness);
}

const NEWER: &str = "I accept a version of Codex that MASKL was not tested with.";

#[test]
fn only_the_confirmed_plan_runs_and_enter_does_not_confirm() {
    let lab = Lab::codex(&[A]);
    lab.version.set(Version(0, 181, 0));
    lab.deletes(A, &[A], &[A]);
    let (mut harness, go) = window(&lab);
    drop(go);
    click(&mut harness, "Select all");
    // With the keyboard, and Enter pressed again and again.
    harness.get_by_label("Delete selected").focus();
    harness.run_steps(2);
    for _ in 0..3 {
        harness.key_press(Key::Enter);
        harness.run_steps(2);
    }
    wait_for_plan(&mut harness);
    let confirm = "Permanently delete 1 session";
    let enter = |harness: &mut Harness<App>| {
        for _ in 0..3 {
            harness.key_press(Key::Enter);
            harness.run_steps(2);
        }
        assert!(shows(harness, "Cancel"));
    };
    enter(&mut harness);
    // Nothing is accepted in advance, and without it the button does nothing.
    harness.get_all_by_label(confirm).last().unwrap().click();
    harness.run_steps(3);
    assert!(shows(&harness, "Cancel"));
    click(&mut harness, NEWER);
    enter(&mut harness);
    assert_eq!(lab.log(), [""; 0]);
    assert!(lab.fixture.rollout(A).exists());

    // It was not on the screen, so it is not deleted.
    lab.fixture.codex(B, false, "", "");
    lab.deletes(A, &[A], &[A]);
    harness.get_all_by_label(confirm).last().unwrap().click();
    harness.run_steps(2);
    wait_for(&mut harness, "Everything was done");
    assert!(shows(&harness, "1 session deleted · "));
    click(&mut harness, "Details");
    assert!(shows(&harness, &format!("Deleted: Unnamed session ({A})")));
    assert_eq!(lab.log(), [A]);
    assert!(lab.fixture.rollout(B).exists());

    click(&mut harness, "Back to sessions");
    // The old list has the same count, so only the end of the rescan shows that it is new.
    let start = Instant::now();
    while harness.state().scanning() {
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
        harness.step();
    }
    wait_for(&mut harness, "Codex: 1 session");
    assert!(harness.state().selection().is_empty());
}

#[test]
fn the_plan_holds_the_selected_sessions_after_sorting() {
    let lab = Lab::codex(&[A, B, C]);
    for (id, spaces) in [(A, 3000), (B, 2000), (C, 1000)] {
        let path = lab.fixture.rollout(id);
        let text = fs::read_to_string(&path).unwrap();
        write(&path, &format!("{text}{}\n", " ".repeat(spaces)));
    }
    let (mut harness, _go) = window(&lab);
    click(&mut harness, "Expand gone");
    click(&mut harness, "Filters");
    let check = |harness: &mut Harness<App>, id: &str| {
        let label = format!("Select Unnamed session, {id}");
        harness.get_by_label_contains(&label).click();
        harness.run_steps(3);
    };
    let order = |harness: &Harness<App>| {
        let mut ids = [A, B, C];
        ids.sort_by_key(|id| {
            let label = format!("Details of Unnamed session, {id}");
            harness.get_by_label_contains(&label).rect().top() as i32
        });
        ids
    };
    let sort = |harness: &mut Harness<App>, choice: &str| {
        click(harness, "Sort");
        click(harness, choice);
    };
    sort(&mut harness, "Largest");
    assert_eq!(order(&harness), [A, B, C]);
    check(&mut harness, A);
    sort(&mut harness, "Smallest");
    assert_eq!(order(&harness), [C, B, A]);
    assert_eq!(harness.state().selection(), [A]);
    // A click after sorting also takes the session that the row shows.
    check(&mut harness, C);
    sort(&mut harness, "Largest");
    assert_eq!(harness.state().selection(), [A, C]);

    click(&mut harness, "Delete selected");
    wait_for_plan(&mut harness);
    assert!(shows(&harness, "Permanently delete 2 sessions"));
    for (id, planned) in [(A, true), (B, false), (C, true)] {
        assert_eq!(shows(&harness, id), planned, "{id}");
    }
    assert_eq!(lab.log(), [""; 0]);
}

#[test]
fn the_plan_sums_up_each_project_and_warns_before_it_takes_every_session() {
    const KEEPS: &str = "This keeps the project's memory, typed prompts and settings entry. To \
                         remove them too, go back and purge the project instead.";
    let lab = claude();
    let other = "eeeeeeee-0000-4000-8000-00000000000";
    for (number, project) in [(1, "large"), (2, "large"), (3, "stray"), (4, "stray")] {
        let id = format!("{other}{number}");
        lab.fixture.claude(project, &id);
        let path = lab.fixture.home(&format!("projects/p/{id}.jsonl"));
        if project == "large" {
            let text = fs::read_to_string(&path).unwrap();
            write(&path, &text.repeat(20));
        }
        let file = fs::File::options().write(true).open(&path).unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_797_940_800 + number * 60);
        file.set_modified(time).unwrap();
    }
    let (mut harness, go) = window(&lab);
    drop(go);
    let selected = |ids: &[String]| ids.iter().cloned().collect();
    // All of "large", one of two of "stray", and A with its subagent, but not B.
    let some = [1, 2, 3].map(|number| format!("{other}{number}"));
    harness.state_mut().tabs[1].selected = selected(&[&some[..], &ids(&[A])].concat());
    harness.run_steps(2);
    click(&mut harness, "Delete selected");
    wait_for_plan(&mut harness);
    let path = |name: &str| lab.fixture.path(name).display().to_string();
    let line = |harness: &Harness<App>, start: &str| {
        let start = format!("{start} · ");
        let line = harness.get_by_label_contains(&start);
        let text = line.accesskit_node().value().unwrap();
        (line.rect().top(), text)
    };
    let (large, text) = line(&harness, &format!("{} · 2 sessions", path("large")));
    assert!(
        text.ends_with(" KB · newest activity 2026-12-22 12:02 UTC"),
        "{text}"
    );
    let (app, text) = line(&harness, &format!("{} · 1 session", path("my app")));
    assert!(text.contains("1 session · 1 subagent · "), "{text}");
    let (stray, text) = line(&harness, &format!("{} · 1 session", path("stray")));
    assert!(
        text.ends_with(" · newest activity 2026-12-22 12:03 UTC"),
        "{text}"
    );
    // Below its project, and before the next one.
    let warning = harness.get_by_label(KEEPS).rect().top();
    let all = harness.get_by_label("Will be deleted").rect().top();
    let rest = app.min(stray);
    assert!(large < warning && warning < rest && app.max(stray) < all);

    click(&mut harness, "Cancel");
    harness.state_mut().tabs[1].selected = selected(&ids(&[A, B]));
    harness.run_steps(2);
    click(&mut harness, "Delete selected");
    wait_for_plan(&mut harness);
    harness.get_by_label(KEEPS);
}

#[test]
fn what_blocks_is_shown_without_arguments_and_can_be_checked_again() {
    static BUSY: AtomicBool = AtomicBool::new(true);
    fn processes() -> Processes {
        if BUSY.load(Relaxed) {
            with_a_secret()
        } else {
            none()
        }
    }
    fn refreshed(harness: &mut Harness<App>) {
        let start = Instant::now();
        while harness.state().scanning() {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
            harness.step();
        }
        harness.run_steps(3);
    }
    for (lab, sessions, blocked, server) in [
        (
            Lab::codex(&[A, B, C]),
            3,
            "Sessions that are or may be open are blocked",
            "a Codex background server is running (process 106)",
        ),
        (
            claude(),
            2,
            // The program may be any Node.js one, so this must not sound certain.
            "Claude is or may be running, so nothing can be deleted. Close it.",
            "a Claude Code background server is running (process 103)",
        ),
    ] {
        BUSY.store(true, Relaxed);
        let (mut harness, go) = window(&lab);
        drop(go);
        assert!(shows(&harness, "Select all") && !shows(&harness, blocked));
        Arc::get_mut(&mut harness.state_mut().world)
            .unwrap()
            .processes = processes;
        let ctx = harness.ctx.clone();
        harness.state_mut().refresh(&ctx);
        refreshed(&mut harness);
        assert!(shows(&harness, blocked));
        ask(&mut harness, "About these warnings");
        assert!(shows(&harness, server));
        assert!(!shows(&harness, "SECRET"));
        close_help(&mut harness);

        select_and(&mut harness, "Delete selected");
        assert!(shows(&harness, "Nothing can be deleted"));
        assert!(shows(
            &harness,
            &format!("{sessions} sessions for the same reason")
        ));
        assert_eq!(harness.query_all_by_label_contains(server).count(), 1);
        for id in [A, B] {
            assert_eq!(harness.query_all_by_label_contains(id).count(), 1, "{id}");
        }
        assert!(!shows(&harness, "SECRET"));
        // Still blocked, then not.
        click(&mut harness, "Check again");
        wait_for(&mut harness, "Nothing can be deleted");
        BUSY.store(false, Relaxed);
        click(&mut harness, "Check again");
        wait_for(
            &mut harness,
            &format!("Permanently delete {sessions} sessions"),
        );
        assert_eq!(lab.log(), [""; 0]);

        // The list is older than that plan.
        click(&mut harness, "Cancel");
        assert!(shows(&harness, blocked));
        click(&mut harness, "Check again");
        refreshed(&mut harness);
        assert!(!shows(&harness, blocked) && shows(&harness, "Select all"));
    }
}

#[test]
fn nothing_is_planned_while_either_provider_is_read() {
    for (lab, current) in [(Lab::codex(&[A]), 0), (claude(), 1)] {
        let (mut harness, _go) = window(&lab);
        click(&mut harness, "Select all");
        for scanned in [0, 1] {
            let (sender, receiver) = channel();
            harness.state_mut().scans[scanned] = Some(receiver);
            harness.run_steps(3);
            assert!(shows(&harness, "Reading session data"));
            click(&mut harness, "Delete selected");
            assert!(harness.state().action.is_none());
            // Not by another way either.
            let ctx = harness.ctx.clone();
            let path = lab.fixture.path("my app");
            for request in [
                Request::Delete(ids(&[A])),
                Request::Archive(ids(&[A])),
                Request::Unarchive(ids(&[A])),
                Request::DeleteProject(path.clone()),
                Request::Purge(path.clone()),
            ] {
                harness.state_mut().request(request, &ctx);
                assert!(harness.state().action.is_none());
            }
            // It ends.
            let mut data = lab.fixture.collect().into_iter();
            let loaded = Loaded::new(data.nth(scanned).unwrap());
            assert!(sender.send((Cache::default(), loaded)).is_ok());
            harness.run_steps(3);
            assert!(!shows(&harness, "Reading session data"));
        }
        assert_eq!(harness.state().current, current);
        click(&mut harness, "Delete selected");
        wait_for_plan(&mut harness);
    }
}

#[test]
fn the_bottom_bar_purges_one_whole_project_and_says_why_it_cannot() {
    const PURGE: &str = "Purge project data and memory";
    const SELECT: &str = "To purge, select all sessions of one project.";
    for size in [egui::vec2(680.0, 400.0), egui::vec2(960.0, 680.0)] {
        let lab = purge_lab();
        let other = "eeeeeeee-0000-4000-8000-000000000001";
        // Its own data folder: `Fixture::claude` would share the one of "my app".
        let row = serde_json::json!(
            {"type": "user", "sessionId": other, "cwd": lab.fixture.path("other")}
        );
        let file = lab.fixture.home(&format!("projects/q/{other}.jsonl"));
        write(&file, &format!("{row}\n"));
        let (mut harness, go) = window(&lab);
        drop(go);
        harness.set_size(size);
        harness.run_steps(3);
        let disabled = |harness: &Harness<App>| {
            let button = harness.get_by_label(PURGE);
            let rect = button.rect();
            assert!(rect.right() <= size.x && rect.bottom() <= size.y, "{rect}");
            button.accesskit_node().is_disabled()
        };
        let why = |harness: &Harness<App>| {
            assert!(disabled(harness));
            let rect = harness.get_by_label(SELECT).rect();
            assert!(rect.right() <= size.x && rect.bottom() <= size.y, "{rect}");
        };
        let tick = |harness: &mut Harness<App>, label: &str| {
            harness.get_by_label_contains(label).click();
            harness.run_steps(3);
        };
        why(&harness);
        // Two projects.
        click(&mut harness, "Select all");
        why(&harness);
        click(&mut harness, "Deselect all");
        // A part of a project.
        click(&mut harness, "Expand my app");
        tick(&mut harness, &format!("Select Unnamed session, {A}"));
        why(&harness);
        click(&mut harness, "Deselect all");
        // All that the filter shows is not all of the project.
        let filter = |harness: &mut Harness<App>, text: &str| {
            let app = harness.state_mut();
            app.tabs[1].filter.text = text.into();
            app.tabs[1].arrange(app.loaded[1].as_ref().unwrap());
            harness.run_steps(3);
        };
        filter(&mut harness, A);
        click(&mut harness, "Select all shown");
        assert_eq!(harness.state().selection(), [A]);
        why(&harness);
        click(&mut harness, "Deselect all");
        filter(&mut harness, "");

        tick(&mut harness, "Select my app");
        assert!(!disabled(&harness));
        assert!(!shows(&harness, SELECT));
        ask(&mut harness, "About these actions");
        assert!(shows(&harness, "keeps project memory. Purge deletes it."));
        close_help(&mut harness);
        click(&mut harness, PURGE);
        // The plan draws only the visible lines.
        harness.set_size(egui::vec2(size.x, 6000.0));
        wait_for_plan(&mut harness);
        assert!(shows(&harness, "Purge Claude Code data of my app"));
        assert!(!shows(&harness, "This keeps the project's memory"));
        let path = lab.fixture.path("my app").display().to_string();
        assert!(shows(&harness, &path), "{path}");
        assert!(lab.log().iter().all(|line| line.ends_with("--dry-run")));
    }

    let lab = Lab::codex(&[A]);
    let (mut harness, _go) = window(&lab);
    click(&mut harness, "Select all");
    assert!(!shows(&harness, "Purge") && !shows(&harness, SELECT));
}

#[test]
fn a_large_purge_needs_two_acknowledgements_and_unknown_is_no_success() {
    let lab = purge_lab();
    for number in 10..30 {
        let id = format!("eeeeeeee-0000-4000-8000-0000000000{number}");
        lab.fixture.claude("my app", &id);
    }
    let (mut harness, go) = window(&lab);
    drop(go);
    harness.get_by_label_contains("Details of my app").click();
    harness.run_steps(3);
    click_confirm(&mut harness, "Purge project data and memory");
    wait_for_plan(&mut harness);
    let memory = harness.query_all_by_label_contains("Project memory is DELETED.");
    assert_eq!(memory.count(), 1);
    assert!(shows(&harness, "Also deletes project memory and prompts."));
    // That memory can be shared is only in the details.
    harness.get_by_label("1 warning");
    let purge = "I accept that a purge removes more than sessions. See \"What will happen?\".";
    let large = harness.get_by_label_contains("I accept this large deletion: 22 sessions");
    let large = large.accesskit_node().label().unwrap();
    let confirm = |harness: &mut Harness<App>| {
        let button = harness
            .get_all_by_label("Purge Claude Code data of my app")
            .last();
        button.unwrap().click();
        harness.run_steps(3);
    };
    for only in [purge, &large] {
        click(&mut harness, only);
        let ticked = harness.get_all_by_role(Role::CheckBox).filter(|node| {
            let toggled = node.accesskit_node().toggled();
            toggled == Some(egui::accesskit::Toggled::True)
        });
        assert_eq!(ticked.count(), 1);
        confirm(&mut harness);
        assert!(shows(&harness, "Cancel"), "{only} is not enough");
        click(&mut harness, only);
    }
    assert!(lab.log().iter().all(|line| line.ends_with("--dry-run")));
    click(&mut harness, purge);
    click(&mut harness, &large);
    confirm(&mut harness);
    wait_for(&mut harness, "Not everything was done");
    assert!(shows(
        &harness,
        "You confirmed: Purge Claude Code data of my app"
    ));
    assert!(shows(&harness, "Result unknown: "));
    assert!(shows(&harness, "the result cannot be checked"));
    click(&mut harness, "Details");
    assert!(shows(&harness, "Left: the prompts and the settings entry"));
}

#[test]
fn a_project_without_sessions_is_purged_from_its_details() {
    let lab = bare_lab();
    // Gone, so its memory needs its own box.
    fs::remove_dir(lab.fixture.path("my app")).unwrap();
    let (mut harness, go) = window(&lab);
    drop(go);
    let app = harness.state_mut();
    app.tabs[1].filter.status = crate::ui::view::Status::NoSessions;
    app.tabs[1].arrange(app.loaded[1].as_ref().unwrap());
    harness.run_steps(2);
    harness.get_by_label_contains("Details of my app").click();
    harness.run_steps(3);
    click_confirm(&mut harness, "Purge project data and memory");
    wait_for_plan(&mut harness);
    assert!(shows(&harness, "no sessions left"));
    assert!(!shows(&harness, "0 sessions") && !shows(&harness, "Will be deleted"));
    assert!(shows(&harness, "Purge deletes these memory files: "));
    let purge = "Purge Claude Code data of my app";
    click(
        &mut harness,
        "I accept that a purge removes more than sessions. See \"What will happen?\".",
    );
    click_confirm(&mut harness, purge);
    assert!(shows(&harness, "Cancel"), "the memory was not accepted");
    click(
        &mut harness,
        "I accept that a Git worktree elsewhere may still use the deleted memory.",
    );
    click_confirm(&mut harness, purge);
    wait_for(&mut harness, "Everything was done");
    click(&mut harness, "Back to sessions");
    assert!(shows(
        &harness,
        "No project without sessions matches the filters"
    ));
}

#[test]
fn unchecked_memory_cannot_be_accepted_before_its_warning_was_in_view() {
    const ACCEPT: &str = "I accept that a Git worktree elsewhere may still use the deleted memory.";
    let lab = bare_lab();
    fs::remove_dir(lab.fixture.path("my app")).unwrap();
    let (mut harness, _go) = window(&lab);
    harness.set_size(egui::vec2(680.0, 400.0));
    let ctx = harness.ctx.clone();
    let request = Request::Purge(lab.fixture.path("my app"));
    harness.state_mut().request(request, &ctx);
    wait_for(&mut harness, ACCEPT);
    let click = |harness: &mut Harness<App>| {
        harness.get_by_label_contains(ACCEPT).click();
        harness.run_steps(3);
        let toggled = harness.get_by_label_contains(ACCEPT);
        toggled.accesskit_node().toggled() == Some(egui::accesskit::Toggled::True)
    };
    let hint = "(Read \"What will happen?\" first.)";
    assert!(!click(&mut harness));
    assert!(shows(&harness, hint));
    super::action_tests::click(&mut harness, "What will happen?");
    assert!(!click(&mut harness), "the warning is below the window");
    // Past the warning, which is never drawn.
    harness.key_press(Key::End);
    harness.run_steps(3);
    assert!(!click(&mut harness));
    harness.key_press(Key::Home);
    harness.run_steps(3);
    for _ in 0..3 {
        harness.key_press(Key::PageDown);
        harness.run_steps(3);
    }
    assert!(click(&mut harness));
    assert!(!shows(&harness, hint));
}

#[test]
fn deleting_the_sessions_and_purging_cannot_be_confused() {
    const KEPT: &str = "Project memory is KEPT.";
    const DELETED: &str = "Project memory is DELETED";
    const PURGES: &str = "Also deletes project memory and prompts.";
    const DELETE: &str = "Delete all sessions";
    const PURGE: &str = "Purge project data and memory";
    for size in [egui::vec2(680.0, 400.0), egui::vec2(960.0, 680.0)] {
        let lab = purge_lab();
        let (mut harness, go) = window(&lab);
        drop(go);
        harness.set_size(size);
        harness.run_steps(3);
        // The whole text is in the window and above what follows.
        let ends = |harness: &Harness<App>, label: &str, below: &str| {
            let rect = harness.get_by_label_contains(label).rect();
            let next = harness.get_all_by_label(below).last().unwrap().rect();
            assert!(rect.left() >= 0.0 && rect.right() <= size.x, "{label}");
            assert!(rect.bottom() <= next.top(), "{label}: {rect} {next}");
            assert!(next.bottom() <= size.y && next.right() <= size.x, "{below}");
        };
        let open = |harness: &mut Harness<App>, button: &str| {
            harness.get_by_label_contains("Details of my app").click();
            harness.run_steps(3);
            for (label, below) in [
                (DELETE, KEPT),
                (KEPT, PURGE),
                (DELETED, "Project path"),
                ("Project path", "Delete selected"),
            ] {
                // "Project path" is also in the name of its button.
                let label = if label == "Project path" {
                    "Copy project path"
                } else {
                    label
                };
                ends(harness, label, below);
            }
            // The bottom bar has a purge button too; the one of the details comes last.
            let last = harness.get_all_by_label(PURGE).last().unwrap().rect();
            let path = harness.get_by_label("Copy project path").rect();
            assert!(last.bottom() <= path.top(), "{last} {path}");
            click_confirm(harness, button);
            wait_for(harness, "Cancel");
            wait_for(harness, "(estimated)");
        };

        open(&mut harness, PURGE);
        ends(&harness, PURGES, "Purge Claude Code data of my app");
        assert!(!shows(&harness, "KEPT"));
        click(&mut harness, "Cancel");
        // The details are still open.
        click(&mut harness, "Close details");

        open(&mut harness, DELETE);
        let confirm = "Permanently delete 2 sessions of my app";
        ends(&harness, KEPT, confirm);
        assert!(!shows(&harness, "DELETED") && !shows(&harness, PURGES));
        wait_until_enabled(&mut harness, confirm);
        click_confirm(&mut harness, confirm);
        wait_for(&mut harness, "Everything was done");
        ends(
            &harness,
            &format!("You confirmed: {confirm}"),
            "Back to sessions",
        );
        assert!(lab.fixture.home("projects/p/memory/MEMORY.md").exists());
    }

    // Nothing is known about the memory of Codex.
    let lab = Lab::codex(&[A]);
    let (mut harness, _go) = window(&lab);
    harness.get_by_label_contains("Details of gone").click();
    harness.run_steps(3);
    assert!(!shows(&harness, "Purge") && !shows(&harness, "Project memory"));
    click(&mut harness, DELETE);
    wait_for_plan(&mut harness);
    assert!(shows(&harness, "Codex may keep memories"));
    assert!(!shows(&harness, "This keeps the project's memory"));
    assert!(!shows(&harness, "Project memory"));
}

#[test]
fn a_double_click_does_not_confirm_and_the_button_enables_by_itself() {
    let lab = Lab::codex(&[A]);
    lab.deletes(A, &[A], &[A]);
    let (mut harness, go) = window(&lab);
    drop(go);
    click(&mut harness, "Select all");
    // From here on, time passes only as the test says.
    let start = harness.ctx.input(|input| input.time) + 1.0;
    harness.input_mut().time = Some(start);
    click(&mut harness, "Delete selected");
    wait_for(&mut harness, "What will happen?");
    let confirm = "Permanently delete 1 session";
    let repaint = |harness: &Harness<App>| {
        let output = harness.output().viewport_output.get(&ViewportId::ROOT);
        output.unwrap().repaint_delay
    };
    // The first frame took 5 seconds. The delay starts after it.
    for (time, disabled) in [(5.0, true), (5.45, true), (5.55, false)] {
        harness.input_mut().time = Some(start + time);
        harness.run_steps(3);
        assert_eq!(is_disabled(&harness, confirm), disabled, "{time}");
        if disabled {
            assert!(repaint(&harness) <= Duration::from_millis(500), "{time}");
            click_confirm(&mut harness, confirm);
            assert!(shows(&harness, "Cancel"), "{time}");
        }
    }
    // Then the window rests.
    harness.input_mut().time = Some(start + 10.0);
    harness.run_steps(10);
    assert_eq!(repaint(&harness), Duration::MAX);
    assert_eq!(lab.log(), [""; 0]);
    click_confirm(&mut harness, confirm);
    wait_for(&mut harness, "Everything was done");
    assert_eq!(lab.log(), [A]);
}

#[test]
fn a_deletion_and_an_update_block_each_other() {
    let lab = Lab::codex(&[A]);
    lab.deletes(A, &[A], &[A]);
    let exe = lab.fixture.path("maskl.exe");
    let (mut harness, go) = window(&lab);
    select_and(&mut harness, "Delete selected");
    let confirm = "Permanently delete 1 session";

    let update = lock_update(&exe).unwrap();
    click_confirm(&mut harness, confirm);
    harness.run_steps(3);
    assert!(shows(
        &harness,
        "MASKL is being updated, so nothing was started."
    ));
    assert!(shows(&harness, "Cancel"));
    drop(update);

    click_confirm(&mut harness, confirm);
    wait_for(&mut harness, "Working on item 1 of 1");
    assert!(lock_update(&exe).is_err());
    go.send(()).unwrap();
    go.send(()).unwrap();
    wait_for(&mut harness, "Everything was done");
    assert_eq!(lab.log(), [A], "the refused start ran nothing");
    // The thread ends just after its last message.
    let start = Instant::now();
    while lock_update(&exe).is_err() {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn stop_waits_for_the_current_item_and_skips_the_rest() {
    let lab = Lab::codex(&[A, B, C]);
    lab.deletes(A, &[A], &[A]);
    let (mut harness, go) = window(&lab);
    select_and(&mut harness, "Delete selected");
    click_confirm(&mut harness, "Permanently delete 3 sessions");
    wait_for(&mut harness, "Working on item 1 of 3");
    go.send(()).unwrap();
    assert!(shows(&harness, "a large batch can take minutes"));
    click(&mut harness, "Details");
    assert!(shows(&harness, "Waiting: "));
    // The run cannot be left.
    harness.key_press(Key::Escape);
    harness.run_steps(2);
    click(&mut harness, "Stop after this item");
    assert!(shows(&harness, "Stopping after the current item."));
    go.send(()).unwrap();
    wait_for(&mut harness, "Not everything was done");
    assert!(shows(&harness, "Deleted: 1 · Skipped: 2"));
    assert!(shows(&harness, "you stopped the batch"));
    assert_eq!(lab.log(), [A]);
    assert!(lab.fixture.rollout(B).exists());
    wait_for(&mut harness, "2 sessions are still selected.");
}

#[test]
fn the_time_left_is_shown_after_three_items() {
    const D: &str = "dddddddd-0000-4000-8000-000000000004";
    let lab = Lab::codex(&[A, B, C, D]);
    lab.deletes(A, &[A], &[A]);
    lab.deletes(B, &[B], &[A, B]);
    lab.deletes(C, &[C], &[A, B, C]);
    lab.deletes(D, &[D], &[A, B, C, D]);
    let (mut harness, go) = window(&lab);
    select_and(&mut harness, "Delete selected");
    click_confirm(&mut harness, "Permanently delete 4 sessions");
    for item in 1..=4 {
        wait_for(&mut harness, &format!("Working on item {item} of 4"));
        assert_eq!(shows(&harness, "About 1 minute left."), item == 4, "{item}");
        go.send(()).unwrap();
        go.send(()).unwrap();
    }
    wait_for(&mut harness, "Everything was done");
    while harness.state().scanning() {
        std::thread::sleep(Duration::from_millis(5));
        harness.step();
    }
    harness.run_steps(2);
    assert!(!shows(&harness, "still selected"));
}

pub fn click_confirm(harness: &mut Harness<App>, label: &str) {
    harness.get_all_by_label(label).last().unwrap().click();
    harness.run_steps(2);
}

fn commands(harness: &Harness<App>) -> Vec<ViewportCommand> {
    let output = harness.output().viewport_output.get(&ViewportId::ROOT);
    output.map(|o| o.commands.clone()).unwrap_or_default()
}

#[test]
fn closing_waits_for_the_current_item_and_stays_open_after_a_failure() {
    for fails in [false, true] {
        let lab = Lab::codex(&[A, B]);
        if fails {
            lab.script(A, &["fail".into()]);
        } else {
            lab.deletes(A, &[A], &[A]);
        }
        let (mut harness, go) = window(&lab);
        select_and(&mut harness, "Delete selected");
        click_confirm(&mut harness, "Permanently delete 2 sessions");
        wait_for(&mut harness, "Working on item 1 of 2");
        go.send(()).unwrap();
        let viewports = &mut harness.input_mut().viewports;
        let root = viewports.entry(ViewportId::ROOT).or_default();
        root.events.push(ViewportEvent::Close);
        harness.step();
        assert!(commands(&harness).contains(&ViewportCommand::CancelClose));
        harness.step();
        assert!(shows(&harness, "The window closes after the current item."));
        go.send(()).unwrap();
        let mut closed = false;
        let start = Instant::now();
        while !shows(&harness, "Back to sessions") {
            assert!(start.elapsed() < Duration::from_secs(60));
            harness.step();
            closed |= commands(&harness).contains(&ViewportCommand::Close);
        }
        assert_eq!(closed, !fails);
        assert_eq!(shows(&harness, "Failed: Unnamed session"), fails);
        assert_eq!(lab.log(), [A], "B was not started");
    }
}

#[test]
fn a_partial_result_shows_its_reason_and_leftovers() {
    let lab = Lab::codex(&[A, B]);
    // The file goes, the row in the database stays.
    lab.deletes(A, &[A], &[]);
    let (mut harness, go) = window(&lab);
    drop(go);
    select_and(&mut harness, "Delete selected");
    click_confirm(&mut harness, "Permanently delete 2 sessions");
    wait_for(&mut harness, "Not everything was done");
    assert!(!shows(&harness, "Everything was done"));
    assert!(shows(&harness, "Only partly done: 1 · Skipped: 1"));
    assert!(shows(&harness, "Only partly done: Unnamed session"));
    assert!(shows(
        &harness,
        "ended without an error, but something is still there"
    ));
    // The rest is in the details.
    assert!(!shows(&harness, "Left: "));
    click(&mut harness, "Details");
    assert!(shows(&harness, "Left: 1 row(s) of"));
    harness.get_by_label("Copy results").click();
    let copied = (0..3).find_map(|_| {
        harness.step();
        let commands = &harness.output().platform_output.commands;
        commands.iter().find_map(|command| match command {
            OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
    });
    let copied = copied.unwrap();
    assert!(copied.starts_with("Not everything was done\nYou confirmed: Permanently delete 2"));
    // All of it is on the screen.
    for line in copied.lines() {
        assert!(shows(&harness, line.trim()), "{line}");
    }
    for text in [
        "Only partly done: Unnamed session",
        "Left: 1 row(s) of",
        "Skipped: Unnamed",
    ] {
        assert!(copied.contains(text), "{copied}");
    }
}

#[test]
fn blocked_items_have_their_whole_reason() {
    let lab = claude();
    let own = lab.fixture.home(&format!("tasks/{A}/CLAUDE.md"));
    write(&own, "mine");
    let (mut harness, _go) = window(&lab);
    select_and(&mut harness, "Delete selected");
    let reason = format!(
        "{} can be your own file; move it somewhere else first",
        own.display()
    );
    // It is wrapped, not cut.
    let line = harness.get_by_label(&reason).rect();
    assert!(line.right() <= 680.0 && line.height() > 20.0, "{line}");
    for text in [
        "This cannot be undone",
        "Project memory is KEPT.",
        "Can stay behind",
        "Is kept",
        "File: ",
    ] {
        assert!(shows(&harness, text), "{text}");
    }
    // It is also in view without the details, in one line. The first Escape closes only these.
    harness.key_press(Key::Escape);
    harness.run_steps(2);
    assert!(!shows(&harness, "Program") && shows(&harness, "Cancel"));
    let short = harness.get_by_label_contains(&reason);
    assert!(
        short
            .accesskit_node()
            .value()
            .unwrap()
            .starts_with("Left out: ")
    );
    assert!(short.rect().right() <= 680.0 && short.rect().height() < 20.0);
    harness.key_press(Key::Escape);
    harness.run_steps(2);
    assert!(shows(&harness, "Select all"));
    assert!(own.exists());
}

#[test]
fn a_blocked_session_is_in_the_results_once() {
    let lab = claude();
    let own = lab.fixture.home(&format!("tasks/{A}/CLAUDE.md"));
    write(&own, "mine");
    let (mut harness, go) = window(&lab);
    drop(go);
    select_and(&mut harness, "Delete selected");
    click_confirm(&mut harness, "Permanently delete 1 session");
    wait_for(&mut harness, "Not everything was done");
    let reason = "can be your own file; move it somewhere else first";
    let count = |harness: &Harness<App>| harness.query_all_by_label_contains(reason).count();
    assert!(shows(&harness, "Skipped: ") && !shows(&harness, "Left out"));
    assert_eq!(count(&harness), 1);
    click(&mut harness, "Details");
    assert_eq!(count(&harness), 2, "once more in the details");
    assert!(own.exists());
}

/// The smallest window, with every box that a purge can need.
#[test]
fn the_buttons_and_boxes_stay_in_the_smallest_window() {
    let lab = purge_lab();
    for number in 10..30 {
        let id = format!("eeeeeeee-0000-4000-8000-0000000000{number}");
        lab.fixture.claude("my app", &id);
    }
    fs::remove_dir_all(lab.fixture.path("my app")).unwrap();
    lab.version.set(Version(2, 2, 0));
    let (mut harness, _go) = window(&lab);
    let size = egui::vec2(680.0, 400.0);
    harness.set_size(size);
    let ctx = harness.ctx.clone();
    let request = Request::Purge(lab.fixture.path("my app"));
    harness.state_mut().request(request, &ctx);
    wait_for(&mut harness, "What will happen?");
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
    for open in [false, true] {
        if open {
            click(&mut harness, "What will happen?");
        }
        let boxes: Vec<_> = harness.get_all_by_role(Role::CheckBox).collect();
        assert_eq!(boxes.len(), 4);
        let confirm = harness.get_all_by_label("Purge Claude Code data of my app");
        for rect in boxes.iter().map(|node| node.rect()) {
            assert!(window.contains_rect(rect), "{rect}");
        }
        for node in [harness.get_by_label("Cancel"), confirm.last().unwrap()] {
            assert!(window.contains_rect(node.rect()), "{}", node.rect());
            assert!(boxes[3].rect().bottom() <= node.rect().top());
        }
        // Also while the details scroll.
        let title = harness.get_all_by_label("Purge Claude Code data of my app");
        let title = title.map(|node| node.rect()).next().unwrap();
        let sure = harness.get_by_label("Are you sure? This cannot be undone.");
        assert!(window.contains_rect(title) && title.bottom() <= sure.rect().top());
        // One of the boxes needs the details, so the way to them is in view above the boxes.
        let details = harness.get_by_label("What will happen?").rect();
        let memory = harness.get_by_label("Also deletes project memory and prompts.");
        let below = memory.rect().top();
        assert!(details.bottom() <= below, "{details} {below}");
        assert!(open || shows(&harness, " warnings"));
    }
}

#[test]
fn archiving_says_that_it_frees_nothing_and_does_not_look_like_deleting() {
    let lab = Lab::codex(&[A]);
    let (mut harness, _go) = window(&lab);
    assert!(shows(&harness, "Delete selected"));
    ask(&mut harness, "About these actions");
    assert!(shows(
        &harness,
        "Archiving only hides a session. It frees no space."
    ));
    close_help(&mut harness);
    // Nothing is selected yet, so this does nothing.
    click(&mut harness, "Archive selected");
    assert!(harness.state().action.is_none());
    click(&mut harness, "Select all");
    click(&mut harness, "Archive selected");
    wait_for_plan(&mut harness);
    assert!(shows(&harness, "Archiving is not deletion."));
    assert!(shows(&harness, "Will be archived"));
    assert!(!shows(&harness, "cannot be undone"));
    assert!(!shows(&harness, "ermanently"));
    assert_eq!(lab.log(), [""; 0]);

    // A side chat goes in one operation with its source, and is still counted as a session.
    let lab = Lab::codex(&[A]);
    lab.fixture.codex(B, false, "side chat", A);
    let (mut harness, _go) = window(&lab);
    select_and(&mut harness, "Delete selected");
    assert!(shows(&harness, "Permanently delete 2 sessions"));
}

#[test]
fn an_archived_session_can_be_deleted_and_the_plan_names_the_server_step() {
    let lab = Lab::codex(&[]);
    lab.fixture.codex(C, true, "", "");
    let (mut harness, _go) = window(&lab);
    select_and(&mut harness, "Delete selected");
    assert!(shows(&harness, "Permanently delete 1 session"));
    assert!(shows(&harness, "use \"Delete on server\" first"));
}

#[test]
fn a_long_plan_is_drawn_in_part_and_can_be_scrolled_to_its_end() {
    let lab = Lab::codex(&[]);
    let (mut harness, _go) = window(&lab);
    harness.set_size(egui::vec2(680.0, 400.0));
    let names: Vec<_> = (0..3000)
        .map(|number| format!("item-{number:04}"))
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let ctx = harness.ctx.clone();
    let request = Request::Delete(ids(&names));
    harness.state_mut().request(request, &ctx);
    wait_for(&mut harness, "item-0000");
    assert!(harness.get_all_by_label_contains("item-").count() < 30);
    harness.hover_at(egui::pos2(300.0, 250.0));
    for _ in 0..3 {
        harness.event(Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -1e7),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(10);
    }
    assert!(shows(&harness, "item-2999"));
    // The same with the keyboard.
    let press = |harness: &mut Harness<App>, key| {
        harness.key_press(key);
        harness.run_steps(3);
    };
    press(&mut harness, Key::Home);
    assert!(shows(&harness, "item-0000"));
    press(&mut harness, Key::End);
    assert!(shows(&harness, "item-2999"));
    for key in [Key::PageDown, Key::ArrowDown] {
        press(&mut harness, Key::Home);
        let top = |harness: &Harness<App>| {
            let found = harness.query_all_by_label_contains("item-0000").next();
            found.map(|line| line.rect().top())
        };
        let before = top(&harness).unwrap();
        press(&mut harness, key);
        assert!(top(&harness).is_none_or(|after| after < before), "{key:?}");
    }
    assert!(
        fs::read_dir(lab.fixture.path("bin"))
            .unwrap()
            .next()
            .is_none()
    );
}
