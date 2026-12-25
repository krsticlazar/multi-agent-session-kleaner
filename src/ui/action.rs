//! An archive or a deletion: its plan, the user's confirmation, its progress and its results.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{Receiver, TryRecvError, channel},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use eframe::egui::{
    self, Color32, FontId, Id, Key, Rect, RichText, Sense, Ui, UiBuilder, ViewportCommand, pos2,
    vec2,
};

use super::{
    fonts, icons,
    screen::{World, name, problem},
    theme,
    view::{count_text, date_text, kept_text, path_text, session_name, size_text},
    widgets,
};
use crate::{
    execute::{self, Access, ItemResult, Status, TIMEOUT},
    inventory::{self, Cache, key},
    model::{Provider, Session},
    plan::{
        self, Acknowledgement, Contents, Method, Operation, Plan, PlannedSession, Role, check_paths,
    },
};

/// From here on, a deletion needs an extra acknowledgement.
const LARGE_COUNT: usize = 20;
const LARGE_SIZE: u64 = 1 << 30;
/// Of what the modal shows, without its margins. It fits in the smallest window.
const WIDTH: f32 = 560.0;
/// Seconds before a new plan can be confirmed. The button can appear where the main screen's
/// "Delete" was, and a double click there must not confirm.
const CONFIRM_DELAY: f64 = 0.5;

const TAKES_TIME: &str =
    "Each item is checked before and after it changes, so a large batch can take minutes.";

/// What the user asked for.
#[derive(Clone)]
pub enum Request {
    Archive(Vec<String>),
    Unarchive(Vec<String>),
    Delete(Vec<String>),
    /// Every session of the project, without its memory.
    DeleteProject(PathBuf),
    Purge(PathBuf),
}

impl Request {
    fn deletes(&self) -> bool {
        !matches!(self, Self::Archive(_) | Self::Unarchive(_))
    }
}

/// A plan with what is needed to show it.
struct Preview {
    plan: Plan,
    names: HashMap<String, String>,
    /// The last activity of each session, if it is known.
    active: HashMap<String, SystemTime>,
    /// How many sessions and subagents each project has, by its `project`.
    totals: HashMap<String, usize>,
    program: String,
}

impl Preview {
    fn label(&self, id: &str) -> String {
        match self.names.get(id) {
            Some(name) => format!("{name} ({id})"),
            None => id.to_owned(),
        }
    }

    /// What an operation is about, as `ItemResult::item` names it.
    fn item(operation: &Operation) -> &str {
        match &operation.method {
            Method::Purge { command, .. } => &command[2],
            _ => &operation.sessions[0].id,
        }
    }

    /// The name of the only item, or how many there are.
    fn short_label(&self, items: &[&str]) -> String {
        match items {
            [item] => self.names.get(*item).map_or(*item, String::as_str).into(),
            _ => count_text(items.len(), "session"),
        }
    }

    fn sessions(&self) -> impl Iterator<Item = &PlannedSession> {
        self.plan.operations.iter().flat_map(|o| &o.sessions)
    }

    fn counts(&self) -> (usize, usize) {
        counts(self.sessions())
    }
}

/// The number of sessions with their side chats, and of subagents.
fn counts<'a>(sessions: impl Iterator<Item = &'a PlannedSession>) -> (usize, usize) {
    let (subagents, sessions): (Vec<_>, Vec<_>) =
        sessions.partition(|session| session.role == Role::Subagent);
    (sessions.len(), subagents.len())
}

/// The same for every spelling of the project of a session; empty if it is unknown.
fn project(path: Option<&Path>) -> String {
    path.map(key).unwrap_or_default()
}

/// Something that the user must accept, each on its own.
struct Accept {
    /// `None` for a large deletion, which only this window asks about.
    what: Option<Acknowledgement>,
    text: String,
    accepted: bool,
}

enum Step {
    Progress(Vec<ItemResult>),
    Finished(Vec<ItemResult>),
}

enum Stage {
    Planning(Receiver<(Cache, Preview)>),
    Confirm(Preview, Vec<Accept>),
    Running {
        preview: Preview,
        steps: Receiver<Step>,
        results: Vec<ItemResult>,
        stop: Arc<AtomicBool>,
        started: Instant,
        /// How long the rest will take, once enough items are done to say it.
        left: Option<String>,
    },
    Done {
        results: Vec<ItemResult>,
        /// The lines of the header, the title first.
        header: Vec<String>,
        /// Everything that is shown, for the clipboard.
        copy: String,
    },
    /// The planning thread ended without a plan.
    Broken,
}

/// How the user leaves an action.
pub enum Exit {
    Back,
    /// The same request again, with a new plan.
    Again(Request),
}

pub enum Event {
    Planned(Cache),
    /// The storage has changed.
    Finished,
}

pub struct Action {
    world: Arc<World>,
    provider: Provider,
    request: Request,
    stage: Stage,
    /// What must be seen without opening the details, each in one line.
    short: Lines,
    /// The details, which are closed at first.
    lines: Lines,
    pub(super) open: bool,
    /// The height of what is below the part that scrolls.
    pinned: f32,
    /// What planning has read, for the run.
    cache: Cache,
    /// The user closed the window during the run.
    closing: bool,
    /// Why the confirmed plan did not start.
    refused: Option<String>,
    /// The user wants a new plan instead of one that can do nothing.
    again: bool,
    /// When the plan arrived, and from when it can be confirmed, in egui's time.
    planned: f64,
    confirm_from: Option<f64>,
}

impl Action {
    pub fn plan(
        world: &Arc<World>,
        provider: Provider,
        request: Request,
        mut cache: Cache,
        ctx: &egui::Context,
    ) -> Self {
        let (sender, receiver) = channel();
        let action = Self {
            world: world.clone(),
            provider,
            request: request.clone(),
            stage: Stage::Planning(receiver),
            short: Lines::default(),
            lines: Lines::default(),
            open: false,
            pinned: 0.0,
            cache: Cache::default(),
            closing: false,
            refused: None,
            again: false,
            planned: 0.0,
            confirm_from: None,
        };
        forget_focus(ctx);
        let (world, ctx) = (world.clone(), ctx.clone());
        thread::spawn(move || {
            let preview = prepare(&world, provider, &request, &mut cache);
            let _ = sender.send((cache, preview));
            ctx.request_repaint();
        });
        action
    }

    /// Takes what the thread has done, and keeps the window open while something runs.
    pub fn tick(&mut self, ctx: &egui::Context) -> Option<Event> {
        let event = self.receive(ctx);
        if ctx.input(|input| input.viewport().close_requested())
            && let Stage::Running { stop, .. } = &self.stage
        {
            stop.store(true, Relaxed);
            self.closing = true;
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
        event
    }

    fn receive(&mut self, ctx: &egui::Context) -> Option<Event> {
        match &mut self.stage {
            Stage::Planning(receiver) => match receiver.try_recv() {
                Ok((cache, preview)) => {
                    forget_focus(ctx);
                    self.lines = Lines::new(describe(&self.request, &preview));
                    let unchecked = "Purge deletes these memory files: ";
                    let mut lines = self.lines.lines.iter();
                    self.lines.unread = lines.position(|line| line.text.contains(unchecked));
                    // If nothing can be done, the reasons are all there is to show.
                    self.open = preview.plan.operations.is_empty();
                    self.short = Lines::new(if self.open {
                        Vec::new()
                    } else {
                        left_out_short(&preview).collect()
                    });
                    let accepts = accepts(&self.request, &preview);
                    self.stage = Stage::Confirm(preview, accepts);
                    self.planned = ctx.input(|input| input.time);
                    self.cache = cache.clone();
                    Some(Event::Planned(cache))
                }
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    self.stage = Stage::Broken;
                    None
                }
            },
            Stage::Running {
                preview,
                steps,
                results,
                started,
                left,
                ..
            } => {
                let mut finished = false;
                loop {
                    match steps.try_recv() {
                        Ok(Step::Progress(now)) => {
                            *results = now;
                            let all = preview.plan.operations.len();
                            *left = time_left(started.elapsed(), results.len(), all);
                            self.short = Lines::new(problems(preview, results));
                            self.lines = Lines::new(progress(preview, results));
                        }
                        Ok(Step::Finished(all)) => {
                            *results = all;
                            finished = true;
                            break;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            // The thread died, so nothing is certain about the rest.
                            let rest = &preview.plan.operations[results.len()..];
                            results.extend(
                                rest.iter().map(|operation| ItemResult {
                                    item: Preview::item(operation).to_owned(),
                                    status: Status::Unknown,
                                    reason:
                                        "MASKL stopped unexpectedly before this item was checked"
                                            .into(),
                                    leftovers: Vec::new(),
                                    before: None,
                                    after: None,
                                }),
                            );
                            finished = true;
                            break;
                        }
                    }
                }
                if !finished {
                    return None;
                }
                forget_focus(ctx);
                self.open = false;
                let mut short = problems(preview, results);
                if !lists_blocked(preview, results) {
                    short.extend(left_out_short(preview));
                }
                self.short = Lines::new(short);
                self.lines = Lines::new(outcome(&self.request, preview, results));
                let results = std::mem::take(results);
                // What went wrong stays on the screen, also if the user wanted to leave.
                let expected = |r: &ItemResult| is_clean(r) || r.status == Status::Skipped;
                if self.closing && results.iter().all(expected) {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                let confirmed = question(&self.request, preview);
                let header =
                    result_header(self.provider, &self.request, &confirmed, preview, &results);
                let lines = self.lines.lines.iter().map(|line| match line.style {
                    Style::Text => format!("  {}", line.text),
                    _ => line.text.clone(),
                });
                let copy: Vec<_> = header.iter().cloned().chain(lines).collect();
                self.stage = Stage::Done {
                    results,
                    header,
                    copy: copy.join("\n"),
                };
                Some(Event::Finished)
            }
            _ => None,
        }
    }

    /// Runs the plan that is on the screen, if everything was accepted.
    fn run(&mut self, ctx: &egui::Context) {
        let Stage::Confirm(preview, accepts) = &self.stage else {
            return;
        };
        if !accepts.iter().all(|accept| accept.accepted) {
            return;
        }
        let accepted: Vec<_> = accepts.iter().filter_map(|accept| accept.what).collect();
        let Some(plan) = preview.plan.confirm(&accepted) else {
            return;
        };
        // An update closes the windows of this exe, so it must not run at the same time.
        let lock = match (self.world.lock)() {
            Ok(lock) => lock,
            Err(reason) => {
                self.refused = Some(reason);
                return;
            }
        };
        let (sender, steps) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (world, provider) = (self.world.clone(), self.provider);
        let (thread_stop, thread_ctx) = (stop.clone(), ctx.clone());
        let cache = std::mem::take(&mut self.cache);
        thread::spawn(move || {
            let _lock = lock;
            let access = Access {
                env: &*world.env,
                processes: &world.processes,
                find: &|| (world.find)(provider, &world.folder),
                folder: &world.folder,
                timeout: TIMEOUT,
                proceed: &|results| {
                    let _ = sender.send(Step::Progress(results.to_vec()));
                    thread_ctx.request_repaint();
                    !thread_stop.load(Relaxed)
                },
            };
            let results = execute::execute(plan, &access, cache);
            let _ = sender.send(Step::Finished(results));
            thread_ctx.request_repaint();
        });
        forget_focus(ctx);
        self.open = false;
        self.short = Lines::default();
        self.lines = Lines::new(progress(preview, &[]));
        let Stage::Confirm(preview, _) = std::mem::replace(&mut self.stage, Stage::Broken) else {
            unreachable!();
        };
        self.stage = Stage::Running {
            preview,
            steps,
            results: Vec::new(),
            stop,
            started: Instant::now(),
            left: None,
        };
    }

    /// Fills the window until the user leaves. `selected` is how many sessions of the list are
    /// selected, if the list is up to date.
    pub fn show(&mut self, ui: &mut Ui, selected: Option<usize>) -> Option<Exit> {
        // Each stage has its own IDs, so that a key press meant for one never reaches the next.
        let stage = match &self.stage {
            Stage::Planning(_) | Stage::Broken => "action-planning",
            Stage::Confirm(..) => "action-confirm",
            Stage::Running { .. } => "action-running",
            Stage::Done { .. } => "action-done",
        };
        let (mut leave, mut run) = (false, false);
        let window = ui.ctx().content_rect().size();
        let modal = egui::Modal::new(Id::unique(stage))
            // There is nothing behind it to dim.
            .backdrop_color(Color32::TRANSPARENT)
            .frame(egui::Frame::popup(ui.style()).inner_margin(0));
        modal.show(ui.ctx(), |ui| {
            ui.set_width(WIDTH.min(window.x - 4.0 * theme::S4) + 2.0 * theme::S4);
            ui.spacing_mut().item_spacing.y = 0.0;
            let part = |top, bottom| {
                egui::Frame::new().inner_margin(egui::Margin {
                    left: theme::M4,
                    right: theme::M4,
                    top,
                    bottom,
                })
            };
            // The title, the question and the buttons always stay in the window. The rest scrolls.
            let start = ui.min_rect().top();
            part(theme::M3, theme::M2).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = theme::S1;
                self.head(ui);
            });
            let head = ui.min_rect().bottom() - start;
            let room = (window.y - 2.0 * theme::S4 - self.pinned).max(0.0);
            part(0, 0).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = theme::S2;
                egui::ScrollArea::vertical()
                    .id_salt(stage)
                    .auto_shrink([false, true])
                    // Otherwise it does not grow with its content.
                    .min_scrolled_height(room)
                    .max_height(room)
                    .show(ui, |ui| {
                        widgets::scroll_keys(ui);
                        // Room for the scroll bar.
                        ui.set_max_width(ui.available_width() - theme::S3);
                        self.content(ui, selected);
                    });
            });
            let top = ui.min_rect().bottom();
            ui.add_space(theme::S2);
            let foot = part(theme::M2, theme::M3).fill(theme::BACKDROP_TOP);
            foot.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = theme::S2;
                (leave, run) = self.buttons(ui);
            });
            let pinned = head + ui.min_rect().bottom() - top;
            if self.pinned != pinned {
                self.pinned = pinned;
                ui.ctx().request_repaint();
            }
        });
        if run {
            self.run(ui.ctx());
        }
        let running = matches!(self.stage, Stage::Running { .. });
        if self.again {
            return Some(Exit::Again(self.request.clone()));
        }
        let mut escape = ui.input(|input| input.key_pressed(Key::Escape));
        // The first one only closes the details, if they can be closed.
        if escape && self.open && !self.nothing_to_do() {
            self.open = false;
            escape = false;
        }
        (!running && (leave || escape)).then_some(Exit::Back)
    }

    fn nothing_to_do(&self) -> bool {
        matches!(&self.stage, Stage::Confirm(preview, _) if preview.plan.operations.is_empty())
    }

    /// The title, and the question of a confirmation.
    fn head(&self, ui: &mut Ui) {
        let (icon, color) = match self.request {
            Request::Purge(_) => (icons::ALERT, theme::DANGER),
            _ if self.request.deletes() => (icons::TRASH, theme::DANGER),
            _ => (icons::INBOX, theme::ACCENT),
        };
        // Red is only for the confirmation.
        let quiet = theme::TEXT_SECONDARY;
        let mut sure = None;
        let (icon, color, text) = match &self.stage {
            Stage::Planning(_) => (icon, quiet, "Making the plan".into()),
            Stage::Broken => (icons::ALERT, theme::INTERRUPTED, "There is no plan".into()),
            Stage::Confirm(preview, _) if preview.plan.operations.is_empty() => {
                let done = match self.request {
                    Request::Archive(_) => "archived",
                    Request::Unarchive(_) => "unarchived",
                    Request::Purge(_) => "purged",
                    _ => "deleted",
                };
                let text = format!("Nothing can be {done}");
                (icons::ALERT, theme::WAITING, text)
            }
            Stage::Confirm(preview, _) => {
                sure = Some(if self.request.deletes() {
                    "Are you sure? This cannot be undone."
                } else {
                    "Nothing is deleted."
                });
                (icon, color, question(&self.request, preview))
            }
            Stage::Running {
                preview, results, ..
            } => {
                let all = preview.plan.operations.len();
                let at = results.len().min(all - 1);
                let text = format!("Working on item {} of {all}", at + 1);
                (icon, quiet, text)
            }
            Stage::Done {
                results, header, ..
            } => {
                debug_assert_eq!(header[0] == ALL_DONE, results.iter().all(is_clean));
                let (icon, color) = match header[0].as_str() {
                    ALL_DONE => (icons::CHECK, theme::RUNNING),
                    NOTHING_DONE => (icons::X, theme::FAILED),
                    _ => (icons::ALERT, theme::WAITING),
                };
                (icon, color, header[0].clone())
            }
        };
        ui.horizontal(|ui| {
            widgets::icon(ui, icon, theme::DISPLAY, color);
            let text = RichText::new(text).font(fonts::semibold(theme::DISPLAY));
            ui.add(egui::Label::new(text.color(theme::TEXT_PRIMARY)).wrap());
        });
        if let Some(sure) = sure {
            ui.label(large(sure));
        }
    }

    /// What is between the title and the buttons.
    fn content(&mut self, ui: &mut Ui, selected: Option<usize>) {
        // What the details are called, if they can be closed.
        let mut toggle = Some("Details");
        let mut warnings = 0;
        match &self.stage {
            Stage::Planning(_) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading the sessions again. Nothing changes yet.");
                });
                return;
            }
            Stage::Broken => {
                widgets::wrapped(
                    ui,
                    "Planning stopped unexpectedly. Nothing was changed. Go back and try again.",
                );
                return;
            }
            Stage::Confirm(preview, _) if preview.plan.operations.is_empty() => {
                widgets::wrapped(ui, &summary(&self.request, preview));
                toggle = None;
            }
            Stage::Confirm(preview, _) => {
                egui::Frame::new()
                    .fill(theme::BACKDROP_TOP)
                    .corner_radius(theme::R_MD)
                    .inner_margin(theme::S2)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        widgets::wrapped(ui, &summary(&self.request, preview));
                    });
                toggle = Some("What will happen?");
                warnings = preview.plan.warnings.len() + preview.plan.notes.len();
            }
            Stage::Running {
                preview,
                results,
                stop,
                left,
                ..
            } => {
                let operations = &preview.plan.operations;
                let at = results.len().min(operations.len() - 1);
                // The list's "Working" line can be scrolled out of view.
                let item = preview.label(Preview::item(&operations[at]));
                ui.add(egui::Label::new(super::view::one_line(&item)).truncate());
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(if self.closing {
                        "The window closes after the current item."
                    } else if stop.load(Relaxed) {
                        "Stopping after the current item."
                    } else {
                        left.as_deref().unwrap_or(TAKES_TIME)
                    });
                });
                let done = results.len() as f32 / operations.len() as f32;
                let bar = egui::ProgressBar::new(done).fill(theme::ACCENT);
                let bar = ui.add(bar.desired_height(6.0));
                ui.ctx()
                    .accesskit_node_builder(bar.id, |node| node.set_label("Progress"));
            }
            Stage::Done { header, .. } => {
                for text in &header[2..] {
                    ui.add(egui::Label::new(large(text)).wrap());
                }
                let confirmed = RichText::new(&header[1]).color(theme::TEXT_SECONDARY);
                ui.add(egui::Label::new(confirmed).wrap());
                if let Some(selected @ 1..) = selected {
                    let are = if selected == 1 { "is" } else { "are" };
                    let sessions = count_text(selected, "session");
                    ui.label(format!("{sessions} {are} still selected."));
                }
            }
        }
        self.short.show(ui);
        if let Some(text) = toggle {
            let icon = if self.open {
                icons::CHEVRON_DOWN
            } else {
                icons::CHEVRON_RIGHT
            };
            let button = ui.horizontal(|ui| {
                let button = widgets::button(ui, Some(icon), text);
                if warnings > 0 {
                    widgets::icon(ui, icons::ALERT, theme::BODY, theme::WAITING);
                    let text = RichText::new(count_text(warnings, "warning"));
                    ui.label(text.color(theme::WAITING));
                }
                button
            });
            let button = button.inner;
            if button.clicked() {
                self.open = !self.open;
                if self.open {
                    // In a low window the details would open out of view.
                    button.scroll_to_me(Some(egui::Align::TOP));
                }
            }
            ui.ctx()
                .accesskit_node_builder(button.id, |node| node.set_expanded(self.open));
        }
        if self.open {
            self.lines.show(ui);
        }
    }

    /// Whether the user leaves, and whether the plan is confirmed.
    fn buttons(&mut self, ui: &mut Ui) -> (bool, bool) {
        let question = match &self.stage {
            Stage::Confirm(preview, _) => question(&self.request, preview),
            _ => String::new(),
        };
        match &mut self.stage {
            Stage::Planning(_) => (cancel(ui), false),
            Stage::Broken => (
                widgets::large_button(ui, None, "Back", "Back").clicked(),
                false,
            ),
            Stage::Confirm(preview, _) if preview.plan.operations.is_empty() => {
                let back = ui.horizontal(|ui| {
                    let back = widgets::large_button(ui, None, "Back", "Back").clicked();
                    let (icon, again) = (Some(icons::REFRESH), "Check again");
                    self.again = widgets::large_button(ui, icon, again, again).clicked();
                    back
                });
                (back.inner, false)
            }
            Stage::Done { copy, .. } => {
                let back = ui.horizontal(|ui| {
                    let text = "Back to sessions";
                    let back = widgets::large_button(ui, None, text, text).clicked();
                    widgets::copy_button(ui, "copy-results", "Copy results", copy);
                    back
                });
                (back.inner, false)
            }
            Stage::Running { stop, .. } => {
                ui.add_enabled_ui(!stop.load(Relaxed), |ui| {
                    let text = "Stop after this item";
                    if widgets::large_button(ui, None, text, text).clicked() {
                        stop.store(true, Relaxed);
                    }
                });
                (false, false)
            }
            Stage::Confirm(preview, accepts) => {
                // Close together, so that "What will happen?" is in view in the smallest window.
                let spacing = ui.spacing_mut();
                spacing.interact_size.y = 24.0;
                spacing.item_spacing.y = 2.0;
                if self.request.deletes() {
                    memory(ui, &self.request, preview);
                }
                if let Some(reason) = &self.refused {
                    problem(ui, theme::WAITING, reason);
                }
                for accept in accepts.iter_mut() {
                    let memory = accept.what == Some(Acknowledgement::MemoryUnchecked);
                    let unread = memory && self.lines.unread.is_some();
                    let mut text = accept.text.clone();
                    if unread {
                        text.push_str(" (Read \"What will happen?\" first.)");
                    }
                    ui.add_enabled_ui(!unread, |ui| {
                        widgets::checkbox(ui, &mut accept.accepted, &text);
                    });
                }
                ui.add_space(theme::S1);
                let now = ui.input(|input| input.time);
                // Not from the first frame: it can be slow, and clicks during it arrive after it.
                if self.confirm_from.is_none() && now > self.planned {
                    self.confirm_from = Some(now + CONFIRM_DELAY);
                }
                let wait = self.confirm_from.map_or(CONFIRM_DELAY, |from| from - now);
                if self.confirm_from.is_none() {
                    ui.ctx().request_repaint();
                } else if wait > 0.0 {
                    let wait = Duration::from_secs_f64(wait);
                    ui.ctx().request_repaint_after(wait);
                }
                let ready = wait <= 0.0 && accepts.iter().all(|accept| accept.accepted);
                let deletes = self.request.deletes();
                egui::Sides::new().show(ui, cancel, |ui| {
                    ui.add_enabled_ui(ready, |ui| {
                        // The title has the whole question, which can be long.
                        let (icon, text) = match self.request {
                            Request::Archive(_) => (icons::INBOX, "Archive"),
                            Request::Unarchive(_) => (icons::INBOX, "Unarchive"),
                            Request::Purge(_) => (icons::ALERT, "Purge"),
                            _ => (icons::TRASH, "Permanently delete"),
                        };
                        if deletes {
                            widgets::large_danger_button(ui, Some(icon), text, &question)
                        } else {
                            widgets::large_primary_button(ui, Some(icon), text, &question)
                        }
                        .clicked()
                    })
                    .inner
                })
            }
        }
    }
}

fn cancel(ui: &mut Ui) -> bool {
    widgets::large_button(ui, None, "Cancel", "Cancel").clicked()
}

fn large(text: &str) -> RichText {
    RichText::new(text)
        .size(theme::LARGE)
        .color(theme::TEXT_PRIMARY)
}

/// The action in words, for the title, the button and the results.
fn question(request: &Request, preview: &Preview) -> String {
    let project = |path: &PathBuf| {
        let name = path.file_name().unwrap_or(path.as_os_str());
        super::view::one_line(&name.to_string_lossy())
    };
    // Not operations: a session and its side chat are one operation.
    let sessions = count_text(preview.counts().0, "session");
    match request {
        Request::Archive(_) => format!("Archive {sessions}"),
        Request::Unarchive(_) => format!("Unarchive {sessions}"),
        Request::Delete(_) => format!("Permanently delete {sessions}"),
        Request::DeleteProject(path) => {
            format!("Permanently delete {sessions} of {}", project(path))
        }
        Request::Purge(path) => format!("Purge Claude Code data of {}", project(path)),
    }
}

/// What the plan does to memory. Beside the buttons, so that it cannot be scrolled away.
fn memory(ui: &mut Ui, request: &Request, preview: &Preview) {
    let (icon, color) = match request {
        Request::Purge(_) => (icons::ALERT, theme::WAITING),
        _ => (icons::INBOX, theme::TEXT_PRIMARY),
    };
    let operations = preview.plan.operations.iter();
    let purges = matches!(request, Request::Purge(_));
    let short = |o: &'_ Operation| match purges {
        true => purged_memory(&o.memory).to_owned(),
        false => o.memory.clone(),
    };
    let mut texts: Vec<_> = operations.map(short).collect();
    // All sessions of a provider say the same.
    texts.dedup();
    for text in texts {
        ui.horizontal(|ui| {
            widgets::icon(ui, icon, theme::BODY, color);
            let text = RichText::new(text).font(fonts::semibold(theme::BODY));
            ui.add(egui::Label::new(text.color(color)).wrap());
        });
    }
}

/// The details have the rest. Only a clear "KEPT" may say that memory stays.
fn purged_memory(memory: &str) -> &'static str {
    if memory.starts_with("Project memory is KEPT") {
        "Also deletes prompts. Project memory is KEPT."
    } else {
        "Also deletes project memory and prompts."
    }
}

/// Without this, Enter could press a button that appears where the focus was.
fn forget_focus(ctx: &egui::Context) {
    ctx.memory_mut(|memory| {
        if let Some(id) = memory.focused() {
            memory.surrender_focus(id);
        }
    });
}

/// Reads the storage again and plans. It changes nothing.
fn prepare(world: &World, provider: Provider, request: &Request, cache: &mut Cache) -> Preview {
    let program = (world.find)(provider, &world.folder);
    let mut collect = || inventory::collect_one(&*world.env, provider, cache, world.processes);
    let request = match request {
        Request::Archive(ids) => plan::Request::Archive(ids),
        Request::Unarchive(ids) => plan::Request::Unarchive(ids),
        Request::Delete(ids) => plan::Request::Delete(ids),
        Request::DeleteProject(path) => plan::Request::DeleteProject(path),
        Request::Purge(project) => plan::Request::Purge {
            project,
            dry_run: match &program {
                Ok(program) => {
                    execute::dry_run(program, &collect(), project, &world.folder, TIMEOUT)
                }
                Err(error) => Err(format!("the program was not found: {error}")),
            },
        },
    };
    let data = collect();
    let version = program.as_ref().ok().and_then(|program| program.version);
    let plan = plan::plan(&data, version, &request, &check_paths);
    let sessions = || data.projects.iter().flat_map(|project| &project.sessions);
    let mut totals = HashMap::new();
    for session in sessions() {
        *totals.entry(project(session.cwd.as_deref())).or_default() += 1;
    }
    let active = |s: &Session| Some((s.id.clone(), s.last_activity()?));
    Preview {
        plan,
        names: sessions()
            .map(|s| (s.id.clone(), session_name(s)))
            .collect(),
        active: sessions().filter_map(active).collect(),
        totals,
        program: match program {
            Ok(program) => {
                let version = program.version.map(|version| version.to_string());
                let version = version.unwrap_or("with an unknown version".into());
                format!("{} {version}: {}", name(provider), path_text(&program.path))
            }
            Err(error) => format!("{} was not found: {error}", name(provider)),
        },
    }
}

fn accepts(request: &Request, preview: &Preview) -> Vec<Accept> {
    let plan = &preview.plan;
    if plan.operations.is_empty() {
        return Vec::new();
    }
    let mut accepts: Vec<_> = plan
        .acknowledgements
        .iter()
        .map(|&what| Accept {
            what: Some(what),
            text: match what {
                Acknowledgement::NewerVersion => format!(
                    "I accept a version of {} that MASKL was not tested with.",
                    name(plan.provider)
                ),
                Acknowledgement::ProjectPurge => {
                    "I accept that a purge removes more than sessions. See \"What will happen?\"."
                        .into()
                }
                Acknowledgement::MemoryUnchecked => {
                    "I accept that a Git worktree elsewhere may still use the deleted memory."
                        .into()
                }
            },
            accepted: false,
        })
        .collect();
    let (sessions, subagents) = preview.counts();
    let count = sessions + subagents;
    if request.deletes() && (count >= LARGE_COUNT || plan.reclaimed() >= LARGE_SIZE) {
        accepts.push(Accept {
            what: None,
            text: format!(
                "I accept this large deletion: {} with {}, {}.",
                count_text(sessions, "session"),
                count_text(subagents, "subagent"),
                size_text(plan.reclaimed())
            ),
            accepted: false,
        });
    }
    accepts
}

fn summary(request: &Request, preview: &Preview) -> String {
    let plan = &preview.plan;
    let provider = name(plan.provider);
    if plan.operations.is_empty() {
        return format!("{provider} · There is nothing to do. The reasons are below.");
    }
    let (sessions, subagents) = preview.counts();
    let mut parts = vec![provider.to_owned()];
    if sessions == 0 {
        parts.push("no sessions left".into());
    } else {
        let projects = preview.sessions().map(|s| project(s.project.as_deref()));
        let projects = projects.collect::<HashSet<_>>().len();
        parts.push(count_text(projects, "project"));
        parts.push(count_text(sessions, "session"));
    }
    if subagents > 0 {
        parts.push(count_text(subagents, "subagent"));
    }
    if request.deletes() {
        parts.push(format!("{} (estimated)", size_text(plan.reclaimed())));
    }
    if !plan.blocked.is_empty() {
        parts.push(format!("{} left out", plan.blocked.len()));
    }
    parts.join(" · ")
}

/// The blocked items with the same reasons, together.
fn blocked(preview: &Preview) -> Vec<(&[String], Vec<&str>)> {
    let mut groups: Vec<(&[String], Vec<&str>)> = Vec::new();
    for blocked in &preview.plan.blocked {
        let same = groups.iter_mut().find(|(r, _)| *r == blocked.reasons);
        match same {
            Some((_, items)) => items.push(&blocked.item),
            None => groups.push((&blocked.reasons, vec![&blocked.item])),
        }
    }
    groups
}

fn left_out(lines: &mut Vec<Line>, preview: &Preview) {
    if !preview.plan.blocked.is_empty() {
        lines.push(Line::heading("Left out, because it is blocked"));
    }
    for (reasons, items) in blocked(preview) {
        if let [item] = items.as_slice() {
            lines.push(Line::item(preview.label(item)));
            lines.extend(reasons.iter().map(Line::text));
        } else {
            let count = count_text(items.len(), "session");
            lines.push(Line::item(format!("{count} for the same reason")));
            lines.extend(reasons.iter().map(Line::text));
            let labels = items.iter().map(|item| preview.label(item));
            lines.extend(labels.map(|label| Line::text(format!("Session: {label}"))));
        }
    }
}

/// The results of a run have the blocked items as skipped ones, unless it died.
fn lists_blocked(preview: &Preview, results: &[ItemResult]) -> bool {
    results.len() > preview.plan.operations.len()
}

/// One line for each reason.
fn left_out_short(preview: &Preview) -> impl Iterator<Item = Line> {
    blocked(preview).into_iter().map(|(reasons, items)| {
        let what = preview.short_label(&items);
        let text = format!("Left out: {what} · {}", reasons.join("; "));
        Line::short(icons::ALERT, theme::WAITING, text)
    })
}

/// The whole plan. Nothing is shortened.
fn describe(request: &Request, preview: &Preview) -> Vec<Line> {
    let plan: &Contents = &preview.plan;
    let mut lines = Vec::new();
    let note = |text| Line::note(icons::INBOX, theme::TEXT_SECONDARY, text);
    match request {
        // Nothing will happen, so there is nothing to explain or to warn about.
        _ if plan.operations.is_empty() => {}
        Request::Archive(_) => lines.push(note(
            "Archiving is not deletion. The sessions stay on this computer, can be unarchived, and \
             usually use the same space.",
        )),
        Request::Unarchive(_) => lines.push(note(
            "The sessions move from Codex's archive back to its list. Nothing is deleted.",
        )),
        _ => {
            lines.push(Line::warning(
                "This cannot be undone, and MASKL makes no backup. Copy what you want to keep to \
                 another folder first.",
            ));
            lines.push(Line::text(
                "Only data on this computer is deleted, not copies on the provider's servers or in \
                 your backups. If the server copies should go too, cancel and use \"Delete on \
                 server\" first. Project folders and their code are not touched.",
            ));
        }
    }
    if plan.operations.len() > 1 {
        lines.push(Line::text(TAKES_TIME));
    }
    lines.extend(plan.warnings.iter().map(Line::warning));
    let unseen = plan.notes.iter();
    lines.extend(unseen.map(|note| Line::warning(format!("Not everything was read: {note}"))));

    projects(&mut lines, request, preview);
    left_out(&mut lines, preview);
    let section = |lines: &mut Vec<Line>, title: &str, of: fn(&Operation) -> Vec<String>| {
        // Many sessions say the same.
        let mut seen = HashSet::new();
        let texts = plan.operations.iter().flat_map(of);
        let texts: Vec<_> = texts.filter(|text| seen.insert(text.clone())).collect();
        if !texts.is_empty() {
            lines.push(Line::heading(title));
            lines.extend(texts.iter().map(Line::text));
        }
    };
    // Before the sessions, which can be many.
    // For a deletion, it is beside the buttons.
    if !request.deletes() {
        section(&mut lines, "Memory", |o| vec![o.memory.clone()]);
    }
    section(&mut lines, "Also changes", |o| o.shared_changes.clone());
    // The memory files of a project without sessions are listed below.
    if preview.sessions().next().is_some() {
        lines.push(Line::heading(match request {
            Request::Archive(_) => "Will be archived",
            Request::Unarchive(_) => "Will be unarchived",
            _ => "Will be deleted",
        }));
    }
    for session in preview.sessions() {
        let role = match session.role {
            Role::Session => "Session",
            Role::Subagent => "Subagent",
            Role::SideChat => "Side chat",
        };
        lines.push(Line::item(preview.label(&session.id)));
        let project = session.project.as_deref();
        lines.push(Line::text(format!(
            "{role} · {} · project {}",
            size_text(session.size),
            project.map_or("unknown".into(), path_text)
        )));
    }
    section(&mut lines, "Can stay behind", |o| o.leftovers.clone());
    section(&mut lines, "Is kept", |o| {
        o.kept.iter().map(kept_text).collect()
    });
    if !plan.operations.is_empty() {
        lines.push(Line::heading("Commands, files and folders"));
    }
    for operation in &plan.operations {
        lines.push(Line::item(preview.label(Preview::item(operation))));
        match &operation.method {
            Method::DeleteFiles => lines.push(Line::text(
                "MASKL deletes these files, then these folders once they are empty:",
            )),
            Method::Run(commands) => lines.extend(
                commands
                    .iter()
                    .map(|command| Line::text(format!("Command: {}", command.join(" ")))),
            ),
            Method::Purge { command, .. } => {
                lines.push(Line::text(format!("Command: {}", command.join(" "))));
            }
        }
        for planned in &operation.files {
            let size = size_text(planned.file.size);
            let path = path_text(&planned.file.path);
            lines.push(Line::text(format!("File: {path} ({size})")));
        }
        let folders = operation.folders.iter();
        lines.extend(folders.map(|f| Line::text(format!("Folder: {}", path_text(&f.path)))));
    }
    lines.push(Line::heading("Program"));
    lines.push(Line::text(&preview.program));
    lines
}

/// One line for each project, so that a session that was selected by mistake stands out.
fn projects(lines: &mut Vec<Line>, request: &Request, preview: &Preview) {
    let mut projects = BTreeMap::<String, Vec<&PlannedSession>>::new();
    for session in preview.sessions() {
        let key = project(session.project.as_deref());
        projects.entry(key).or_default().push(session);
    }
    if projects.is_empty() {
        return;
    }
    let size = |sessions: &[&PlannedSession]| sessions.iter().map(|s| s.size).sum::<u64>();
    let mut projects: Vec<_> = projects.into_iter().collect();
    projects.sort_by_key(|(_, sessions)| Reverse(size(sessions)));
    lines.push(Line::heading("Projects"));
    for (key, sessions) in projects {
        let path = sessions[0].project.as_deref();
        let (count, subagents) = counts(sessions.iter().copied());
        let mut parts = vec![
            path.map_or("Unknown project".into(), path_text),
            count_text(count, "session"),
        ];
        if subagents > 0 {
            parts.push(count_text(subagents, "subagent"));
        }
        let newest = sessions.iter().filter_map(|s| preview.active.get(&s.id));
        parts.push(size_text(size(&sessions)));
        parts.push(match newest.max() {
            Some(&time) => format!("newest activity {} UTC", date_text(Some(time))),
            None => "newest activity unknown".into(),
        });
        lines.push(Line::item(parts.join(" · ")));
        // Without a known project there is nothing to purge.
        if preview.plan.provider == Provider::Claude
            && matches!(request, Request::Delete(_) | Request::DeleteProject(_))
            && !key.is_empty()
            && preview.totals.get(&key) == Some(&sessions.len())
        {
            lines.push(Line::warning(
                "This keeps the project's memory, typed prompts and settings entry. To remove them \
                 too, go back and purge the project instead.",
            ));
        }
    }
}

fn progress(preview: &Preview, results: &[ItemResult]) -> Vec<Line> {
    let mut lines = Vec::new();
    for (at, operation) in preview.plan.operations.iter().enumerate() {
        let label = preview.label(Preview::item(operation));
        lines.push(match results.get(at) {
            Some(result) => result_line(result, &label),
            None if at == results.len() => {
                Line::note(icons::ACTIVITY, theme::ACCENT, format!("Working: {label}"))
            }
            None => Line::note(
                icons::CLOCK,
                theme::TEXT_SECONDARY,
                format!("Waiting: {label}"),
            ),
        });
    }
    lines
}

/// It ended as planned, and there is nothing to explain.
fn is_clean(result: &ItemResult) -> bool {
    use Status::{Archived, Deleted, Unarchived};
    matches!(result.status, Deleted | Archived | Unarchived) && result.reason.is_empty()
}

fn status_text(status: Status) -> &'static str {
    match status {
        Status::Deleted => "Deleted",
        Status::Archived => "Archived",
        Status::Unarchived => "Unarchived",
        Status::Skipped => "Skipped",
        Status::Partial => "Only partly done",
        Status::Failed => "Failed",
        Status::Unsupported => "Not supported",
        Status::Unknown => "Result unknown",
    }
}

fn look(result: &ItemResult) -> (&'static str, Color32) {
    match result.status {
        _ if is_clean(result) => (icons::CHECK, theme::RUNNING),
        Status::Skipped | Status::Unsupported => (icons::X, theme::TEXT_SECONDARY),
        Status::Failed => (icons::ALERT, theme::INTERRUPTED),
        // Also an unknown result, and something that is done, but not as planned.
        _ => (icons::ALERT, theme::WAITING),
    }
}

/// What did not end as planned: one line for each status and reason.
fn problems(preview: &Preview, results: &[ItemResult]) -> Vec<Line> {
    let mut groups: Vec<(&ItemResult, Vec<&str>)> = Vec::new();
    for result in results.iter().filter(|r| !is_clean(r)) {
        let same = |r: &ItemResult| (r.status, &r.reason) == (result.status, &result.reason);
        match groups.iter_mut().find(|(first, _)| same(first)) {
            Some((_, items)) => items.push(&result.item),
            None => groups.push((result, vec![&result.item])),
        }
    }
    groups.sort_by_key(|(r, _)| r.status == Status::Skipped);
    let line = |(result, items): (&ItemResult, Vec<&str>)| {
        let (icon, color) = look(result);
        let status = status_text(result.status);
        let mut text = format!("{status}: {}", preview.short_label(&items));
        if !result.reason.is_empty() {
            text.push_str(&format!(" · {}", result.reason));
        }
        Line::short(icon, color, text)
    };
    groups.into_iter().map(line).collect()
}

fn result_line(result: &ItemResult, label: &str) -> Line {
    let (icon, color) = look(result);
    Line::note(
        icon,
        color,
        format!("{}: {label}", status_text(result.status)),
    )
}

/// How many results there are of each kind.
fn totals(provider: Provider, results: &[ItemResult]) -> String {
    use Status::*;
    let mut parts = vec![name(provider).to_owned()];
    for status in [
        Deleted,
        Archived,
        Unarchived,
        Partial,
        Failed,
        Unknown,
        Unsupported,
        Skipped,
    ] {
        let count = results.iter().filter(|r| r.status == status).count();
        if count > 0 {
            parts.push(format!("{}: {count}", status_text(status)));
        }
    }
    parts.join(" · ")
}

/// How many sessions are done, and the space that this freed.
fn affected(request: &Request, preview: &Preview, results: &[ItemResult]) -> String {
    let (done, verb) = match request {
        Request::Archive(_) => (Status::Archived, "archived"),
        Request::Unarchive(_) => (Status::Unarchived, "unarchived"),
        _ => (Status::Deleted, "deleted"),
    };
    let operations = preview.plan.operations.iter().zip(results);
    let operations = operations.filter(|(_, result)| result.status == done);
    let (sessions, _) = counts(operations.flat_map(|(operation, _)| &operation.sessions));
    let mut parts = Vec::new();
    if sessions > 0 {
        parts.push(format!("{} {verb}", count_text(sessions, "session")));
    }
    if request.deletes() {
        let freed = results.iter().filter_map(ItemResult::reclaimed).sum();
        parts.push(format!("{} freed (measured)", size_text(freed)));
        let missing = |r: &&ItemResult| r.status != Status::Skipped && r.reclaimed().is_none();
        let missing = results.iter().filter(missing).count();
        if missing > 0 {
            parts.push(format!("not measured for {}", count_text(missing, "item")));
        }
    }
    parts.join(" · ")
}

/// From the average of the items that are done. The first ones say too little.
fn time_left(elapsed: Duration, done: usize, all: usize) -> Option<String> {
    if done < 3 || done >= all {
        return None;
    }
    let left = elapsed.as_secs_f64() / done as f64 * (all - done) as f64;
    let minutes = (left / 60.0).ceil().max(1.0) as usize;
    Some(format!("About {} left.", count_text(minutes, "minute")))
}

const ALL_DONE: &str = "Everything was done";
const NOTHING_DONE: &str = "Nothing was done";

/// The title, what was confirmed, and the numbers.
fn result_header(
    provider: Provider,
    request: &Request,
    confirmed: &str,
    preview: &Preview,
    results: &[ItemResult],
) -> Vec<String> {
    let nothing = |r: &ItemResult| {
        use Status::{Failed, Skipped, Unsupported};
        matches!(r.status, Failed | Skipped | Unsupported)
    };
    let clean = results.iter().all(is_clean);
    let title = if clean {
        ALL_DONE
    } else if results.iter().all(nothing) {
        NOTHING_DONE
    } else {
        "Not everything was done"
    };
    let mut lines = vec![title.into(), format!("You confirmed: {confirmed}")];
    lines.push(affected(request, preview, results));
    if !clean {
        lines.push(totals(provider, results));
    }
    lines.retain(|line| !line.is_empty());
    lines
}

/// Every result with its reason and what was found afterwards.
fn outcome(request: &Request, preview: &Preview, results: &[ItemResult]) -> Vec<Line> {
    let mut lines = Vec::new();
    let removed = |r: &ItemResult| matches!(r.status, Status::Deleted | Status::Partial);
    if request.deletes() && results.iter().any(removed) {
        lines.push(Line::text(
            "Only data on this computer was deleted, not server copies.",
        ));
    }
    // What needs attention comes first; `results` itself stays in the order of the operations.
    let mut ordered: Vec<_> = results.iter().collect();
    ordered.sort_by_key(|r| (is_clean(r), r.status == Status::Skipped));
    for result in ordered {
        lines.push(result_line(result, &preview.label(&result.item)));
        if !result.reason.is_empty() {
            lines.push(Line::text(&result.reason));
        }
        if request.deletes()
            && result.status != Status::Skipped
            && let Some(freed) = result.reclaimed()
        {
            lines.push(Line::text(format!("Freed: {}", size_text(freed))));
        }
        let found = result.leftovers.iter();
        lines.extend(found.map(|line| Line::text(format!("Left: {line}"))));
    }
    let mut seen = HashSet::new();
    let operations = preview.plan.operations.iter().zip(results);
    let done = operations.filter(|(_, result)| result.status != Status::Skipped);
    let unchecked: Vec<_> = done
        .flat_map(|(operation, _)| &operation.leftovers)
        .filter(|line| seen.insert(*line))
        .collect();
    if !unchecked.is_empty() {
        lines.push(Line::heading("Can stay behind, was not checked"));
        lines.extend(unchecked.into_iter().map(Line::text));
    }
    if !lists_blocked(preview, results) {
        left_out(&mut lines, preview);
    }
    lines
}

enum Style {
    Heading,
    Item,
    Text,
    Note(&'static str, Color32),
    /// A note cut off after one line. The details have all of it.
    Short(&'static str, Color32),
}

struct Line {
    style: Style,
    text: String,
}

impl Line {
    fn new(style: Style, text: impl AsRef<str>) -> Self {
        // Names, paths and messages come from other programs.
        let text = text.as_ref().replace(char::is_control, "\u{fffd}");
        Self { style, text }
    }

    fn heading(text: impl AsRef<str>) -> Self {
        Self::new(Style::Heading, text)
    }

    fn item(text: impl AsRef<str>) -> Self {
        Self::new(Style::Item, text)
    }

    fn text(text: impl AsRef<str>) -> Self {
        Self::new(Style::Text, text)
    }

    fn note(icon: &'static str, color: Color32, text: impl AsRef<str>) -> Self {
        Self::new(Style::Note(icon, color), text)
    }

    fn short(icon: &'static str, color: Color32, text: impl AsRef<str>) -> Self {
        Self::new(Style::Short(icon, color), text)
    }

    fn warning(text: impl AsRef<str>) -> Self {
        Self::note(icons::ALERT, theme::WAITING, text)
    }

    /// Font, color, space at the left and space above.
    fn look(&self) -> (FontId, Color32, f32, f32) {
        let body = FontId::proportional(theme::BODY);
        match self.style {
            Style::Heading => (
                fonts::semibold(theme::HEADING),
                theme::TEXT_SECONDARY,
                0.0,
                theme::S4,
            ),
            Style::Item => (body, theme::TEXT_PRIMARY, 0.0, theme::S2),
            Style::Text => (body, theme::TEXT_SECONDARY, 20.0, 2.0),
            Style::Note(_, color) => (body, color, 20.0, theme::S2),
            Style::Short(_, color) => (body, color, 20.0, theme::S1),
        }
    }
}

/// Wrapped lines of which only the visible ones are drawn.
#[derive(Default)]
struct Lines {
    lines: Vec<Line>,
    /// Where each line ends, for this width.
    ends: Vec<f32>,
    width: f32,
    /// A line whose end was not in view yet, although the user has to accept what it says.
    unread: Option<usize>,
}

impl Lines {
    fn new(lines: Vec<Line>) -> Self {
        Self {
            lines,
            ..Self::default()
        }
    }

    // shortcut: a new width measures every line in one frame; measure in steps if a plan with tens
    // of thousands of files makes resizing slow.
    fn measure(&mut self, ui: &Ui, width: f32) {
        self.width = width;
        let mut end = 0.0;
        let ends = self.lines.iter().map(|line| {
            let (font, color, left, above) = line.look();
            let text = line.text.clone();
            let width = match line.style {
                Style::Short(..) => f32::INFINITY,
                _ => width - left,
            };
            let galley = ui.painter().layout(text, font, color, width);
            end += above + galley.size().y;
            end
        });
        self.ends = ends.collect();
    }

    /// Inside a scroll area.
    fn show(&mut self, ui: &mut Ui) {
        if self.lines.is_empty() {
            return;
        }
        let width = ui.available_width();
        let known = self.width == width && self.ends.len() == self.lines.len();
        if !known {
            self.measure(ui, width);
            // The modal takes its size after the first frame, so only the next one counts.
            ui.ctx().request_repaint();
        }
        let height = self.ends.last().copied().unwrap_or_default();
        let (all, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        let clip = ui.clip_rect().translate(-all.min.to_vec2());
        let visible = clip.y_range();
        if let Some(at) = self.unread
            && known
            && ui.is_visible()
            // The last line can be read a little before all of it is in view.
            && visible.contains(self.ends[at] - theme::S1)
        {
            self.unread = None;
            ui.ctx().request_repaint();
        }
        let first = self.ends.partition_point(|end| *end < visible.min);
        for (at, line) in self.lines.iter().enumerate().skip(first) {
            let start = at.checked_sub(1).map_or(0.0, |before| self.ends[before]);
            if start > visible.max {
                break;
            }
            let (font, color, left, above) = line.look();
            let rect = Rect::from_min_max(
                pos2(all.left() + left, all.top() + start + above),
                pos2(all.right(), all.top() + self.ends[at]),
            );
            if let Style::Note(icon, color) | Style::Short(icon, color) = line.style {
                ui.painter().text(
                    rect.min - vec2(left, -1.0),
                    egui::Align2::LEFT_TOP,
                    icon,
                    fonts::icon(theme::BODY),
                    color,
                );
            }
            ui.scope_builder(UiBuilder::new().max_rect(rect).id_salt(at), |ui| {
                let label = egui::Label::new(RichText::new(&line.text).font(font).color(color));
                ui.add(match line.style {
                    Style::Short(..) => label.truncate(),
                    _ => label.wrap(),
                });
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clear_text_says_that_a_purge_keeps_memory() {
        let kept = "Also deletes prompts. Project memory is KEPT.";
        assert_eq!(purged_memory("Project memory is KEPT. If this"), kept);
        for text in ["Project memory is DELETED. It is in", "Something new", ""] {
            assert!(!purged_memory(text).contains("KEPT"), "{text}");
        }
    }

    #[test]
    fn the_time_left_follows_the_average() {
        let left = |secs, done, all| time_left(Duration::from_secs(secs), done, all);
        assert_eq!(left(60, 2, 9), None);
        assert_eq!(left(90, 3, 13).as_deref(), Some("About 5 minutes left."));
        assert_eq!(left(90, 3, 3), None);
    }
}
