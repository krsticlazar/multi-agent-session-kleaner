//! The notice of a new version and its dialog. Network and disk work stays in `crate::update`, on
//! two short-lived threads.

use std::{
    sync::mpsc::{Receiver, TryRecvError, channel},
    thread,
};

use eframe::egui::{self, ProgressBar, RichText, Spinner, Ui, ViewportCommand};

use super::{fonts, icons, theme, view::size_text, widgets};
use crate::update::{self, Progress, Release};

const NOTICE: &str = "MASKL downloads the new version from GitHub and checks its signature. Then it \
closes its open windows and starts again. It does not start an update while a window archives or \
deletes.";
enum Msg {
    Progress(Progress),
    Done(Result<(), String>),
}

#[derive(Default)]
enum Stage {
    #[default]
    Ask,
    Installing(Progress),
    Failed(String),
}

#[derive(Default)]
pub struct Updater {
    check: Option<Receiver<Option<Release>>>,
    release: Option<Release>,
    open: bool,
    stage: Stage,
    install: Option<Receiver<Msg>>,
}

impl Updater {
    /// Looks for a new version once.
    pub fn check(&mut self, ctx: &egui::Context) {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let _ = tx.send(update::check());
            ctx.request_repaint();
        });
        self.check = Some(rx);
    }

    /// Takes what the threads sent. Closes the window once the new version runs.
    pub fn tick(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.check {
            match rx.try_recv() {
                Ok(release) => {
                    self.release = release;
                    self.check = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.check = None,
            }
        }
        while let Some(rx) = &self.install {
            match rx.try_recv() {
                Ok(Msg::Progress(progress)) => self.stage = Stage::Installing(progress),
                Ok(Msg::Done(Ok(()))) => {
                    self.install = None;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                Ok(Msg::Done(Err(error))) => {
                    self.install = None;
                    self.stage = Stage::Failed(error);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.install = None;
                    self.stage = Stage::Failed("The update stopped unexpectedly.".to_owned());
                }
            }
        }
        // Without this process, nothing puts the old version back if the new one does not start.
        let replacing = matches!(
            self.stage,
            Stage::Installing(Progress::PreparingRestart | Progress::Updating)
        );
        if replacing
            && self.install.is_some()
            && ctx.input(|input| input.viewport().close_requested())
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
    }

    /// Nothing until a new version is known.
    pub fn indicator(&mut self, ui: &mut Ui) {
        if self.release.is_some()
            && widgets::ghost_button(ui, Some(icons::UPDATE), "Update available").clicked()
        {
            self.open = true;
        }
    }

    /// `open` gets a link that the user clicked.
    pub fn dialog(&mut self, ctx: &egui::Context, open: &dyn Fn(&str) -> bool) {
        let Some(release) = self.release.as_ref().filter(|_| self.open) else {
            return;
        };
        let (mut start, mut close) = (false, false);
        let frame = egui::Frame::popup(&ctx.global_style()).inner_margin(theme::M4);
        let modal = egui::Modal::new(egui::Id::unique("update")).frame(frame);
        let modal = modal.show(ctx, |ui| {
            ui.set_width(440.0);
            match &self.stage {
                Stage::Ask => {
                    title(ui, icons::UPDATE, theme::ACCENT, "Update available");
                    for (label, value) in [
                        ("This version", update::CURRENT.to_owned()),
                        ("New version", release.version.to_string()),
                        ("Download size", size_text(release.asset_size)),
                    ] {
                        widgets::property_row(ui, label, |ui| {
                            ui.label(value);
                        });
                    }
                    ui.label(RichText::new(NOTICE).color(theme::TEXT_SECONDARY));
                    ui.add_space(theme::S2);
                    egui::Sides::new().show(
                        ui,
                        |ui| {
                            let icon = Some(icons::EXTERNAL_LINK);
                            let notes = widgets::button(ui, icon, "View release notes");
                            if notes.on_hover_text(&release.page_url).clicked() {
                                open(&release.page_url);
                            }
                        },
                        |ui| {
                            start = widgets::primary_button(ui, None, "Update & restart").clicked();
                            close = widgets::button(ui, None, "Later").clicked();
                        },
                    );
                }
                Stage::Installing(progress) => {
                    title(ui, icons::UPDATE, theme::ACCENT, "Updating MASKL");
                    show_progress(ui, *progress);
                }
                Stage::Failed(error) => {
                    title(ui, icons::ALERT, theme::FAILED, "The update failed");
                    ui.label(error);
                    ui.add_space(theme::S2);
                    close = widgets::button(ui, None, "Close").clicked();
                }
            }
        });
        if matches!(self.stage, Stage::Installing(_)) {
            return;
        }
        if start {
            self.start(ctx, release.clone());
        } else if close || modal.should_close() {
            self.open = false;
            self.stage = Stage::Ask;
        }
    }

    fn start(&mut self, ctx: &egui::Context, release: Release) {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        self.stage = Stage::Installing(Progress::Downloading {
            done: 0,
            total: release.asset_size,
        });
        self.install = Some(rx);
        thread::spawn(move || {
            let progress = |progress| {
                let _ = tx.send(Msg::Progress(progress));
                ctx.request_repaint();
            };
            let result = update::install(&release, &progress);
            let _ = tx.send(Msg::Done(result));
            ctx.request_repaint();
        });
    }
}

fn title(ui: &mut Ui, icon: &str, color: egui::Color32, text: &str) {
    ui.horizontal(|ui| {
        widgets::icon(ui, icon, theme::TITLE, color);
        ui.label(RichText::new(text).font(fonts::semibold(theme::TITLE)));
    });
    ui.add_space(theme::S2);
}

fn show_progress(ui: &mut Ui, progress: Progress) {
    let text = match progress {
        Progress::Downloading { done, total } => {
            ui.label(format!(
                "Downloading: {} of {}",
                size_text(done),
                size_text(total)
            ));
            let bar = ProgressBar::new(done as f32 / total as f32).fill(theme::ACCENT);
            let bar = ui.add(bar.desired_height(6.0));
            ui.ctx()
                .accesskit_node_builder(bar.id, |node| node.set_label("Progress"));
            return;
        }
        Progress::Verifying => "Checking the download",
        Progress::PreparingRestart => "Closing the other MASKL windows",
        Progress::Updating => "Starting the new version",
    };
    ui.horizontal(|ui| {
        ui.add(Spinner::new().size(theme::TITLE));
        ui.label(text);
    });
}

#[cfg(test)]
mod tests {
    use eframe::egui::{Key, ViewportEvent, ViewportId, vec2};
    use egui_kittest::{Harness, kittest::Queryable};

    use super::*;

    fn dialog<'a>(stage: Stage) -> Harness<'a, Updater> {
        let release = Release {
            version: update::Version::parse("9.8.7").unwrap(),
            page_url: "https://example.com/notes".into(),
            asset_name: String::new(),
            asset_url: String::new(),
            asset_size: 9_000_000,
            asset_digest: None,
            sums_url: String::new(),
            signature_url: String::new(),
        };
        let updater = Updater {
            release: Some(release),
            stage,
            ..Updater::default()
        };
        let mut harness = Harness::builder()
            .with_size(vec2(680.0, 400.0))
            .with_context_setup(theme::apply)
            .build_ui_state(
                |ui, updater: &mut Updater| {
                    updater.tick(ui.ctx());
                    updater.indicator(ui);
                    updater.dialog(ui.ctx(), &|url| url == "https://example.com/notes");
                },
                updater,
            );
        harness.get_by_label("Update available").click();
        harness.run_steps(5);
        harness
    }

    #[test]
    fn the_dialog_asks_first_and_can_be_left() {
        let mut harness = dialog(Stage::Ask);
        for text in ["9.8.7", update::CURRENT, "8.6 MB", "Update & restart"] {
            harness.get_by_label(text);
        }
        harness.get_by_label("Later").click();
        harness.run();
        assert!(harness.query_by_label("Later").is_none());
        assert!(harness.state().install.is_none());

        let error = "The update signature is not valid";
        let mut harness = dialog(Stage::Failed(error.into()));
        harness.get_by_label(error);
        harness.key_press(Key::Escape);
        harness.run();
        assert!(harness.query_by_label(error).is_none());
        // The next time it asks again.
        harness.get_by_label("Update available").click();
        harness.run();
        harness.get_by_label("Update & restart");
    }

    #[test]
    fn the_window_stays_open_only_while_the_exe_is_replaced() {
        let total = 9_000_000;
        for (progress, stays) in [
            (Progress::Downloading { done: 0, total }, false),
            (Progress::Verifying, false),
            (Progress::PreparingRestart, true),
            (Progress::Updating, true),
        ] {
            let mut harness = dialog(Stage::Installing(progress));
            let (_sender, receiver) = channel();
            harness.state_mut().install = Some(receiver);
            harness.key_press(Key::Escape);
            harness.run_steps(3);
            harness.get_by_label("Updating MASKL");
            let viewports = &mut harness.input_mut().viewports;
            let root = viewports.entry(ViewportId::ROOT).or_default();
            root.events.push(ViewportEvent::Close);
            harness.step();
            let output = &harness.output().viewport_output[&ViewportId::ROOT];
            let cancelled = output.commands.contains(&ViewportCommand::CancelClose);
            assert_eq!(cancelled, stays, "{progress:?}");
        }
    }
}
