//! The Information and "Delete on server" pages. Both show parts of the README, which is embedded,
//! so there is no second text that could differ from it. Information also shows the third-party
//! notices, because an update replaces only the exe.

use std::collections::HashSet;

use eframe::egui::{self, FontId, RichText, Ui, vec2};

use super::{fonts, icons, screen::problem, theme, widgets};

const README: &str = include_str!("../../README.md");
const NOTICES: &str = include_str!("../../THIRD-PARTY-NOTICES.txt");
const SERVER: &str = "Delete on server";
/// Longer lines are hard to read.
const TEXT_WIDTH: f32 = 620.0;

#[derive(Debug, PartialEq)]
enum Span {
    Text(String),
    Code(String),
    Link { text: String, url: String },
}

#[derive(Debug, PartialEq)]
enum Block {
    Heading(String),
    /// The first cell of a table row. The others follow as items.
    Row(String),
    Text(Vec<Span>),
    Item(Vec<Span>),
    Quote(String),
    /// A step to tick off.
    Check(String),
    /// A link alone on its line: the button that opens the provider's page.
    Open {
        text: String,
        url: String,
    },
}

struct Section {
    title: String,
    blocks: Vec<Block>,
}

/// Reads the Markdown that the README uses, one section for each `##`.
// shortcut: a paragraph or an item must be one line, and there is no bold text or code block; add
// them when the README needs them.
fn parse(text: &str) -> Vec<Section> {
    let mut sections = vec![Section {
        title: "About MASKL".into(),
        blocks: Vec::new(),
    }];
    let mut header: Option<Vec<&str>> = None;
    for line in text.lines() {
        if let Some(title) = line.strip_prefix("## ") {
            sections.push(Section {
                title: title.into(),
                blocks: Vec::new(),
            });
            continue;
        }
        let blocks = &mut sections.last_mut().expect("the first section").blocks;
        if let Some(row) = line.strip_prefix("| ") {
            let cells: Vec<_> = row
                .trim_end_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            match &header {
                None => header = Some(cells),
                Some(_) if cells[0].starts_with("---") => {}
                // A table does not fit in a narrow window.
                Some(header) => {
                    blocks.push(Block::Row(cells[0].into()));
                    let named = header.iter().zip(&cells).skip(1);
                    blocks.extend(
                        named.map(|(name, cell)| Block::Item(spans(&format!("{name}: {cell}")))),
                    );
                }
            }
            continue;
        }
        header = None;
        if let Some(title) = line.strip_prefix("### ") {
            blocks.push(Block::Heading(title.into()));
        } else if let Some(step) = line.strip_prefix("- [ ] ") {
            blocks.push(Block::Check(step.into()));
        } else if let Some(item) = line.strip_prefix("- ") {
            blocks.push(Block::Item(spans(item)));
        } else if let Some(quote) = line.strip_prefix("> ") {
            blocks.push(Block::Quote(quote.into()));
        } else if !line.is_empty() && !line.starts_with("# ") {
            let mut spans = spans(line);
            blocks.push(match spans.as_mut_slice() {
                [Span::Link { text, url }] => Block::Open {
                    text: std::mem::take(text),
                    url: std::mem::take(url),
                },
                _ => Block::Text(spans),
            });
        }
    }
    sections
}

/// The notices as they are, not read as Markdown.
fn notices() -> Section {
    let text = NOTICES.replace("\r\n", "\n");
    let paragraphs = text.split("\n\n");
    Section {
        title: "Third-party notices".into(),
        blocks: paragraphs
            .map(|text| Block::Text(vec![Span::Text(text.trim_end().into())]))
            .collect(),
    }
}

fn spans(mut text: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    while let Some(at) = text.find(['`', '[']) {
        let (before, rest) = text.split_at(at);
        let found = if let Some(rest) = rest.strip_prefix('`') {
            rest.split_once('`')
                .map(|(code, rest)| (Span::Code(code.into()), rest))
        } else {
            rest[1..].split_once("](").and_then(|(label, rest)| {
                let (url, rest) = rest.split_once(')')?;
                let (text, url) = (label.into(), url.into());
                Some((Span::Link { text, url }, rest))
            })
        };
        let Some((span, rest)) = found else { break };
        if !before.is_empty() {
            spans.push(Span::Text(before.into()));
        }
        spans.push(span);
        text = rest;
    }
    if !text.is_empty() {
        spans.push(Span::Text(text.into()));
    }
    spans
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Information,
    Server,
}

pub struct Help {
    sections: Vec<Section>,
    /// Shown instead of the main screen.
    page: Option<Page>,
    /// The section that the Information page shows.
    section: usize,
    /// Whether "Delete on server" shows Claude Code.
    claude: bool,
    /// The steps that are ticked off, by their text.
    ticked: HashSet<String>,
    /// A link that the browser did not open.
    failed: Option<String>,
}

impl Help {
    pub fn new() -> Self {
        let mut sections = parse(README);
        sections.push(notices());
        Self {
            sections,
            page: None,
            section: 0,
            claude: false,
            ticked: HashSet::new(),
            failed: None,
        }
    }

    pub fn open_information(&mut self) {
        self.page = Some(Page::Information);
    }

    pub fn open_server(&mut self, claude: bool) {
        self.page = Some(Page::Server);
        self.claude = claude;
    }

    /// Fills the window if a page is open, else `false`. `open` gets a link that the user clicked.
    // Not a second window of the system: eframe shows only the first one to screen readers.
    pub fn show(&mut self, ui: &mut Ui, frame: egui::Frame, open: &dyn Fn(&str) -> bool) -> bool {
        let Some(page) = self.page else { return false };
        // Escape first closes what "?" opened.
        let mut leave = !egui::Popup::is_any_open(ui.ctx())
            && ui.input(|input| input.key_pressed(egui::Key::Escape));
        let mut clicked = None;
        let blocks: Vec<&Block> = match page {
            Page::Information => self.sections[self.section].blocks.iter().collect(),
            Page::Server => server_blocks(&self.sections, self.claude),
        };
        // On "Delete on server", the explanations are behind "?".
        let (blocks, more): (Vec<&Block>, Vec<&Block>) = blocks
            .into_iter()
            .partition(|block| page == Page::Information || is_step(block));
        let bar = frame.fill(theme::GLASS);
        egui::Panel::top("help-top").frame(bar).show(ui, |ui| {
            egui::Sides::new().shrink_left().show(
                ui,
                |ui| match page {
                    Page::Information => {
                        let title = RichText::new("Information");
                        ui.label(title.font(fonts::semibold(theme::TITLE)));
                    }
                    Page::Server => {
                        let title = RichText::new(SERVER);
                        ui.label(title.font(fonts::semibold(theme::TITLE)));
                        for (claude, name) in [(false, "Codex"), (true, "Claude Code")] {
                            let tab = ui.selectable_value(&mut self.claude, claude, name);
                            if self.claude == claude {
                                widgets::chosen_bar(ui.painter(), tab.rect, true);
                            }
                        }
                    }
                },
                |ui| {
                    if page == Page::Server {
                        widgets::help(ui, "About deleting on the server", |ui| {
                            for block in &more {
                                clicked = clicked.or(show_block(ui, block, &mut self.ticked));
                            }
                        });
                    }
                    leave |= widgets::button(ui, None, "Back to sessions").clicked();
                },
            );
        });
        if page == Page::Information {
            egui::Panel::left("help-sections")
                .frame(frame.fill(theme::BACKDROP_TOP))
                .exact_size(210.0)
                .resizable(false)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = theme::S2;
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for (at, section) in self.sections.iter().enumerate() {
                            let item = ui.selectable_value(&mut self.section, at, &section.title);
                            if self.section == at {
                                widgets::chosen_bar(ui.painter(), item.rect, false);
                            }
                        }
                    });
                });
        }
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            if let Some(url) = &self.failed {
                let text = format!("The browser did not open. The address is {url}");
                problem(ui, theme::INTERRUPTED, &text);
            }
            let area = egui::ScrollArea::vertical()
                .id_salt((page == Page::Server, self.section, self.claude))
                .auto_shrink(false);
            area.show(ui, |ui| {
                widgets::scroll_keys(ui);
                ui.set_max_width(TEXT_WIDTH.min(ui.available_width() - theme::S3));
                ui.spacing_mut().item_spacing.y = theme::S3;
                // Else the first line of a paragraph is as high as a button.
                ui.spacing_mut().interact_size.y = 18.0;
                if page == Page::Information {
                    let title = RichText::new(&self.sections[self.section].title);
                    ui.label(title.font(fonts::semibold(theme::TITLE)));
                }
                // Only the first sentence; "?" has the rest.
                if let Some(Block::Text(spans)) = more.first()
                    && let Some(Span::Text(text)) = spans.first()
                {
                    let first = text.split_inclusive(". ").next().unwrap_or(text);
                    ui.label(first.trim_end());
                }
                for block in blocks {
                    clicked = clicked.or(show_block(ui, block, &mut self.ticked));
                }
            });
        });
        if let Some(url) = clicked {
            self.failed = (!open(url)).then(|| url.to_owned());
        }
        if leave {
            self.page = None;
            self.failed = None;
            ui.ctx().request_repaint();
        }
        true
    }
}

/// The introduction of the README's section and the part for one provider.
fn server_blocks(sections: &[Section], claude: bool) -> Vec<&Block> {
    let wanted = if claude { "Anthropic:" } else { "OpenAI:" };
    let mut shown = true;
    let section = sections.iter().filter(|section| section.title == SERVER);
    section
        .flat_map(|section| &section.blocks)
        .filter(|block| {
            if let Block::Heading(title) = block {
                shown = title.starts_with(wanted);
            }
            shown
        })
        .collect()
}

/// What the user does, not what explains it.
fn is_step(block: &Block) -> bool {
    matches!(
        block,
        Block::Heading(_) | Block::Open { .. } | Block::Check(_)
    )
}

/// The address of a link that was clicked.
fn show_block<'a>(ui: &mut Ui, block: &'a Block, ticked: &mut HashSet<String>) -> Option<&'a str> {
    match block {
        Block::Heading(text) => widgets::section_heading(ui, text),
        Block::Row(text) => {
            ui.label(RichText::new(text).font(fonts::semibold(theme::BODY)));
        }
        Block::Text(spans) => return show_spans(ui, spans),
        Block::Item(spans) => {
            return ui
                .horizontal_top(|ui| {
                    ui.label("•");
                    show_spans(ui, spans)
                })
                .inner;
        }
        Block::Quote(text) => {
            ui.indent(text, |ui| {
                ui.add(egui::Label::new(RichText::new(text).color(theme::TEXT_SECONDARY)).wrap());
            });
        }
        Block::Open { text, url } => {
            let button = widgets::large_primary_button(ui, Some(icons::EXTERNAL_LINK), text, text);
            if button.on_hover_text(url).clicked() {
                return Some(url);
            }
        }
        Block::Check(text) => {
            let mut done = ticked.contains(text);
            let step = egui::Frame::new().fill(theme::BACKDROP_TOP);
            step.inner_margin(theme::M2).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if widgets::checkbox(ui, &mut done, text).changed() && !ticked.remove(text) {
                    ticked.insert(text.clone());
                }
            });
        }
    }
    None
}

fn show_spans<'a>(ui: &mut Ui, spans: &'a [Span]) -> Option<&'a str> {
    let mut clicked = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(0.0, theme::S1);
        for span in spans {
            match span {
                Span::Text(text) => {
                    ui.label(text);
                }
                Span::Code(text) => {
                    ui.label(
                        RichText::new(text)
                            .font(FontId::monospace(theme::MONO))
                            .code(),
                    );
                }
                Span::Link { text, url } => {
                    if ui
                        .link(RichText::new(text).underline())
                        .on_hover_text(url)
                        .clicked()
                    {
                        clicked = Some(url.as_str());
                    }
                }
            }
        }
    });
    clicked
}

/// Opens a web page in the user's browser. Windows gets the address itself, not a command line, and
/// anything but `https` is refused, so that this can never start a program.
#[cfg(windows)]
pub fn open_in_browser(url: &str) -> bool {
    use std::ptr::null;
    use windows_sys::{
        Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        w,
    };
    if !url.starts_with("https://") {
        return false;
    }
    let wide: Vec<u16> = url.encode_utf16().chain([0]).collect();
    // SAFETY: both strings end with a zero and live until the call returns.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            w!("open"),
            wide.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    // Up to 32 is an error.
    result as isize > 32
}

#[cfg(not(windows))]
pub fn open_in_browser(_: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(blocks: &[&Block]) -> String {
        format!("{blocks:?}")
    }

    #[test]
    fn the_readme_has_every_required_section_in_a_form_the_app_can_show() {
        let sections = parse(README);
        let of = |title: &str| {
            let section = sections.iter().find(|section| section.title == title);
            let section = section.unwrap_or_else(|| panic!("no section {title:?}"));
            assert!(!section.blocks.is_empty(), "{title} is empty");
            section
        };
        for title in [
            "About MASKL",
            "What MASKL deletes",
            "Actions",
            "Codex",
            "Claude Code",
            SERVER,
            "Tested versions",
            "Limits",
            "Privacy and network use",
            "Updates",
        ] {
            of(title);
        }
        for (title, parts) in [
            (
                "Codex",
                &[
                    "Where the data is",
                    "What a delete removes",
                    "Subagents and side chats",
                    "Project memory",
                    "What stays",
                    "What is blocked",
                    "Official documentation",
                ][..],
            ),
            (
                "Claude Code",
                &[
                    "Where the data is",
                    "What deleting a session removes",
                    "What a purge removes",
                    "Subagents",
                    "Project memory",
                    "What stays after deleting a session",
                    "What stays after a purge",
                    "What is blocked",
                    "Official documentation",
                ],
            ),
        ] {
            for part in parts {
                let heading = Block::Heading((*part).into());
                assert!(of(title).blocks.contains(&heading), "{title}: no {part:?}");
            }
        }
        let actions = of("Actions").blocks.iter();
        assert_eq!(
            actions.filter(|b| matches!(b, Block::Row(_))).count(),
            5,
            "one row for each action"
        );

        // Markdown that `parse` does not know would show its signs.
        assert!(!README.contains("**") && !README.contains("```"));
        let lines: Vec<_> = README.lines().collect();
        for pair in lines.windows(2) {
            let plain = |line: &str| line.starts_with(char::is_alphanumeric);
            assert!(!plain(pair[1]) || pair[0].is_empty(), "{:?}", pair[1]);
        }
        let blocks = sections.iter().flat_map(|section| &section.blocks);
        for block in blocks {
            if let Block::Text(spans) | Block::Item(spans) = block {
                for span in spans {
                    match span {
                        Span::Text(text) => assert!(!text.contains(['`', '[', ']']), "{text}"),
                        Span::Link { url, .. } => assert!(url.starts_with("https://"), "{url}"),
                        Span::Code(_) => {}
                    }
                }
            }
        }
    }

    #[test]
    fn every_dependency_and_font_has_a_license_text() {
        let named: HashSet<_> = NOTICES
            .lines()
            .filter_map(|line| line.strip_prefix("Applies to: "))
            .flat_map(|names| names.split(", "))
            .collect();
        // Cargo.lock does not say which packages are only for tests or other systems.
        let tree = std::process::Command::new(env!("CARGO"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["tree", "--locked", "--offline", "--edges", "normal"])
            .args(["--target", "x86_64-pc-windows-msvc", "--prefix", "none"])
            .output()
            .unwrap();
        assert!(tree.status.success(), "{tree:?}");
        let tree = String::from_utf8(tree.stdout).unwrap();
        let crates = tree.lines().filter_map(|line| line.split(' ').next());
        let mut used: Vec<String> = crates.map(Into::into).collect();
        assert!(used.len() > 100, "{used:?}");
        let fonts = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/fonts");
        for file in std::fs::read_dir(fonts).unwrap() {
            let name = file.unwrap().file_name().into_string().unwrap();
            if name.ends_with(".ttf") {
                used.push(name);
            }
        }
        for name in used {
            assert!(
                name == "maskl" || named.contains(name.as_str()),
                "add the license of {name} to THIRD-PARTY-NOTICES.txt"
            );
        }
    }

    #[test]
    fn the_readme_names_the_tested_versions() {
        use crate::plan::{TESTED_CLAUDE, TESTED_CODEX};
        for (name, [oldest, newest]) in [("Codex", TESTED_CODEX), ("Claude Code", TESTED_CLAUDE)] {
            let row = format!("| {name} | {oldest} | {newest} |");
            assert!(README.contains(&row), "{row}");
        }
    }

    #[test]
    fn delete_on_server_has_one_provider_one_button_and_no_command() {
        let sections = parse(README);
        for (claude, own, other, page) in [
            (
                false,
                "help.openai.com",
                "claude.ai",
                "https://chatgpt.com/settings/archived-chats",
            ),
            (
                true,
                "code.claude.com",
                "openai.com",
                "https://claude.ai/settings/data-privacy-controls",
            ),
        ] {
            let blocks = server_blocks(&sections, claude);
            let shown = text(&blocks);
            assert!(shown.contains(own) && !shown.contains(other), "{shown}");
            assert!(shown.contains("first") && shown.contains("Not confirmed"));
            assert!(!shown.contains("Code(\""), "{shown}");
            let steps = blocks.iter().filter(|b| matches!(b, Block::Check(_)));
            assert!((3..=4).contains(&steps.count()), "short steps");
            let buttons = blocks.iter().filter_map(|block| match block {
                Block::Open { url, .. } => Some(url.as_str()),
                _ => None,
            });
            assert_eq!(buttons.collect::<Vec<_>>(), [page]);
            // That button reaches further than one session.
            let scope = ["all your Claude Code sessions", "Remote Control sessions"];
            assert!(!claude || scope.iter().all(|text| shown.contains(text)));
        }
    }

    #[test]
    fn only_https_reaches_windows() {
        for url in ["", "calc.exe", "file:///C:/Windows", "http://example.com"] {
            assert!(!open_in_browser(url), "{url}");
        }
    }
}
