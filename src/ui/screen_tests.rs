use std::path::PathBuf;

use eframe::egui;
use egui_kittest::{Harness, kittest::Queryable};

use super::*;
use crate::{
    inventory::ProviderData,
    model::{OwnedFile, Project, Session},
    plan::tests::{A, B, C, Fixture, write},
    ui::view,
};

/// It finds nothing outside the test.
fn nowhere() -> World {
    World {
        env: Box::new(|_| None),
        processes: crate::proc::tests::none,
        open: Box::new(|url| panic!("{url} was opened")),
        #[cfg(windows)]
        find: Box::new(|_, _| Err(std::io::ErrorKind::NotFound.into())),
        #[cfg(windows)]
        folder: PathBuf::new(),
        #[cfg(windows)]
        lock: Box::new(|| unreachable!()),
    }
}

fn app(data: [ProviderData; 2]) -> App {
    let mut app = App::new(false, nowhere());
    show(&mut app, data);
    app
}

fn show(app: &mut App, data: [ProviderData; 2]) {
    for (i, data) in data.into_iter().enumerate() {
        app.show(i, Loaded::new(data));
    }
}

pub fn harness<'a>(app: App, width: f32) -> Harness<'a, App> {
    Harness::builder()
        .with_size(egui::vec2(width, 680.0))
        // The fixture's paths have characters that the bundled fonts do not draw.
        .allow_missing_glyphs()
        .with_context_setup(theme::apply)
        .build_ui_state(
            |ui, app: &mut App| {
                app.tick(ui.ctx());
                app.draw(ui);
            },
            app,
        )
}

/// Opens the explanations behind a "?".
pub fn ask(harness: &mut Harness<App>, name: &str) {
    harness.get_by_label(name).click();
    // Not `run`, because a spinner may be on the screen.
    harness.run_steps(5);
}

pub fn close_help(harness: &mut Harness<App>) {
    harness.key_press(egui::Key::Escape);
    harness.run_steps(5);
}

/// Codex: A with the subagent B, and the archived C. Claude Code: A with a subagent, and B.
fn fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.codex(A, false, "", "");
    fixture.codex(B, false, "subagent", A);
    fixture.codex(C, true, "", "");
    fixture.claude_project();
    write(
        &fixture.home(&format!("projects/p/{B}.jsonl")),
        &format!(
            "{}\n",
            serde_json::json!({
                "type": "user", "sessionId": B, "cwd": fixture.path("my app"),
                "timestamp": "2026-12-13T09:30:00.000Z", "aiTitle": "Fix the login page",
                "message": {"content": "SECRET-CONVERSATION-TEXT"},
            })
        ),
    );
    fixture
}

fn set(ids: &[&str]) -> std::collections::BTreeSet<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

#[test]
fn subagents_go_with_their_session_and_hidden_selections_are_counted() {
    let [codex, _] = fixture().collect().map(Loaded::new);
    let mut tab = Tab::default();
    tab.arrange(&codex);
    tab.selected.extend(tab.matching.clone());
    assert_eq!(tab.selected, set(&[A, C]), "never the subagent itself");
    let all: u64 = codex.data.projects.iter().map(|p| p.size()).sum();
    assert_eq!(tab.selected_size(&codex), (1, all));

    tab.filter.status = Status::Archived;
    tab.arrange(&codex);
    assert_eq!(tab.matching, [C]);
    assert_eq!(tab.hidden, 1, "A is selected and not shown");

    // A search that finds only the subagent shows its session, but does not offer to select it.
    tab.filter = Filter {
        text: B.into(),
        ..Filter::default()
    };
    tab.arrange(&codex);
    assert!(tab.matching.is_empty());
    assert_eq!(tab.rows.len(), 3, "project, session, subagent");
    assert_eq!(tab.hidden, 1);
}

#[test]
fn sorting_changes_only_the_order() {
    use std::time::{Duration, UNIX_EPOCH};
    let session = |id: &str, size, day: Option<u64>| {
        let mut session = Session::new(id.into());
        session.files.push(OwnedFile {
            path: PathBuf::from(id),
            size,
            modified: day.map(|day| UNIX_EPOCH + Duration::from_secs(day * 86_400)),
        });
        session
    };
    let project = |path: &str, sessions| Project {
        path: Some(PathBuf::from(path)),
        folder_missing: Some(false),
        sessions,
    };
    let [mut codex, _] = Fixture::new().collect();
    // a1 is the largest of its project only with its subagent.
    codex.projects = vec![
        project(
            "a",
            vec![
                session("a1", 10, Some(5)),
                session("child", 90, Some(9)),
                session("a2", 50, None),
                session("a3", 30, Some(7)),
            ],
        ),
        project("b", vec![session("b1", 500, Some(2))]),
        project("c", vec![session("c1", 5, None)]),
    ];
    codex.links = vec![crate::model::SubagentLink {
        parent_id: "a1".into(),
        child_id: "child".into(),
    }];
    let loaded = Loaded::new(codex);
    let mut tab = Tab {
        selected: set(&["a2", "b1"]),
        open: loaded.data.projects.iter().map(open_key).collect(),
        ..Tab::default()
    };
    tab.open.insert("a1".into());
    let mut order = |sort| {
        tab.sort = sort;
        tab.arrange(&loaded);
        assert_eq!(tab.selected, set(&["a2", "b1"]), "{sort:?}");
        assert_eq!(tab.hidden, 0, "{sort:?}");
        assert!(!tab.filter.is_on(), "{sort:?}");
        let rows = tab.rows.iter().map(|row| match row {
            Row::Project { project, .. } => ["a", "b", "c"][*project],
            Row::Session { node, .. } => loaded.session(*node).id.as_str(),
            Row::NoSessions(_) => unreachable!(),
        });
        rows.collect::<Vec<_>>().join(" ")
    };
    // The subagent stays below a1, and unknown dates (a2, c1) are last both ways.
    for (sort, expected) in [
        (Sort::Path, "a a3 a1 child a2 b b1 c c1"),
        (Sort::Largest, "b b1 a a1 child a2 a3 c c1"),
        (Sort::Smallest, "c c1 a a3 a2 a1 child b b1"),
        (Sort::Newest, "a a3 a1 child a2 b b1 c c1"),
        (Sort::Oldest, "b b1 a a1 child a3 a2 c c1"),
    ] {
        assert_eq!(order(sort), expected, "{sort:?}");
    }
}

#[test]
fn unknown_dates_and_unchecked_folders_never_match_the_filters() {
    use std::time::{Duration, SystemTime};
    let now = SystemTime::now();
    // Days ago, or a time in the future below 0.
    let session = |id: &str, days: Option<i64>| {
        let mut session = Session::new(id.into());
        session.files.push(OwnedFile {
            path: PathBuf::from(id),
            size: 1,
            modified: days.map(|days| {
                let distance = Duration::from_secs(days.unsigned_abs() * 86_400);
                if days < 0 {
                    now + distance
                } else {
                    now - distance
                }
            }),
        });
        session
    };
    let project = |path: &str, folder_missing, sessions| Project {
        path: Some(PathBuf::from(path)),
        folder_missing,
        sessions,
    };
    let [mut codex, _] = Fixture::new().collect();
    codex.projects = vec![
        project(
            "gone",
            Some(true),
            vec![
                session("old", Some(100)),
                session("young", Some(20)),
                session("unknown", None),
                session("future", Some(-400)),
                // Its subagent worked yesterday.
                session("continued", Some(200)),
                session("child", Some(1)),
                // Its subagent is old, but it is not.
                session("again", Some(2)),
                session("old child", Some(200)),
                // Nothing is known about one of its subagents.
                session("unclear", Some(200)),
                session("dateless", None),
            ],
        ),
        project("unchecked", None, vec![session("u", Some(100))]),
        project("there", Some(false), vec![session("t", Some(200))]),
    ];
    let links = [
        ("continued", "child"),
        ("again", "old child"),
        ("unclear", "dateless"),
    ];
    codex.links = links
        .map(|(parent, child)| crate::model::SubagentLink {
            parent_id: parent.into(),
            child_id: child.into(),
        })
        .into();
    let loaded = Loaded::new(codex);
    let mut tab = Tab::default();
    let mut matching = |status, min_age| {
        tab.filter.status = status;
        tab.filter.min_age = min_age;
        tab.arrange(&loaded);
        let mut found = tab.matching.clone();
        found.sort();
        (found.join(" "), tab.rows.len())
    };
    // The rows are the projects and the sessions.
    assert_eq!(matching(Status::All, 30), ("old t u".into(), 6));
    assert_eq!(matching(Status::All, 180), ("t".into(), 2));
    assert_eq!(matching(Status::FolderMissing, 90), ("old".into(), 2));
    let (missing, _) = matching(Status::FolderMissing, 0);
    assert_eq!(missing, "again continued future old unclear unknown young");
}

#[test]
fn the_filter_of_a_project_that_is_gone_stays_and_can_be_cleared() {
    let fixture = fixture();
    let mut app = app(fixture.collect());
    let project = &app.loaded[0].as_ref().unwrap().data.projects[0];
    let filter = (view::project_key(project), view::project_name(project));
    app.tabs[0].filter.project = Some(filter);
    let [mut codex, claude] = fixture.collect();
    // Another project is still there.
    codex.projects[0].path = Some(PathBuf::from("D:\\another"));
    show(&mut app, [codex, claude]);
    let mut harness = harness(app, 680.0);
    harness.run();
    // The closed row says that one is on.
    ask(&mut harness, "Filters (1)");
    let shown = |harness: &Harness<App>, wanted: &str| {
        harness.output().shapes.iter().any(|clipped| {
            matches!(&clipped.shape, egui::Shape::Text(text) if text.galley.text() == wanted)
        })
    };
    assert!(shown(&harness, "gone") && !shown(&harness, "All projects"));
    harness.get_by_label("No session matches the filters");
    // It would take the sessions of the other project.
    harness.get_by_label("Select all shown").click();
    harness.run();
    assert!(harness.state().selection().is_empty());
    harness.get_by_label("Clear filters").click();
    harness.run();
    assert!(shown(&harness, "All projects"));
    harness.get_by_label_contains("Details of another");

    // The footer counts the projects of what is selected.
    harness.get_by_label("Select all").click();
    harness.run();
    ask(&mut harness, "About these actions");
    harness.get_by_label("Selected: 2 sessions in 1 project.");
}

#[test]
fn selection_stays_with_its_provider_and_survives_refresh() {
    let fixture = fixture();
    let mut harness = harness(app(fixture.collect()), 960.0);
    harness.get_by_label("Select all").click();
    harness.run();
    assert_eq!(harness.state().selection(), [A, C]);

    harness.get_by_label_contains("Claude Code:").click();
    harness.run();
    assert!(harness.state().selection().is_empty());

    std::fs::remove_file(fixture.path(&format!(
        "codex č 東/archived_sessions/rollout-2026-12-13T12-00-00-{C}.jsonl"
    )))
    .unwrap();
    // C stays listed, because the database still has it; a removed session is dropped.
    let [mut codex, claude] = fixture.collect();
    show(harness.state_mut(), [codex, claude]);
    assert_eq!(harness.state().tabs[0].selected, set(&[A, C]));
    [codex, _] = fixture.collect();
    for project in &mut codex.projects {
        project.sessions.retain(|s| s.id != C);
    }
    let [_, claude] = fixture.collect();
    show(harness.state_mut(), [codex, claude]);
    assert_eq!(harness.state().tabs[0].selected, set(&[A]));
    assert!(harness.state().tabs[1].selected.is_empty());
}

#[test]
fn project_checkbox_expander_and_details_work_without_conversation_text() {
    let fixture = fixture();
    let mut app = app(fixture.collect());
    app.current = 1;
    let mut harness = harness(app, 680.0);
    harness.get_by_label_contains("Select my app").click();
    harness.run();
    assert_eq!(harness.state().tabs[1].selected, set(&[A, B]));

    harness.get_by_label("Expand my app").click();
    harness.run();
    harness
        .get_by_label_contains("Select Fix the login page")
        .click();
    harness.run();
    assert_eq!(harness.state().tabs[1].selected, set(&[A]), "now mixed");

    harness
        .get_by_label_contains("Details of Fix the login page")
        .click();
    harness.run();
    harness.get_by_label("Close details");
    let loaded = harness.state().loaded[1].as_ref().unwrap();
    for chosen in [
        Chosen::Session(B.into()),
        Chosen::Session(A.into()),
        Chosen::Project(view::project_key(&loaded.data.projects[0])),
    ] {
        let details = view::details(loaded, &chosen).unwrap();
        let lines = details.sections.iter().flat_map(|(_, lines)| lines);
        let values = details.properties.iter().chain(&details.copies);
        let text: Vec<&str> = lines
            .chain(values.map(|(_, v)| v))
            .map(String::as_str)
            .collect();
        assert!(!text.join("\n").contains("SECRET"));
    }
    let details = view::details(loaded, &Chosen::Session(B.into())).unwrap();
    assert!(
        details
            .properties
            .contains(&("Created (UTC)", "2026-12-13 09:30".into()))
    );
    let details = view::details(loaded, &Chosen::Session(A.into())).unwrap();
    let text = format!("{:?}", details.sections);
    for expected in [
        "Deleted with it",
        "Transcripts: 1 file",
        "Subagent transcripts: 1 file",
        "Task lists",
        "Debug logs",
        "Temporary files",
    ] {
        assert!(text.contains(expected), "{expected} in {text}");
    }
    let project = view::project_key(&loaded.data.projects[0]);
    let details = view::details(loaded, &Chosen::Project(project)).unwrap();
    assert!(format!("{:?}", details.sections).contains("Project memory"));
}

#[test]
fn both_widths_fit_with_zero_one_and_both_providers() {
    let none = Fixture::new();
    let one = Fixture::new();
    one.codex(A, false, "", "");
    let both = fixture();
    for fixture in [&none, &one, &both] {
        for width in [680.0, 1600.0] {
            let mut data = fixture.collect();
            if std::ptr::eq(fixture, &none) {
                for provider in &mut data {
                    for root in &mut provider.roots {
                        root.state = RootState::Missing(PathBuf::from("nowhere"));
                    }
                }
            }
            let mut harness = harness(app(data), width);
            harness.run();
            ask(&mut harness, "Help and information");
            for label in ["Information", "Delete on server"] {
                let rect = harness.get_by_label(label).rect();
                assert!(rect.left() >= 0.0 && rect.right() <= width, "{label}");
            }
            close_help(&mut harness);
            ask(&mut harness, "Filters");
            for label in [
                "Help and information",
                "Refresh",
                "Sort",
                "Age filter",
                "Select all",
                "Deselect all",
            ] {
                let right = harness.get_by_label(label).rect().right();
                assert!(right <= width, "{label} at {width}: {right}");
            }
            let codex = harness.get_by_label_contains("Codex:").rect();
            let claude = harness.get_by_label_contains("Claude Code:").rect();
            assert_eq!(codex.width(), claude.width());
            assert!(claude.right() <= width);

            let tab = &mut harness.state_mut().tabs[0];
            tab.filter.text = "x".into();
            harness.run();
            for label in ["Clear filters", "Select all shown", "Deselect all"] {
                let right = harness.get_by_label(label).rect().right();
                assert!(right <= width, "{label} at {width}: {right}");
            }
        }
    }
}

#[test]
fn the_totals_are_not_cut_off_at_the_narrowest_width() {
    let mut harness = harness(app(fixture().collect()), 680.0);
    harness.run();
    ask(&mut harness, "Help and information");
    let shown = harness.output().shapes.iter().any(|clipped| {
        matches!(&clipped.shape, egui::Shape::Text(text)
            if text.galley.text().ends_with("sizes are estimates") && !text.galley.elided)
    });
    assert!(shown);
}

#[test]
fn projects_without_sessions_are_listed_apart_and_cannot_be_selected() {
    let fixture = fixture();
    let shown = |name: &str| fixture.path(name).display().to_string();
    fixture.settings(&[&shown("my app"), &shown("old app"), &shown("tiny")]);
    let folder = crate::claude::folder_name(&fixture.path("old app"));
    write(
        &fixture.home(&format!("projects/{folder}/memory/MEMORY.md")),
        &"x".repeat(2048),
    );
    let mut harness = harness(app(fixture.collect()), 680.0);
    harness.state_mut().current = 1;
    harness.run();
    assert!(harness.query_by_label_contains("old app").is_none());
    ask(&mut harness, "Help and information");
    harness.get_by_label_contains("2 projects without sessions");
    harness.get_by_label_contains("MASKL found no sessions that ran in these folders.");
    close_help(&mut harness);
    harness.state_mut().tabs[1].selected = set(&[B]);
    harness.state_mut().tabs[1].filter.status = view::Status::NoSessions;
    harness.state_mut().tabs[1].sort = view::Sort::Largest;
    let app = harness.state_mut();
    app.tabs[1].arrange(app.loaded[1].as_ref().unwrap());
    let rows = [0, 1].map(view::Row::NoSessions);
    assert_eq!(app.tabs[1].rows, rows);
    assert!(app.tabs[1].matching.is_empty() && app.tabs[1].hidden == 1);
    harness.run();
    harness.get_by_label_contains("1 selected hidden by the filter");
    // Both rows fit into the smallest window.
    harness.set_size(egui::vec2(680.0, 400.0));
    harness.run();
    let bottom = harness
        .get_by_label_contains("Details of tiny")
        .rect()
        .bottom();
    let bar = harness.get_by_label("Delete selected").rect().top();
    assert!(bottom <= bar, "{bottom} {bar}");
    harness.set_size(egui::vec2(680.0, 680.0));
    harness.run();
    // There is nothing to tick, and only one action.
    let boxes = harness.query_all_by_role(egui::accesskit::Role::CheckBox);
    assert_eq!(boxes.count(), 0);
    harness.get_by_label_contains("Details of old app").click();
    harness.run();
    assert!(harness.query_by_label("Delete all sessions").is_none());
    let purge = "Purge project data and memory";
    let right = harness
        .get_all_by_label(purge)
        .last()
        .unwrap()
        .rect()
        .right();
    assert!(right <= 680.0);
    let loaded = harness.state().loaded[1].as_ref().unwrap();
    let project = view::project_key(&loaded.data.without_sessions[0]);
    let details = view::details(loaded, &Chosen::Project(project)).unwrap();
    assert!(format!("{:?}", details.sections).contains("Project memory"));

    // The reason, if they are unknown.
    write(&fixture.home(".claude.json"), "{");
    let app = harness.state_mut();
    show(app, fixture.collect());
    harness.run();
    harness.get_by_label("Projects without sessions cannot be listed");
}

#[test]
fn unreadable_storage_is_named() {
    let mut data = Fixture::new().collect();
    data[0].roots[0].state = RootState::Unreadable(PathBuf::from("locked folder"));
    let mut harness = harness(app(data), 680.0);
    harness.run();
    harness.get_by_label("Cannot read locked folder");
    harness.get_by_label("Codex storage cannot be read");
    harness.get_by_label("Search project, session name or ID");
}

#[test]
fn five_thousand_rows_draw_only_what_is_visible_and_then_rest() {
    let [mut codex, claude] = Fixture::new().collect();
    let sessions = (0..5000)
        .map(|i| {
            let mut session = Session::new(format!("session-{i:05}"));
            session.files.push(OwnedFile {
                path: PathBuf::from(format!("{i}")),
                size: i,
                modified: None,
            });
            session
        })
        .collect();
    codex.projects = vec![Project {
        path: None,
        folder_missing: Some(false),
        sessions,
    }];
    let mut app = app([codex, claude]);
    let loaded = app.loaded[0].as_ref().unwrap();
    let key = view::open_key(&loaded.data.projects[0]);
    app.tabs[0].open.insert(key);
    app.tabs[0].arrange(loaded);
    assert_eq!(app.tabs[0].rows.len(), 5001);

    let mut harness = harness(app, 960.0);
    // Panics if the screen keeps asking for new frames.
    harness.run();
    let drawn = harness.get_all_by_label_contains("Details of").count();
    assert!(drawn < 30, "{drawn} rows drawn");
    harness.get_by_label("Select all").click();
    harness.run();
    assert_eq!(harness.state().tabs[0].selected.len(), 5000);
}

fn many_sessions() -> App {
    let [mut codex, claude] = Fixture::new().collect();
    let sessions = (0..100)
        .map(|i| Session::new(format!("session-{i:03}")))
        .collect();
    codex.projects = vec![Project {
        path: None,
        folder_missing: Some(false),
        sessions,
    }];
    codex.notes = vec!["a note takes a line too"];
    let mut app = app([codex, claude]);
    let loaded = app.loaded[0].as_ref().unwrap();
    let key = view::open_key(&loaded.data.projects[0]);
    app.tabs[0].open.insert(key);
    app.tabs[0].arrange(loaded);
    app
}

#[test]
fn the_first_scan_shows_a_spinner_in_the_empty_list() {
    let mut app = App::new(false, nowhere());
    let [codex, claude] = [0, 1].map(|i| {
        let (sender, receiver) = channel();
        app.scans[i] = Some(receiver);
        sender
    });
    let mut harness = harness(app, 680.0);
    // Not `run`, because the spinner keeps asking for new frames.
    harness.run_steps(3);
    let below = |harness: &Harness<App>| {
        let text = harness.get_by_label("Reading session data…").rect();
        text.top() > harness.get_by_label("Refresh").rect().bottom()
    };
    assert!(below(&harness));
    let mut data = fixture().collect().map(Loaded::new).into_iter();
    // Codex is shown as soon as it is complete, and the other one is still being read.
    let loaded = data.next().unwrap();
    assert!(codex.send((Cache::default(), loaded)).is_ok());
    harness.run_steps(3);
    harness.get_by_label_contains("Codex: 2 sessions");
    harness.get_by_label("Claude Code: Scanning…");
    harness.get_by_label("Select all");
    assert!(!below(&harness));
    let loaded = data.next().unwrap();
    assert!(claude.send((Cache::default(), loaded)).is_ok());
    harness.run();
    assert!(harness.query_by_label("Reading session data…").is_none());
    harness.get_by_label_contains("Claude Code: 2 sessions");
}

#[test]
fn a_failed_scan_is_not_an_empty_list() {
    let fixture = fixture();
    let env = fixture.env();
    let mut world = nowhere();
    world.env = Box::new(move |name| {
        assert!(!name.starts_with("CODEX"), "this scan fails on purpose");
        env(name)
    });
    let mut app = App::new(false, world);
    // From an earlier scan. It would look like the current state.
    show(&mut app, fixture.collect());
    let mut harness = harness(app, 680.0);
    let ctx = harness.ctx.clone();
    harness.state_mut().refresh(&ctx);
    while harness.state().scanning() {
        std::thread::sleep(std::time::Duration::from_millis(5));
        harness.step();
    }
    harness.run();
    harness.get_by_label("Codex: Could not be read");
    harness.get_by_label("Codex data could not be read");
    assert!(harness.query_by_label_contains("sessions found").is_none());
    assert!(harness.query_by_label("Delete selected").is_none());
    // The other provider is not affected.
    harness
        .get_by_label_contains("Claude Code: 2 sessions")
        .click();
    harness.run();
    harness.get_by_label_contains("Details of my app");
}

#[test]
fn the_smallest_window_shows_three_rows() {
    let mut app = many_sessions();
    let running = crate::proc::tests::with_a_secret().running(Provider::Codex);
    app.loaded[0].as_mut().unwrap().data.running = running;
    let mut harness = harness(app, 680.0);
    harness.set_size(egui::vec2(680.0, 400.0));
    harness.run();
    let again = harness.get_by_label("Check again").rect();
    assert!(again.right() <= 680.0, "{again}");
    let blocked = harness.get_by_label_contains("Sessions that are or may be open");
    assert!(blocked.rect().right() <= again.left());
    let footer = harness.get_by_label("Delete selected").rect().top();
    let rows = harness.get_all_by_label_contains("Details of");
    let whole = rows.filter(|row| row.rect().bottom() < footer).count();
    assert!(whole >= 3, "{whole} rows");
    let mut tops: Vec<f32> = harness
        .get_all_by_label_contains("Details of")
        .map(|row| row.rect().top())
        .collect();
    tops.sort_by(f32::total_cmp);
    assert!(
        tops.windows(2)
            .all(|pair| pair[1] - pair[0] == theme::ROW_HEIGHT),
        "rows overlap: {tops:?}"
    );
}

#[test]
fn notes_and_errors_are_below_the_running_programs_and_not_beside_them() {
    let mut app = many_sessions();
    let data = &mut app.loaded[0].as_mut().unwrap().data;
    data.running = crate::proc::tests::with_a_secret().running(Provider::Codex);
    let mut locked = data.roots[0].clone();
    locked.state = RootState::Unreadable(PathBuf::from("locked folder"));
    data.roots.push(locked);
    let mut harness = harness(app, 680.0);
    for size in [egui::vec2(680.0, 400.0), egui::vec2(960.0, 680.0)] {
        harness.set_size(size);
        harness.run();
        let [error, running, note] = [
            "Cannot read locked folder",
            "Sessions that are or may be open",
            "Note: a note takes a line too",
        ]
        .map(|label| harness.get_by_label_contains(label).rect());
        assert_eq!(
            (error.left(), note.left()),
            (running.left(), running.left())
        );
        assert!(error.bottom() <= running.top(), "{error} {running}");
        assert!(running.bottom() <= note.top(), "{running} {note}");
        assert!(note.height() < 20.0, "in one line: {note}");
        let row = harness.get_all_by_label_contains("Details of").next();
        assert!(note.bottom() <= row.unwrap().rect().top(), "{note}");
        // One line of each kind is always in view.
        for text in [
            "Cannot read locked folder",
            "Sessions that are or may be open are blocked",
            "Note: a note takes a line too",
        ] {
            assert!(in_view(&harness, text), "{text} at {size}");
        }
    }
}

#[test]
fn the_claude_warning_names_its_cause_and_what_to_do_in_one_line() {
    let mut app = many_sessions();
    app.current = 1;
    let [_, mut data] = fixture().collect();
    data.running = crate::proc::tests::claude_in_node().running(Provider::Claude);
    app.loaded[1] = Some(Loaded::new(data));
    let mut harness = harness(app, 680.0);
    harness.set_size(egui::vec2(680.0, 400.0));
    harness.run();
    let text = "Claude is or may be running, so nothing can be deleted. Close it.";
    assert!(in_view(&harness, text));
}

#[test]
fn the_page_keys_reach_the_end_of_the_warnings_and_leave_the_list_alone() {
    let mut app = many_sessions();
    let data = &mut app.loaded[0].as_mut().unwrap().data;
    data.running = crate::proc::tests::with_a_secret().running(Provider::Codex);
    data.notes = vec!["one of many"; 40];
    data.notes.push("the last one");
    let mut harness = harness(app, 680.0);
    harness.set_size(egui::vec2(680.0, 400.0));
    harness.run();
    harness.get_by_label("Note: one of many (and 40 more)");
    // With the keyboard only.
    harness.get_by_label("About these warnings").focus();
    harness.run();
    harness.key_press(egui::Key::Enter);
    harness.run();
    assert!(!in_view(&harness, "Note: the last one"));
    let all = harness.get_by_label_contains("a Codex background server is running (process 106)");
    assert!(all.rect().left() >= 0.0 && all.rect().right() <= 680.0);
    for _ in 0..20 {
        harness.key_press(egui::Key::PageDown);
        harness.run();
    }
    assert!(in_view(&harness, "Note: the last one"));
    harness.get_by_label_contains("Details of Unknown project");
}

#[test]
fn a_blocked_session_shows_in_its_closed_project_and_first_in_its_details() {
    let mut data = fixture().collect();
    let blocked = &mut data[0].projects[0].sessions;
    let session = blocked.iter_mut().find(|s| s.id == A).unwrap();
    session.blocked.push("a session file is empty".into());
    // Its subagent too, but only one of the listed sessions is blocked.
    let subagent = blocked.iter_mut().find(|s| s.id == B).unwrap();
    subagent.blocked.push("a session file is empty".into());
    let mut harness = harness(app(data), 680.0);
    harness.set_size(egui::vec2(680.0, 400.0));
    harness.run();
    assert!(in_view(&harness, "Blocked (1)"));
    harness.state_mut().choose(Some(Chosen::Session(A.into())));
    harness.run();
    assert!(in_view(&harness, "Blocked: a session file is empty"));
    assert!(harness.query_by_label_contains("Deleted with it").is_none());
    ask(&mut harness, "Technical details");
    harness.get_by_label("a session file is empty");
    harness.get_by_label_contains("Deleted with it");
}

/// The whole text is drawn and not cut off.
fn in_view(harness: &Harness<App>, wanted: &str) -> bool {
    harness.output().shapes.iter().any(|clipped| {
        matches!(&clipped.shape, egui::Shape::Text(text) if text.galley.text() == wanted
            && clipped.clip_rect.contains_rect(text.visual_bounding_rect()))
    })
}

#[test]
fn the_status_menu_shows_every_choice() {
    let mut app = app(fixture().collect());
    app.current = 1;
    let mut harness = harness(app, 680.0);
    ask(&mut harness, "Filters");
    for size in [egui::vec2(680.0, 400.0), egui::vec2(960.0, 680.0)] {
        harness.set_size(size);
        harness.run();
        harness.get_by_label("Status filter").click();
        harness.run();
        for (_, label) in Status::CHOICES {
            assert!(in_view(&harness, label), "{label} at {size}");
        }
        harness.key_press(egui::Key::Escape);
        harness.run();
    }
}

#[test]
fn tab_and_page_keys_reach_rows_below_the_window() {
    use egui_kittest::kittest::NodeT;
    let mut harness = harness(many_sessions(), 680.0);
    harness.run();
    harness.key_press(egui::Key::End);
    harness.run();
    harness.get_by_label_contains("Details of Unnamed session, session-099");
    harness.key_press(egui::Key::Home);
    harness.run();
    let mut furthest = 0;
    for _ in 0..200 {
        harness.key_press(egui::Key::Tab);
        harness.run();
        let focused = harness
            .query_all_by_label_contains("Details of")
            .find(|row| row.accesskit_node().is_focused())
            .and_then(|row| row.accesskit_node().label());
        let number = focused.and_then(|label| {
            let after = label.split("session-").nth(1)?;
            after.get(..3)?.parse::<usize>().ok()
        });
        furthest = furthest.max(number.unwrap_or(0));
    }
    assert!(furthest > 30, "Tab stopped at session {furthest}");
}

#[test]
fn keys_in_the_search_field_do_not_scroll_the_list() {
    let mut harness = harness(many_sessions(), 680.0);
    harness.run();
    let search = "Search project, session name or ID";
    let shows = |harness: &Harness<App>, number: &str| {
        let label = format!("Details of Unnamed session, session-{number}");
        harness.query_by_label_contains(&label).is_some()
    };
    harness.get_by_label(search).focus();
    harness.run();
    // A scan begins and ends while the user types.
    let (_sender, receiver) = channel();
    harness.state_mut().scans[1] = Some(receiver);
    harness.run_steps(3);
    harness.get_by_label("Reading session data…");
    harness.state_mut().scans[1] = None;
    harness.run();
    for key in [egui::Key::End, egui::Key::PageDown] {
        harness.key_press(key);
        harness.run();
        assert!(shows(&harness, "000"), "{key:?} scrolled down");
    }
    // Without the field, the same key scrolls.
    harness.key_press(egui::Key::Escape);
    harness.run();
    harness.key_press(egui::Key::End);
    harness.run();
    assert!(shows(&harness, "099") && !shows(&harness, "000"));

    harness.get_by_label(search).focus();
    harness.run();
    for key in [egui::Key::Home, egui::Key::PageUp] {
        harness.key_press(key);
        harness.run();
        assert!(shows(&harness, "099"), "{key:?} scrolled up");
    }
}

#[test]
fn sizes_and_dates_are_readable() {
    use std::time::{Duration, UNIX_EPOCH};
    assert_eq!(view::size_text(1023), "1023 B");
    assert_eq!(view::size_text(1536), "1.5 KB");
    assert_eq!(view::size_text(3 << 30), "3.0 GB");
    let at = |secs| view::date_text(Some(UNIX_EPOCH + Duration::from_secs(secs)));
    assert_eq!(at(0), "1970-01-01 00:00");
    assert_eq!(at(1_709_251_199), "2024-02-29 23:59");
    assert_eq!(at(1_797_940_800), "2026-12-22 12:00");
    assert_eq!(
        crate::model::record_time("2026-12-13T09:30:00.5Z").as_deref(),
        Some("2026-12-13 09:30")
    );
    assert_eq!(crate::model::record_time("tell me a secret"), None);
}

#[test]
fn information_and_delete_on_server_open_links_only_on_a_click_and_lead_back() {
    use std::sync::{Arc, Mutex};
    let opened = Arc::new(Mutex::new(Vec::new()));
    let log = opened.clone();
    let mut world = nowhere();
    world.open = Box::new(move |url| {
        log.lock().unwrap().push(url.to_owned());
        false
    });
    let mut app = App::new(false, world);
    show(&mut app, Fixture::new().collect());
    let mut harness = harness(app, 960.0);
    harness.run();

    ask(&mut harness, "Help and information");
    harness.get_by_label("Information").click();
    harness.run();
    for title in [
        "What MASKL deletes",
        "Tested versions",
        "Updates",
        "Limits",
        "Third-party notices",
    ] {
        // In the list on the left, and above the text once it is chosen.
        assert_eq!(harness.get_all_by_label(title).count(), 1, "{title}");
        harness.get_by_label(title).click();
        harness.run();
        assert_eq!(harness.get_all_by_label(title).count(), 2, "{title}");
    }
    harness.get_by_label_contains("TERMS AND CONDITIONS FOR USE");
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert!(harness.query_by_label("Tested versions").is_none());
    harness.get_by_label("Refresh");

    ask(&mut harness, "Help and information");
    harness.get_by_label("Delete on server").click();
    harness.run();
    harness.get_by_label("Do this first, before you delete in MASKL.");
    // What was not confirmed is one click away. Escape closes only that.
    let limit = "Not confirmed: the steps in the app";
    assert!(harness.query_by_label_contains(limit).is_none());
    ask(&mut harness, "About deleting on the server");
    harness.get_by_label_contains(limit);
    close_help(&mut harness);
    assert!(harness.query_by_label_contains(limit).is_none());
    let step = "Quit the app fully and press Refresh in MASKL. Delete what is still listed.";
    harness.get_by_label(step).click();
    harness.run();
    use egui_kittest::kittest::NodeT;
    let box_ = harness.get_by_label(step);
    assert_eq!(
        box_.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    assert_eq!(*opened.lock().unwrap(), [""; 0]);
    // The button of each provider is in view without scrolling.
    let codex = "Open archived chats on chatgpt.com";
    harness.get_by_label(codex).click();
    harness.run();
    let mut urls = vec!["https://chatgpt.com/settings/archived-chats"];
    assert_eq!(*opened.lock().unwrap(), urls);
    harness.get_by_label("Claude Code").click();
    harness.run();
    assert!(harness.query_by_label(codex).is_none());
    harness
        .get_by_label("Open privacy settings on claude.ai")
        .click();
    harness.run();
    urls.push("https://claude.ai/settings/data-privacy-controls");
    assert_eq!(*opened.lock().unwrap(), urls);
    harness.get_by_label_contains("The browser did not open");
    ask(&mut harness, "About deleting on the server");
    ask(&mut harness, "Anthropic: how long data is stored");
    urls.push("https://privacy.claude.com/en/articles/10023548-how-long-do-you-store-my-data");
    assert_eq!(*opened.lock().unwrap(), urls);
    close_help(&mut harness);
    harness.get_by_label("Back to sessions").click();
    harness.run();
    assert!(harness.query_by_label("Back to sessions").is_none());
    harness.get_by_label("Refresh");
}
