//! The main screen. It shows inventories and keeps the selection; it changes no data itself.

#[cfg(windows)]
use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
};
use std::{
    ffi::OsString,
    sync::{
        Arc,
        mpsc::{Receiver, TryRecvError, channel},
    },
    thread,
};

use eframe::egui::{
    self, Align2, Color32, FontId, Id, Rect, Role, Sense, Ui, WidgetInfo, pos2,
    text::{LayoutJob, TextWrapping},
    vec2,
};

#[cfg(windows)]
use super::{
    action::{Action, Event, Exit, Request},
    update::Updater,
};
use super::{
    fonts,
    help::{self, Help},
    icons, theme,
    view::{
        AGE_CHOICES, BLOCKED, Chosen, Details, Filter, Loaded, Row, SIZE_CHOICES, Sort, Status,
        Tab, UNNAMED, count_text, date_text, details, one_line, open_key, path_text, project_key,
        project_name, session_name, size_text, state_text,
    },
    widgets,
};
use crate::{
    inventory::{self, Cache},
    model::{Project, Provider, RootState, RunState},
    proc::{Processes, running_texts},
};
#[cfg(windows)]
use crate::{
    run,
    update::{self, windows::Lock},
};

/// Narrower than this, the details replace the list.
const SPLIT_WIDTH: f32 = 900.0;
const DETAILS_WIDTH: f32 = 380.0;
const INDENT: f32 = 20.0;
/// Room for the size and the status at the right of a row.
const RIGHT: f32 = 100.0;
/// More lines than this in one list of the details are only counted.
const LINES: usize = 200;
/// Properties of the details that only "?" shows.
const TECHNICAL: [&str; 4] = ["Kind", "Created (UTC)", "With subagents", "Subagents"];

type Scan = (Cache, Loaded);

const PROVIDERS: [Provider; 2] = [Provider::Codex, Provider::Claude];

type Lookup = dyn Fn(&str) -> Option<OsString> + Send + Sync;
#[cfg(windows)]
type Find = dyn Fn(Provider, &Path) -> io::Result<run::Program> + Send + Sync;

/// How the window reaches the outside world, so that tests never reach a real provider.
pub struct World {
    pub env: Box<Lookup>,
    pub processes: fn() -> Processes,
    /// Opens a link that the user clicked. `false` if that failed.
    pub open: Box<dyn Fn(&str) -> bool + Send + Sync>,
    #[cfg(windows)]
    pub find: Box<Find>,
    /// See `execute::Access`.
    #[cfg(windows)]
    pub folder: PathBuf,
    /// Held while something is archived or deleted.
    #[cfg(windows)]
    pub lock: Box<dyn Fn() -> Result<Lock, String> + Send + Sync>,
}

impl World {
    fn real() -> Self {
        Self {
            env: Box::new(|name| std::env::var_os(name)),
            processes: Processes::read,
            open: Box::new(help::open_in_browser),
            #[cfg(windows)]
            find: Box::new(run::find),
            #[cfg(windows)]
            folder: run::neutral_folder(),
            #[cfg(windows)]
            lock: Box::new(update::lock_job),
        }
    }
}

pub struct App {
    glass: bool,
    world: Arc<World>,
    /// Shown instead of the main screen from the request until its results are closed.
    #[cfg(windows)]
    action: Option<Action>,
    /// Codex and Claude Code, like all pairs here. `None` before the first scan of a provider ends,
    /// and if its last scan failed.
    loaded: [Option<Loaded>; 2],
    tabs: [Tab; 2],
    current: usize,
    /// The user or the first inventories decided which provider is shown.
    picked: bool,
    scans: [Option<Receiver<Scan>>; 2],
    caches: [Cache; 2],
    chosen: Option<Chosen>,
    details: Option<Details>,
    /// The row with the filters and the order is shown.
    filters: bool,
    help: Help,
    #[cfg(windows)]
    updater: Updater,
}

pub fn name(provider: Provider) -> &'static str {
    match provider {
        Provider::Codex => "Codex",
        Provider::Claude => "Claude Code",
    }
}

impl App {
    /// `updated`: this is the restart after an update, so there is nothing to look for.
    pub fn start(glass: bool, ctx: &egui::Context, updated: bool) -> Self {
        let mut app = Self::new(glass, World::real());
        #[cfg(windows)]
        if !updated {
            app.updater.check(ctx);
        }
        #[cfg(not(windows))]
        let _ = updated;
        app.refresh(ctx);
        app
    }

    fn new(glass: bool, world: World) -> Self {
        Self {
            glass,
            world: Arc::new(world),
            #[cfg(windows)]
            action: None,
            loaded: Default::default(),
            tabs: Default::default(),
            current: 0,
            picked: false,
            scans: Default::default(),
            caches: Default::default(),
            chosen: None,
            details: None,
            filters: false,
            help: Help::new(),
            #[cfg(windows)]
            updater: Updater::default(),
        }
    }

    /// The selected session IDs of the provider that is shown.
    fn selection(&self) -> Vec<String> {
        let selected = &self.tabs[self.current].selected;
        selected.iter().cloned().collect()
    }

    /// Makes a plan. Nothing changes before the user confirms it.
    #[cfg(windows)]
    fn request(&mut self, request: Request, ctx: &egui::Context) {
        if self.scanning() || self.action.is_some() {
            return;
        }
        let provider = PROVIDERS[self.current];
        let cache = std::mem::take(&mut self.caches[self.current]);
        self.action = Some(Action::plan(&self.world, provider, request, cache, ctx));
    }

    /// Takes what the threads have finished. It also runs while the window is hidden.
    fn tick(&mut self, ctx: &egui::Context) {
        self.receive();
        #[cfg(windows)]
        self.updater.tick(ctx);
        #[cfg(windows)]
        match self.action.as_mut().and_then(|action| action.tick(ctx)) {
            Some(Event::Planned(cache)) => self.caches[self.current] = cache,
            Some(Event::Finished) => self.refresh(ctx),
            None => {}
        }
    }

    /// Either provider is still being read. Until both are, nothing may be planned.
    fn scanning(&self) -> bool {
        self.scans.iter().any(Option::is_some)
    }

    /// The provider that is shown has nothing to show yet.
    fn first_scan(&self) -> bool {
        self.loaded[self.current].is_none() && self.scans[self.current].is_some()
    }

    /// Reads both providers again, each in its own thread.
    fn refresh(&mut self, ctx: &egui::Context) {
        if self.scanning() {
            return;
        }
        for (i, provider) in PROVIDERS.into_iter().enumerate() {
            let (sender, receiver) = channel();
            let mut cache = std::mem::take(&mut self.caches[i]);
            let ctx = ctx.clone();
            let world = self.world.clone();
            self.scans[i] = Some(receiver);
            thread::spawn(move || {
                let data =
                    inventory::collect_one(&*world.env, provider, &mut cache, world.processes);
                let _ = sender.send((cache, Loaded::new(data)));
                ctx.request_repaint();
            });
        }
    }

    fn receive(&mut self) {
        for i in 0..self.scans.len() {
            let Some(scan) = &self.scans[i] else { continue };
            match scan.try_recv() {
                Ok((cache, loaded)) => {
                    self.caches[i] = cache;
                    self.scans[i] = None;
                    self.show(i, loaded);
                }
                Err(TryRecvError::Empty) => {}
                // The thread panicked. An old list must not look like the current one.
                Err(TryRecvError::Disconnected) => {
                    self.scans[i] = None;
                    self.loaded[i] = None;
                    self.describe();
                }
            }
        }
    }

    /// Takes a new inventory and keeps what the user chose, as far as it is still listed.
    fn show(&mut self, i: usize, loaded: Loaded) {
        self.tabs[i].keep_listed(&loaded);
        self.loaded[i] = Some(loaded);
        // At first, open Claude Code if there is nothing of Codex to show, not even an error.
        if let [Some(codex), Some(claude)] = &self.loaded
            && !self.picked
        {
            let [codex, claude] = [codex, claude].map(|l| l.home().map(|r| &r.state));
            let only_claude = matches!(codex, Some(RootState::Missing(_)))
                && matches!(claude, Some(RootState::Ready(_)));
            self.current = usize::from(only_claude);
            self.picked = true;
        }
        self.describe();
    }

    fn describe(&mut self) {
        self.details = self.chosen.as_ref().and_then(|chosen| {
            let loaded = self.loaded[self.current].as_ref()?;
            details(loaded, chosen)
        });
        if self.details.is_none() {
            self.chosen = None;
        }
    }

    fn choose(&mut self, chosen: Option<Chosen>) {
        self.chosen = chosen;
        self.describe();
    }

    fn selectors(&mut self, ui: &mut Ui) {
        let mut pick = None;
        ui.columns(2, |columns| {
            for (i, (ui, provider)) in columns.iter_mut().zip(PROVIDERS).enumerate() {
                let loaded = self.loaded[i].as_ref();
                let (summary, problem) = match loaded.map(|l| (l, l.home().map(|r| &r.state))) {
                    None if self.scans[i].is_some() => ("Scanning…".into(), false),
                    None => ("Could not be read".into(), true),
                    Some((l, Some(RootState::Ready(_)))) => {
                        let count = l.nodes.iter().filter(|n| !n.subagent).count();
                        let size = l.data.projects.iter().map(|p| p.size()).sum();
                        let summary =
                            format!("{} · {}", count_text(count, "session"), size_text(size));
                        (summary, false)
                    }
                    Some((_, Some(RootState::Missing(_)))) => ("Not found".into(), false),
                    Some(_) => ("Cannot be read".into(), true),
                };
                if selector(ui, name(provider), &summary, problem, i == self.current) {
                    pick = Some(i);
                }
            }
        });
        if let Some(i) = pick {
            self.picked = true;
            if i != self.current {
                self.current = i;
                self.choose(None);
            }
        }
    }

    fn header(&mut self, ui: &mut Ui, frame: egui::Frame, details_only: bool) {
        ui.spacing_mut().item_spacing.y = 0.0;
        // In a low window, the details need this room too. Closing them brings it back.
        if !details_only || ui.ctx().content_rect().height() >= 480.0 {
            let mut above = frame;
            above.inner_margin.bottom = 0;
            above.show(ui, |ui| self.selectors(ui));
        }
        // The chosen provider's tab has the same fill and joins it.
        frame.fill(theme::GLASS).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = theme::S1;
            self.toolbar(ui, details_only);
        });
    }

    fn toolbar(&mut self, ui: &mut Ui, details_only: bool) {
        let (mut refresh, mut information, mut server) = (false, false, false);
        let (first_scan, scanning) = (self.first_scan(), self.scanning());
        let loaded = self.loaded[self.current].as_ref();
        // Where the details replace the list, they need the room of the warnings and filters.
        let listed = loaded.filter(|_| !details_only);
        let tab = &mut self.tabs[self.current];
        let before = tab.filter.clone();
        let order = tab.sort;
        let (filtered, count) = (tab.filter.is_on(), tab.filter.count());
        let mut clear = false;
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                // Otherwise the empty list says it.
                if scanning && !first_scan {
                    reading(ui);
                }
                if listed.is_some() {
                    widgets::search_field(
                        ui,
                        &mut tab.filter.text,
                        "Search project, session name or ID",
                    );
                }
            },
            |ui| {
                widgets::help(ui, "Help and information", |ui| {
                    ui.horizontal(|ui| {
                        let icon = Some(icons::FILE_TEXT);
                        information = widgets::button(ui, icon, "Information").clicked();
                        server = widgets::button(ui, None, "Delete on server").clicked();
                    });
                    if let Some(loaded) = loaded {
                        totals(ui, loaded);
                    }
                });
                ui.add_enabled_ui(!scanning, |ui| {
                    refresh = widgets::button(ui, Some(icons::REFRESH), "Refresh").clicked();
                });
                if listed.is_some() {
                    let icon = if self.filters {
                        icons::CHEVRON_DOWN
                    } else {
                        icons::CHEVRON_RIGHT
                    };
                    // A filter that is on shows also while the row is closed.
                    let text = if count > 0 {
                        format!("Filters ({count})")
                    } else {
                        "Filters".into()
                    };
                    let button = widgets::button(ui, Some(icon), &text);
                    self.filters ^= button.clicked();
                    ui.ctx()
                        .accesskit_node_builder(button.id, |node| node.set_expanded(self.filters));
                    if filtered {
                        let icon = Some(icons::FILTER_X);
                        clear = widgets::ghost_button(ui, icon, "Clear filters").clicked();
                    }
                }
                #[cfg(windows)]
                self.updater.indicator(ui);
            },
        );
        let mut again = false;
        if let Some(loaded) = listed {
            if self.filters {
                ui.horizontal_wrapped(|ui| {
                    filters(ui, loaded, &mut tab.filter);
                    age_combo(ui, &mut tab.filter.min_age);
                    sort_combo(ui, &mut tab.sort);
                });
            }
            if clear {
                tab.filter = Filter::default();
            }
            if tab.filter != before || tab.sort != order {
                tab.arrange(loaded);
            }
            again = problems(ui, loaded, scanning);
        }
        if refresh || again {
            self.refresh(ui.ctx());
        }
        if information {
            self.help.open_information();
        }
        if server {
            self.help.open_server(self.current == 1);
        }
    }

    /// What is selected, and what can be done with it.
    fn footer(&mut self, ui: &mut Ui) {
        let Some(loaded) = &self.loaded[self.current] else {
            return;
        };
        #[cfg(windows)]
        let purge = (self.current == 1).then(|| self.purge_target());
        #[cfg(windows)]
        let scanning = self.scanning();
        let tab = &self.tabs[self.current];
        let (more, size) = tab.selected_size(loaded);
        let count = tab.selected.len();
        let mut about = Vec::new();
        if count > 0 {
            let sessions = count_text(count, "session");
            let projects = count_text(tab.selected_projects(loaded), "project");
            about.push(format!("Selected: {sessions} in {projects}."));
            if more > 0 {
                let s = if more == 1 { "" } else { "s" };
                about.push(format!("+ {more} subagent{s} or side chat{s}"));
            }
            about.push(format!("{} estimated", size_text(size)));
        }
        // What is hidden, and why something cannot be done, is not behind "?".
        let mut limits = Vec::new();
        if tab.hidden > 0 {
            let text = format!("{} selected hidden by the filter", tab.hidden);
            limits.push((theme::WAITING, text));
        }
        #[cfg(windows)]
        if let Some(Err(reason)) = purge {
            limits.push((theme::TEXT_SECONDARY, reason.into()));
        }
        if !limits.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().interact_size.y = 18.0;
                for (color, text) in &limits {
                    if *color == theme::WAITING {
                        widgets::icon(ui, icons::ALERT, theme::BODY, *color);
                    }
                    ui.label(egui::RichText::new(text).color(*color));
                }
            });
        }

        let all_selected = tab.matching.iter().all(|id| tab.selected.contains(id));
        let all = if tab.filter.is_on() {
            "Select all shown"
        } else {
            "Select all"
        };
        let (mut select, mut deselect) = (false, false);
        #[cfg(windows)]
        let mut request: Option<Request> = None;
        let selection = |ui: &mut Ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().interact_size.y = 18.0;
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut text = format!("{count} selected");
                if count > 0 {
                    text.push_str(&format!(" · {}", size_text(size)));
                }
                ui.label(egui::RichText::new(text).font(fonts::semibold(theme::BODY)));
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!all_selected, |ui| {
                        let icon = Some(icons::LIST_CHECKS);
                        select = widgets::ghost_button(ui, icon, all).clicked();
                    });
                    ui.add_enabled_ui(count > 0, |ui| {
                        deselect = widgets::ghost_button(ui, None, "Deselect all").clicked();
                    });
                });
            });
        };
        // From right to left.
        let actions = |ui: &mut Ui| {
            #[cfg(windows)]
            {
                let ids = || self.selection();
                let ready = !scanning && count > 0;
                widgets::help(ui, "About these actions", |ui| {
                    for text in &about {
                        widgets::wrapped(ui, text);
                    }
                    let texts = if let Some(target) = &purge {
                        [
                            target.as_ref().err().copied().unwrap_or(
                                "Purge deletes all sessions of the selected project and also its \
                                 memory.",
                            ),
                            "\"Delete\" keeps project memory. Purge deletes it.",
                            "Claude Code has no command to archive a session.",
                        ]
                    } else {
                        [
                            "Archiving only hides a session. It frees no space.",
                            "Unarchiving moves it back to Codex's list.",
                            NO_PURGE,
                        ]
                    };
                    for text in texts {
                        widgets::wrapped(ui, text);
                    }
                });
                if let Some(target) = &purge {
                    ui.add_enabled_ui(!scanning && target.is_ok(), |ui| {
                        let name = "Purge project data and memory";
                        let icon = Some(icons::ALERT);
                        if widgets::large_danger_button(ui, icon, "Purge", name).clicked() {
                            request = target.as_ref().ok().cloned().map(Request::Purge);
                        }
                    });
                }
                ui.add_enabled_ui(ready, |ui| {
                    let icon = Some(icons::TRASH);
                    if widgets::large_danger_button(ui, icon, "Delete", "Delete selected").clicked()
                    {
                        request = Some(Request::Delete(ids()));
                    }
                    // Claude Code has no command to archive a session.
                    if purge.is_some() {
                        return;
                    }
                    let icon = Some(icons::INBOX);
                    if widgets::large_button(ui, icon, "Archive", "Archive selected").clicked() {
                        request = Some(Request::Archive(ids()));
                    }
                    if widgets::large_button(ui, None, "Unarchive", "Unarchive selected").clicked()
                    {
                        request = Some(Request::Unarchive(ids()));
                    }
                });
            }
        };
        egui::Sides::new()
            .height(theme::LARGE_HEIGHT)
            .shrink_left()
            .show(ui, selection, actions);

        if select || deselect {
            let tab = &mut self.tabs[self.current];
            if select {
                tab.selected.extend(tab.matching.iter().cloned());
            } else {
                tab.selected.clear();
            }
            tab.arrange(loaded);
        }
        #[cfg(windows)]
        if let Some(request) = request {
            self.request(request, ui.ctx());
        }
    }

    /// The project that the bottom bar can purge: all of its sessions are ticked and nothing
    /// else is. Or why there is none.
    #[cfg(windows)]
    fn purge_target(&self) -> Result<PathBuf, &'static str> {
        const SELECT: &str = "To purge, select all sessions of one project.";
        let loaded = self.loaded[self.current].as_ref().ok_or(SELECT)?;
        let tab = &self.tabs[self.current];
        if tab.filter.status == Status::NoSessions {
            return Err("To purge, open the details of a project.");
        }
        let selected = &tab.selected;
        let first = selected.first().and_then(|id| loaded.node(id));
        let project = loaded.nodes[first.ok_or(SELECT)?].project;
        let path = loaded.data.projects[project].path.clone().ok_or(
            "To purge, select all sessions of one project. This project's folder is not known.",
        )?;
        // Not `matching`: what a filter hides is purged too.
        let all: BTreeSet<&str> = loaded.roots[project]
            .iter()
            .filter(|&&node| !loaded.nodes[node].subagent)
            .map(|&node| loaded.session(node).id.as_str())
            .collect();
        let exact = all.into_iter().eq(selected.iter().map(String::as_str));
        exact.then_some(path).ok_or(SELECT)
    }

    /// For the project in the details.
    #[cfg(windows)]
    fn project_actions(&mut self, ui: &mut Ui) {
        let (Some(Chosen::Project(key)), Some(loaded)) = (&self.chosen, &self.loaded[self.current])
        else {
            return;
        };
        let data = &loaded.data;
        let mut projects = data.projects.iter().chain(&data.without_sessions);
        let project = projects.find(|project| project_key(project) == *key);
        let bare = project.is_some_and(|project| project.sessions.is_empty());
        let Some(path) = project.and_then(|project| project.path.clone()) else {
            widgets::wrapped(ui, "Project not known. Select its sessions in the list.");
            return;
        };
        let mut request: Option<fn(PathBuf) -> Request> = None;
        let claude = self.current == 1;
        let scanning = self.scanning();
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!scanning, |ui| {
                if !bare
                    && widgets::danger_button(ui, Some(icons::TRASH), "Delete all sessions")
                        .clicked()
                {
                    request = Some(Request::DeleteProject);
                }
                if bare && purge_button(ui) {
                    request = Some(Request::Purge);
                }
            });
            widgets::help(ui, "About deleting this project", |ui| {
                if !claude {
                    widgets::wrapped(ui, "Codex may keep memories that it made from them.");
                    widgets::wrapped(ui, NO_PURGE);
                    return;
                }
                if !bare {
                    widgets::wrapped(ui, "\"Delete all sessions\" keeps project memory.");
                }
                let text = if bare {
                    "Purge deletes project memory, with typed prompts and the settings entry. If \
                     shared memory stays, the plan says so."
                } else {
                    "Purge deletes project memory, with all sessions, typed prompts and the \
                     settings entry. If shared memory stays, the plan says so."
                };
                widgets::wrapped(ui, text);
            });
        });
        if claude {
            if !bare {
                ui.label("Project memory is KEPT.");
                ui.separator();
                ui.add_enabled_ui(!scanning, |ui| {
                    if purge_button(ui) {
                        request = Some(Request::Purge);
                    }
                });
            }
            ui.label("Project memory is DELETED.");
        }
        ui.separator();
        if let Some(request) = request {
            self.request(request(path), ui.ctx());
        }
    }

    fn list(&mut self, ui: &mut Ui) {
        let Some(loaded) = &self.loaded[self.current] else {
            if self.first_scan() {
                ui.horizontal(reading);
            } else {
                let title = format!("{} data could not be read", name(PROVIDERS[self.current]));
                let detail = "The scan stopped unexpectedly. Press Refresh to try again.";
                widgets::empty_state(ui, icons::ALERT, &title, Some(detail));
            }
            return;
        };
        let tab = &mut self.tabs[self.current];
        if tab.rows.is_empty() {
            empty(ui, loaded, &tab.filter);
            return;
        }
        let mut chosen = None;
        let mut changed = false;
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical()
            .id_salt(("list", self.current))
            .auto_shrink(false)
            .show_rows(ui, theme::ROW_HEIGHT, tab.rows.len(), |ui, range| {
                widgets::scroll_keys(ui);
                for at in range {
                    match tab.rows[at].clone() {
                        Row::Project {
                            project,
                            matching,
                            shown,
                            open,
                        } => {
                            let found = &loaded.data.projects[project];
                            let key = project_key(found);
                            let total = loaded.roots[project].len();
                            let sessions = if shown == total {
                                count_text(total, "session")
                            } else {
                                format!("{shown} of {total} sessions")
                            };
                            let selected = matching.iter().filter(|id| tab.selected.contains(*id));
                            let all_of_them =
                                !matching.is_empty() && selected.count() == matching.len();
                            let any = found.sessions.iter().any(|s| tab.selected.contains(&s.id));
                            // Like the number of sessions: with what goes with each.
                            let is_blocked =
                                |node: &usize| !loaded.session(*node).blocked.is_empty();
                            let blocked = loaded.roots[project].iter().filter(|&root| {
                                let others = loaded.nodes[*root].goes_with.iter();
                                is_blocked(root)
                                    || others
                                        .filter_map(|id| loaded.node(id))
                                        .any(|n| is_blocked(&n))
                            });
                            let blocked = blocked.count();
                            let row = RowText {
                                id: Id::unique(("project", self.current, project)),
                                depth: 0,
                                expander: Some(open),
                                checkbox: true,
                                checked: all_of_them,
                                mixed: !all_of_them && any,
                                enabled: !matching.is_empty(),
                                title: &project_name(found),
                                detail: &folder_text(found),
                                spoken: &folder_text(found),
                                blocked,
                                size: &size_text(found.size()),
                                status: &sessions,
                                color: theme::TEXT_SECONDARY,
                                fill: theme::BACKDROP_TOP,
                                chosen: self.chosen == Some(Chosen::Project(key.clone())),
                            };
                            let act = row.show(ui);
                            if act.check {
                                tab.toggle(&matching);
                                changed = true;
                            }
                            if act.expand && !tab.open.remove(&open_key(found)) {
                                tab.open.insert(open_key(found));
                            }
                            changed |= act.expand;
                            if act.open {
                                chosen = Some(Chosen::Project(key));
                            }
                        }
                        Row::NoSessions(at) => {
                            let found = &loaded.data.without_sessions[at];
                            let key = project_key(found);
                            let memory = loaded.memory_size(found);
                            let row = RowText {
                                id: Id::unique(("no-sessions", at)),
                                depth: 0,
                                expander: None,
                                checkbox: false,
                                checked: false,
                                mixed: false,
                                enabled: false,
                                title: &project_name(found),
                                detail: &folder_text(found),
                                spoken: &folder_text(found),
                                blocked: 0,
                                size: &size_text(memory),
                                status: if memory > 0 { "Memory" } else { "No memory" },
                                color: theme::TEXT_SECONDARY,
                                fill: theme::BACKDROP_TOP,
                                chosen: self.chosen == Some(Chosen::Project(key.clone())),
                            };
                            if row.show(ui).open {
                                chosen = Some(Chosen::Project(key));
                            }
                        }
                        Row::Session {
                            node,
                            depth,
                            open,
                            has_children,
                        } => {
                            let found = &loaded.nodes[node];
                            let session = loaded.session(node);
                            let id = session.id.as_str();
                            // A subagent's ID starts with its session's.
                            let shown_id = id.rsplit('/').next().unwrap_or(id);
                            let mut detail = Vec::new();
                            if found.subagent {
                                detail.push("Subagent".into());
                            } else if session.forked_from.is_some() {
                                let side = loaded.data.side_chats.iter().any(|s| s == id);
                                detail.push(if side { "Side chat" } else { "Fork" }.into());
                            }
                            if session.archived {
                                detail.push("Archived".into());
                            }
                            detail.push(format!("{} UTC", date_text(session.last_activity())));
                            let title = session_name(session);
                            let mut spoken = detail.clone();
                            spoken.insert(detail.len() - 1, one_line(shown_id));
                            // Only the ID tells unnamed sessions apart; the details have it too.
                            if title == UNNAMED {
                                detail.clone_from(&spoken);
                            }
                            // A subagent is selected exactly when something that takes it is.
                            let with_parent = found.subagent
                                && tab.selected.iter().any(|selected| {
                                    loaded.node(selected).is_some_and(|n| {
                                        loaded.nodes[n].goes_with.iter().any(|g| g == id)
                                    })
                                });
                            let color = match session.state {
                                _ if !session.blocked.is_empty() => theme::WAITING,
                                RunState::Alive => theme::RUNNING,
                                RunState::Dead => theme::TEXT_SECONDARY,
                                RunState::Unknown => theme::UNKNOWN,
                            };
                            let row = RowText {
                                id: Id::unique(("session", self.current, node)),
                                depth,
                                expander: has_children.then_some(open),
                                checkbox: true,
                                checked: with_parent || tab.selected.contains(id),
                                mixed: false,
                                enabled: !found.subagent,
                                title: &title,
                                detail: &detail.join(" · "),
                                spoken: &spoken.join(" · "),
                                blocked: 0,
                                size: &size_text(found.size),
                                status: state_text(session),
                                color,
                                fill: Color32::TRANSPARENT,
                                chosen: matches!(&self.chosen, Some(Chosen::Session(c)) if c == id),
                            };
                            let act = row.show(ui);
                            if act.check {
                                tab.toggle(std::slice::from_ref(&session.id));
                                changed = true;
                            }
                            if act.expand && !tab.open.remove(id) {
                                tab.open.insert(id.to_owned());
                            }
                            changed |= act.expand;
                            if act.open {
                                chosen = Some(Chosen::Session(id.to_owned()));
                            }
                        }
                    }
                }
            });
        if changed {
            tab.arrange(loaded);
            ui.ctx().request_repaint();
        }
        if chosen.is_some() {
            self.choose(chosen);
        }
    }

    fn details_view(&mut self, ui: &mut Ui) {
        let Some(details) = &self.details else { return };
        let mut close = false;
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&details.title).font(fonts::semibold(theme::TITLE)),
                    )
                    .truncate(),
                );
            },
            |ui| {
                close = widgets::icon_button(ui, icons::X, "Close details").clicked();
                widgets::help(ui, "Technical details", |ui| {
                    for (label, value) in &details.properties {
                        if TECHNICAL.contains(label) {
                            property(ui, label, value);
                        }
                    }
                    for (title, lines) in &details.sections {
                        widgets::section_heading(ui, title);
                        for line in lines.iter().take(LINES) {
                            widgets::wrapped(ui, line);
                        }
                        if lines.len() > LINES {
                            ui.label(format!("and {} more", lines.len() - LINES));
                        }
                    }
                });
            },
        );
        #[cfg(windows)]
        self.project_actions(ui);
        let Some(details) = &self.details else { return };
        egui::ScrollArea::vertical()
            .id_salt(("details", &self.chosen.as_ref().map(|c| format!("{c:?}"))))
            .auto_shrink(false)
            .show(ui, |ui| {
                widgets::scroll_keys(ui);
                let blocked = details
                    .sections
                    .iter()
                    .filter(|(title, _)| *title == BLOCKED);
                for reason in blocked.flat_map(|(_, reasons)| reasons) {
                    ui.horizontal(|ui| {
                        widgets::icon(ui, icons::ALERT, theme::BODY, theme::WAITING);
                        let text = format!("Blocked: {reason}");
                        let text = egui::RichText::new(text).color(theme::WAITING);
                        ui.add(egui::Label::new(text).truncate());
                    });
                }
                for (label, value) in &details.copies {
                    property(ui, label, value);
                    widgets::copy_button(
                        ui,
                        label,
                        &format!("Copy {}", label.replace("Project", "project")),
                        value,
                    );
                }
                for (label, value) in &details.properties {
                    if !TECHNICAL.contains(label) {
                        property(ui, label, value);
                    }
                }
            });
        if close {
            self.choose(None);
        }
    }

    fn draw(&mut self, ui: &mut Ui) {
        widgets::paint_backdrop(
            &ui.ctx().layer_painter(egui::LayerId::background()),
            ui.ctx().content_rect(),
        );
        let frame = egui::Frame::new().inner_margin(egui::Margin::symmetric(theme::M4, theme::M2));
        #[cfg(windows)]
        let selected = (!self.scanning()).then(|| self.tabs[self.current].selected.len());
        #[cfg(windows)]
        if let Some(action) = &mut self.action {
            if let Some(exit) = action.show(ui, selected) {
                self.action = None;
                if let Exit::Again(request) = exit {
                    self.request(request, ui.ctx());
                }
                ui.ctx().request_repaint();
            }
            return;
        }
        if self.help.show(ui, frame, &*self.world.open) {
            return;
        }
        let split = ui.available_width() >= SPLIT_WIDTH;
        let details_only = !split && self.details.is_some();
        egui::Panel::top("header")
            .frame(egui::Frame::new())
            .show(ui, |ui| self.header(ui, frame, details_only));
        egui::Panel::bottom("footer")
            .frame(frame.fill(theme::GLASS))
            .show(ui, |ui| self.footer(ui));
        if split && self.details.is_some() {
            egui::Panel::right("details")
                .frame(frame.fill(theme::RAISED))
                .exact_size(DETAILS_WIDTH)
                .resizable(false)
                .show(ui, |ui| self.details_view(ui));
        }
        let center = if details_only {
            frame.fill(theme::RAISED)
        } else {
            frame
        };
        egui::CentralPanel::default().frame(center).show(ui, |ui| {
            if !split && self.details.is_some() {
                self.details_view(ui);
            } else {
                self.list(ui);
            }
        });
        #[cfg(windows)]
        self.updater.dialog(ui.ctx(), &*self.world.open);
    }
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.glass {
            [0.0; 4]
        } else {
            theme::CANVAS.to_normalized_gamma_f32()
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.tick(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

#[cfg(windows)]
const NO_PURGE: &str = "Codex has no command to purge a project, so there is no purge button.";

#[cfg(windows)]
fn purge_button(ui: &mut Ui) -> bool {
    widgets::danger_button(ui, Some(icons::ALERT), "Purge project data and memory").clicked()
}

/// One of the two provider buttons.
fn selector(ui: &mut Ui, title: &str, summary: &str, problem: bool, selected: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 52.0), Sense::click());
    let label = format!("{title}: {summary}");
    response.widget_info(|| WidgetInfo::selected(Role::Tab, true, selected, &label));
    let painter = ui.painter();
    let mut fill = match selected {
        true => theme::GLASS,
        false => theme::BACKDROP_TOP,
    };
    if response.is_pointer_button_down_on() {
        fill = theme::CONTROL;
    } else if response.hovered() {
        fill = theme::ROW_HOVER;
    }
    let mut tab = rect;
    if !selected {
        tab.max.y -= theme::ROW_GAP;
    }
    painter.rect_filled(tab, theme::R_LG, fill);
    if selected {
        widgets::chosen_bar(painter, tab, true);
    }
    if response.has_focus() {
        // Inside: the toolbar is right below it.
        widgets::focus_ring(painter, tab.shrink(4.0), theme::R_LG);
    }
    let left = rect.left() + theme::S4;
    text_at(
        ui,
        pos2(left, rect.top() + 18.0),
        rect.width() - 2.0 * theme::S4,
        title,
        fonts::semibold(theme::TITLE),
        if selected {
            theme::TEXT_PRIMARY
        } else {
            theme::TEXT_SECONDARY
        },
    );
    let mut x = left;
    if problem {
        ui.painter().text(
            pos2(x, rect.top() + 37.0),
            Align2::LEFT_CENTER,
            icons::ALERT,
            fonts::icon(theme::BODY),
            theme::INTERRUPTED,
        );
        x += theme::S4 + theme::S1;
    }
    text_at(
        ui,
        pos2(x, rect.top() + 37.0),
        rect.right() - x - theme::S3,
        summary,
        FontId::proportional(theme::BODY),
        theme::TEXT_SECONDARY,
    );
    response.clicked()
}

/// One line, cut with an ellipsis at `width`, vertically centered on `at`. Returns its right end.
fn text_at(ui: &Ui, at: egui::Pos2, width: f32, text: &str, font: FontId, color: Color32) -> f32 {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = TextWrapping::truncate_at_width(width.max(0.0));
    let galley = ui.painter().layout_job(job);
    let (left, right) = (
        pos2(at.x, at.y - galley.size().y / 2.0),
        at.x + galley.size().x,
    );
    ui.painter().galley(left, galley, color);
    right
}

struct RowText<'a> {
    id: Id,
    depth: usize,
    /// `Some(open)` if the row has something below it.
    expander: Option<bool>,
    /// Without one, the row cannot be selected.
    checkbox: bool,
    checked: bool,
    mixed: bool,
    enabled: bool,
    title: &'a str,
    detail: &'a str,
    /// The detail for screen readers, which can say more.
    spoken: &'a str,
    /// How many sessions in this row are blocked, if its status does not say it.
    blocked: usize,
    size: &'a str,
    status: &'a str,
    color: Color32,
    /// Of the row.
    fill: Color32,
    chosen: bool,
}

#[derive(Default)]
struct Act {
    check: bool,
    expand: bool,
    open: bool,
}

impl RowText<'_> {
    fn show(&self, ui: &mut Ui) -> Act {
        let (mut rect, _) = ui.allocate_exact_size(
            vec2(ui.available_width(), theme::ROW_HEIGHT),
            Sense::hover(),
        );
        let row = ui.interact(rect, self.id, Sense::click());
        let mut spoken = format!(
            "Details of {}, {}, {}, {}",
            self.title, self.spoken, self.size, self.status
        );
        let blocked = format!("Blocked ({})", self.blocked);
        if self.blocked > 0 {
            spoken.push_str(&format!(", {blocked}"));
        }
        row.widget_info(|| WidgetInfo::labeled(Role::Button, true, &spoken));
        rect.max.y -= theme::ROW_GAP;
        widgets::row_background(
            ui,
            rect,
            self.id,
            self.fill,
            row.contains_pointer(),
            self.chosen,
            row.has_focus(),
        );
        let mut focused = row.gained_focus();
        let mut act = Act {
            open: row.clicked(),
            ..Act::default()
        };

        let mut x = rect.left() + theme::S2 + self.depth as f32 * INDENT;
        let expander = Rect::from_min_size(pos2(x, rect.center().y - 12.0), vec2(20.0, 24.0));
        if let Some(open) = self.expander {
            let button = ui.interact(expander, self.id.with("expand"), Sense::click());
            let verb = if open { "Collapse" } else { "Expand" };
            let label = format!("{verb} {}", self.title);
            button.widget_info(|| WidgetInfo::labeled(Role::Button, true, &label));
            let icon = if open {
                icons::CHEVRON_DOWN
            } else {
                icons::CHEVRON_RIGHT
            };
            ui.painter().text(
                expander.center(),
                Align2::CENTER_CENTER,
                icon,
                fonts::icon(14.0),
                theme::TEXT_SECONDARY,
            );
            if button.has_focus() {
                widgets::focus_ring(ui.painter(), expander, theme::R_SM);
            }

            focused |= button.gained_focus();
            act.expand = button.clicked();
        }
        x = expander.right() + theme::S1;

        let mut checked = self.checked;
        let area = Rect::from_min_size(pos2(x, rect.center().y - 12.0), vec2(20.0, 24.0));
        // A child that takes no room: a scope would move the next row up into this one.
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(area)
                .scope_id(self.id.with("check")),
        );
        child.spacing_mut().interact_size = vec2(20.0, 24.0);
        if !self.checkbox {
            child.set_invisible();
        }
        if !self.enabled {
            child.disable();
        }
        widgets::checkbox_style(&mut child, self.checked || self.mixed);
        let check = child.add(egui::Checkbox::without_text(&mut checked).indeterminate(self.mixed));
        let label = format!("Select {}, {}", self.title, self.spoken);
        check.widget_info(|| {
            let mut info = WidgetInfo::selected(Role::CheckBox, self.enabled, self.checked, &label);
            if self.mixed {
                info.selected = None;
            }
            info
        });

        if check.has_focus() {
            widgets::focus_ring(ui.painter(), check.rect.shrink(2.0), theme::R_SM);
        }
        focused |= check.gained_focus();
        // Tab only reaches rows that are in view, so the ones around this one must be too.
        if focused {
            ui.scroll_to_rect(rect.expand2(vec2(0.0, theme::ROW_HEIGHT)), None);
        }
        act.check = check.clicked();

        x = area.right() + theme::S3;
        let right = rect.right() - theme::S2 - RIGHT;
        let width = right - x - theme::S2;
        let (top, bottom) = (rect.top() + 17.0, rect.top() + 35.0);
        let small = FontId::proportional(theme::SMALL);
        let body = FontId::proportional(theme::BODY);
        let title_font = if self.depth == 0 {
            fonts::semibold(theme::BODY)
        } else {
            body.clone()
        };
        // Room for the warning beside the name.
        let warning = if self.blocked > 0 { 100.0 } else { 0.0 };
        let end = text_at(
            ui,
            pos2(x, top),
            width - warning,
            self.title,
            title_font,
            theme::TEXT_PRIMARY,
        );
        if self.blocked > 0 {
            let left = end + theme::S3;
            ui.painter().text(
                pos2(left, top),
                Align2::LEFT_CENTER,
                icons::ALERT,
                fonts::icon(theme::BODY),
                theme::WAITING,
            );
            let at = pos2(left + theme::S4 + theme::S1, top);
            text_at(ui, at, warning, &blocked, small.clone(), theme::WAITING);
        }
        text_at(
            ui,
            pos2(x, bottom),
            width,
            self.detail,
            small.clone(),
            theme::TEXT_SECONDARY,
        );
        text_at(
            ui,
            pos2(right, top),
            RIGHT,
            self.size,
            body,
            theme::TEXT_PRIMARY,
        );
        // "Blocked" also has its icon.
        let mut right = right;
        if self.color == theme::WAITING {
            let at = pos2(right, bottom);
            let icon = fonts::icon(theme::SMALL);
            ui.painter()
                .text(at, Align2::LEFT_CENTER, icons::ALERT, icon, self.color);
            right += theme::S4;
        }
        text_at(
            ui,
            pos2(right, bottom),
            RIGHT,
            self.status,
            small,
            self.color,
        );
        act
    }
}

fn property(ui: &mut Ui, label: &str, value: &str) {
    widgets::property_row(ui, label, |ui| widgets::wrapped(ui, value));
}

/// The path of a project and what is known about its folder.
fn folder_text(project: &Project) -> String {
    let path = project.path.as_deref();
    let path = path.map_or("Project folder is not known".into(), path_text);
    match project.folder_missing {
        Some(true) => format!("Folder is missing · {path}"),
        Some(false) => path,
        None => format!("Folder is not checked · {path}"),
    }
}

fn reading(ui: &mut Ui) {
    ui.spinner();
    ui.label("Reading session data…");
}

fn totals(ui: &mut Ui, loaded: &Loaded) {
    let subagents = loaded.nodes.iter().filter(|n| n.subagent).count();
    let projects = loaded.data.projects.len();
    let kept: u64 = loaded.data.unassigned.iter().filter_map(|k| k.size).sum();
    let mut text = format!(
        "{} · {}",
        count_text(projects, "project"),
        count_text(subagents, "subagent")
    );
    if kept > 0 {
        text.push_str(&format!(" · {} outside sessions", size_text(kept)));
    }
    let others = loaded.data.without_sessions.len();
    if others > 0 {
        let count = count_text(others, "project");
        text.push_str(&format!(" · {count} without sessions"));
    }
    text.push_str(" · sizes are estimates");
    widgets::wrapped(ui, &text);
    if others > 0 {
        let text = "The status filter \"No sessions left\" lists projects without sessions: MASKL \
                    found no sessions that ran in these folders. Worktrees are listed separately.";
        widgets::wrapped(ui, text);
    }
}

/// An icon and text, so that it is not confused with a destructive action.
pub fn problem(ui: &mut Ui, color: Color32, text: &str) {
    ui.horizontal(|ui| {
        widgets::icon(ui, icons::ALERT, theme::BODY, color);
        ui.add(egui::Label::new(egui::RichText::new(text).color(color)).wrap());
    });
}

/// Storage that cannot be read, what runs, and what the inventory could not see. `true` if the user
/// wants to check again.
fn problems(ui: &mut Ui, loaded: &Loaded, scanning: bool) -> bool {
    // A provider that is not there is not an error; the empty list says so.
    let home = loaded.home().map(|root| &root.state);
    if matches!(home, Some(RootState::Missing(_))) {
        return false;
    }
    let mut errors = Vec::new();
    for root in &loaded.data.roots {
        match &root.state {
            RootState::Unreadable(path) => {
                errors.push(format!("Cannot read {}", path_text(path)));
            }
            RootState::Unknown(reason) => errors.push(format!("Unknown storage: {reason}")),
            _ => {}
        }
    }
    let notes = &loaded.data.notes;
    let running = running_texts(loaded.data.provider, &loaded.data.running);
    if errors.is_empty() && notes.is_empty() && running.is_empty() {
        return false;
    }
    // One short line of each kind. "?" has all of them in full.
    let first = |texts: &[String]| match texts {
        [] => None,
        [text] => Some(text.clone()),
        [text, rest @ ..] => Some(format!("{text} (and {} more)", rest.len())),
    };
    let notes: Vec<String> = notes.iter().map(|note| format!("Note: {note}")).collect();
    let short = [
        (theme::INTERRUPTED, first(&errors)),
        (
            theme::WAITING,
            (!running.is_empty()).then(|| {
                match loaded.data.provider {
                    // Any of these programs blocks every session.
                    Provider::Claude => {
                        "Claude is or may be running, so nothing can be deleted. Close it."
                    }
                    Provider::Codex => "Sessions that are or may be open are blocked",
                }
                .into()
            }),
        ),
        (theme::WAITING, first(&notes)),
    ];
    let kinds = short.iter().filter(|(_, text)| text.is_some()).count();
    let mut again = false;
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            // `Sides` would put them next to each other.
            ui.vertical(|ui| {
                // One line is as high as the buttons beside it.
                if kinds > 1 {
                    ui.spacing_mut().interact_size.y = 18.0;
                }
                for (color, text) in short {
                    let Some(text) = text else { continue };
                    ui.horizontal(|ui| {
                        widgets::icon(ui, icons::ALERT, theme::BODY, color);
                        let text = egui::RichText::new(text).color(color);
                        ui.add(egui::Label::new(text).truncate());
                    });
                }
            });
        },
        |ui| {
            widgets::help(ui, "About these warnings", |ui| {
                for error in &errors {
                    problem(ui, theme::INTERRUPTED, error);
                }
                if !running.is_empty() {
                    let running = running.join(". Also, ");
                    let text = format!("Sessions that are or may be open are blocked: {running}.");
                    problem(ui, theme::WAITING, &text);
                }
                for note in &notes {
                    problem(ui, theme::WAITING, note);
                }
            });
            if !running.is_empty() {
                ui.add_enabled_ui(!scanning, |ui| {
                    let icon = Some(icons::REFRESH);
                    again = widgets::ghost_button(ui, icon, "Check again").clicked();
                });
            }
        },
    );
    again
}

fn filters(ui: &mut Ui, loaded: &Loaded, filter: &mut Filter) {
    let projects = &loaded.data.projects;
    let chosen = filter.project.as_ref().map(|(_, name)| name.clone());
    let response = egui::ComboBox::from_id_salt("project-filter")
        .width(112.0)
        .truncate()
        .selected_text(chosen.unwrap_or("All projects".into()))
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut filter.project, None, "All projects");
            for project in projects {
                let path = project.path.as_deref();
                let label = path.map_or("Unknown project".into(), path_text);
                let value = Some((project_key(project), project_name(project)));
                ui.selectable_value(&mut filter.project, value, label);
            }
        })
        .response;
    name_combo(&response, "Project filter");
    const MOVED: &str = "A moved or renamed folder also counts as missing.";
    let mut response = egui::ComboBox::from_id_salt("status-filter")
        .width(115.0)
        // The default cuts off the last choices.
        .height(f32::INFINITY)
        .selected_text(
            Status::CHOICES
                .iter()
                .find(|(s, _)| *s == filter.status)
                .map_or("", |(_, label)| label),
        )
        .show_ui(ui, |ui| {
            for (status, label) in Status::CHOICES {
                if status == Status::NoSessions && loaded.data.provider == Provider::Codex {
                    continue;
                }
                let choice = ui.selectable_value(&mut filter.status, status, label);
                if status == Status::FolderMissing {
                    choice.on_hover_text(MOVED);
                }
            }
        })
        .response;
    if filter.status == Status::FolderMissing {
        response = response.on_hover_text(MOVED);
    }
    name_combo(&response, "Status filter");
    let response = egui::ComboBox::from_id_salt("size-filter")
        .width(105.0)
        .selected_text(
            SIZE_CHOICES
                .iter()
                .find(|(s, _)| *s == filter.min_size)
                .map_or("", |(_, label)| label),
        )
        .show_ui(ui, |ui| {
            for (size, label) in SIZE_CHOICES {
                ui.selectable_value(&mut filter.min_size, size, label);
            }
        })
        .response;
    name_combo(&response, "Size filter");
}

fn age_combo(ui: &mut Ui, min_age: &mut u64) {
    let chosen = AGE_CHOICES.iter().find(|(days, _)| days == min_age);
    let response = egui::ComboBox::from_id_salt("age-filter")
        .width(112.0)
        .selected_text(chosen.map_or("", |(_, label)| label))
        .show_ui(ui, |ui| {
            for (days, label) in AGE_CHOICES {
                ui.selectable_value(min_age, days, label);
            }
        })
        .response;
    name_combo(&response, "Age filter");
}

fn sort_combo(ui: &mut Ui, sort: &mut Sort) {
    let chosen = Sort::CHOICES.iter().find(|(s, _)| s == sort);
    let response = egui::ComboBox::from_id_salt("sort")
        .width(130.0)
        .selected_text(format!("Sort: {}", chosen.map_or("", |(_, label)| label)))
        .show_ui(ui, |ui| {
            for (choice, label) in Sort::CHOICES {
                ui.selectable_value(sort, choice, label);
            }
        })
        .response;
    name_combo(&response, "Sort");
}

fn name_combo(response: &egui::Response, label: &str) {
    response.widget_info(|| WidgetInfo::labeled(Role::ComboBox, true, label));
}
fn empty(ui: &mut Ui, loaded: &Loaded, filter: &Filter) {
    let filtered = filter.is_on();
    let provider = name(loaded.data.provider);
    let (title, detail) = match loaded.home().map(|root| &root.state) {
        Some(RootState::Missing(path)) => (
            format!("No {provider} data found"),
            Some(format!("There is no folder at {}", path_text(path))),
        ),
        Some(RootState::Ready(_)) if filter.status == Status::NoSessions => {
            match loaded.data.entries {
                Ok(_) => (
                    "No project without sessions matches the filters".into(),
                    None,
                ),
                Err(reason) => (
                    "Projects without sessions cannot be listed".into(),
                    Some(format!("The reason: {reason}.")),
                ),
            }
        }
        Some(RootState::Ready(_)) if filtered => ("No session matches the filters".into(), None),
        Some(RootState::Ready(_)) => (format!("No {provider} sessions found"), None),
        _ => (
            format!("{provider} storage cannot be read"),
            Some("Check the folder and its permissions, then press Refresh.".into()),
        ),
    };
    widgets::empty_state(ui, icons::INBOX, &title, detail.as_deref());
}

#[cfg(all(test, windows))]
#[path = "action_tests.rs"]
pub mod action_tests;
#[cfg(test)]
#[path = "screen_tests.rs"]
mod tests;
