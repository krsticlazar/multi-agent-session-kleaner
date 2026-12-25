//! Design tokens and the egui style.

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Margin, Shadow, Stroke, TextStyle, Visuals,
    style::Selection,
};

use super::{fonts, motion};

/// White at alpha `n`, premultiplied (what `Color32::from_white_alpha` returns, but const).
const fn wa(n: u8) -> Color32 {
    Color32::from_rgba_premultiplied(n, n, n, n)
}

const fn rgb(hex: u32) -> Color32 {
    let [_, r, g, b] = hex.to_be_bytes();
    Color32::from_rgb(r, g, b)
}

#[derive(Clone, Copy)]
struct Palette {
    canvas: Color32,
    backdrop_top: Color32,
    glass: Color32,
    glass_stroke: Color32,
    control: Color32,
    control_hover: Color32,
    control_active: Color32,
    control_stroke: Color32,
    control_stroke_hover: Color32,
    row_hover: Color32,
    raised: Color32,
    text_primary: Color32,
    text_secondary: Color32,
    text_tertiary: Color32,
    accent: Color32,
    accent_soft: Color32,
    on_accent: Color32,
    danger: Color32,
    running: Color32,
    waiting: Color32,
    failed: Color32,
    interrupted: Color32,
    unknown: Color32,
}

/// Hairlines and steel blue.
const LEDGER: Palette = Palette {
    canvas: rgb(0x151515),
    backdrop_top: rgb(0x151515),
    glass: wa(6),
    glass_stroke: wa(26),
    control: wa(10),
    control_hover: wa(22),
    control_active: wa(34),
    control_stroke: wa(52),
    control_stroke_hover: wa(96),
    row_hover: wa(10),
    raised: rgb(0x1D1D1D),
    text_primary: rgb(0xF0F0F0),
    text_secondary: rgb(0xAEAEAE),
    text_tertiary: rgb(0x909090),
    accent: rgb(0x6B99BC),
    accent_soft: Color32::from_rgba_premultiplied(13, 19, 24, 32),
    on_accent: rgb(0x151515),
    danger: rgb(0xC8323A),
    running: rgb(0x7CC492),
    waiting: rgb(0xDDB95E),
    failed: rgb(0xF08C55),
    interrupted: rgb(0xF08C55),
    unknown: rgb(0xAEAEAE),
};

/// Grey surfaces in steps and off-white.
const PANELS: Palette = Palette {
    canvas: rgb(0x111111),
    backdrop_top: rgb(0x1A1A1A),
    glass: rgb(0x212121),
    glass_stroke: rgb(0x212121),
    control: rgb(0x3E3E3E),
    control_hover: rgb(0x4C4C4C),
    control_active: rgb(0x5A5A5A),
    control_stroke: rgb(0x3E3E3E),
    control_stroke_hover: rgb(0x4C4C4C),
    row_hover: rgb(0x2C2C2C),
    raised: rgb(0x262626),
    text_primary: rgb(0xF4F4F4),
    text_secondary: rgb(0xC4C4C4),
    text_tertiary: rgb(0x8F8F8F),
    accent: rgb(0xDEDDD8),
    accent_soft: rgb(0x3A3A38),
    on_accent: rgb(0x111111),
    danger: rgb(0xCF3530),
    running: rgb(0x6CC98B),
    waiting: rgb(0xE6BE4F),
    failed: rgb(0xF28B46),
    interrupted: rgb(0xF28B46),
    unknown: rgb(0xC4C4C4),
};

/// Outlined controls and petrol.
const INSTRUMENT: Palette = Palette {
    canvas: rgb(0x18191A),
    backdrop_top: rgb(0x18191A),
    glass: rgb(0x202122),
    glass_stroke: rgb(0x55595A),
    control: rgb(0x18191A),
    control_hover: rgb(0x2D2F30),
    control_active: rgb(0x3F4243),
    control_stroke: rgb(0x8D9192),
    control_stroke_hover: rgb(0xD9DBDB),
    row_hover: rgb(0x282A2B),
    raised: rgb(0x202122),
    text_primary: rgb(0xF3F4F4),
    text_secondary: rgb(0xB5B8B9),
    text_tertiary: rgb(0x95999A),
    accent: rgb(0x62AAB7),
    accent_soft: rgb(0x26484F),
    on_accent: rgb(0x18191A),
    danger: rgb(0xC93A35),
    running: rgb(0x8FC977),
    waiting: rgb(0xDFBE5F),
    failed: rgb(0xF0894D),
    interrupted: rgb(0xF0894D),
    unknown: rgb(0xADB0B1),
};

const PALETTES: [Palette; 3] = [LEDGER, PANELS, INSTRUMENT];
/// Change this index to switch the palette. Sizes and shapes are those of PANELS.
const ACTIVE: Palette = PALETTES[1];

// Surfaces, from the lowest step to the highest.
pub const CANVAS: Color32 = ACTIVE.canvas;
pub const BACKDROP_TOP: Color32 = ACTIVE.backdrop_top;
pub const GLASS: Color32 = ACTIVE.glass;
pub const GLASS_STROKE: Color32 = ACTIVE.glass_stroke;

pub const CONTROL: Color32 = ACTIVE.control;
pub const CONTROL_HOVER: Color32 = ACTIVE.control_hover;
pub const CONTROL_ACTIVE: Color32 = ACTIVE.control_active;
pub const CONTROL_STROKE: Color32 = ACTIVE.control_stroke;
pub const CONTROL_STROKE_HOVER: Color32 = ACTIVE.control_stroke_hover;
pub const ROW_HOVER: Color32 = ACTIVE.row_hover;
pub const RAISED: Color32 = ACTIVE.raised;

pub const TEXT_PRIMARY: Color32 = ACTIVE.text_primary;
pub const TEXT_SECONDARY: Color32 = ACTIVE.text_secondary;
pub const TEXT_TERTIARY: Color32 = ACTIVE.text_tertiary;
/// Selection, focus, links and the main action that does not delete.
pub const ACCENT: Color32 = ACTIVE.accent;
pub const ACCENT_SOFT: Color32 = ACTIVE.accent_soft;
pub const ON_ACCENT: Color32 = ACTIVE.on_accent;
/// The fill of buttons that delete, and the icon in the title of their confirmation.
pub const DANGER: Color32 = ACTIVE.danger;

pub const RUNNING: Color32 = ACTIVE.running;
pub const WAITING: Color32 = ACTIVE.waiting;
pub const FAILED: Color32 = ACTIVE.failed;
pub const INTERRUPTED: Color32 = ACTIVE.interrupted;
pub const UNKNOWN: Color32 = ACTIVE.unknown;

impl Palette {
    /// At rest, under the pointer and pressed.
    fn accent_states(self) -> [Color32; 3] {
        // Off-white needs a big step to white to show.
        let over = self.accent.lerp_to_gamma(Color32::WHITE, 0.6);
        let down = self.accent.lerp_to_gamma(Color32::BLACK, 0.12);
        [self.accent, over, down]
    }

    fn danger_states(self) -> [Color32; 3] {
        [0.0, 0.12, 0.24].map(|t| self.danger.lerp_to_gamma(Color32::BLACK, t))
    }
}

pub fn accent_states() -> [Color32; 3] {
    ACTIVE.accent_states()
}

pub fn danger_states() -> [Color32; 3] {
    ACTIVE.danger_states()
}

// Spacing: 4 pt grid.
pub const S1: f32 = 4.0;
pub const S2: f32 = 8.0;
pub const S3: f32 = 12.0;
pub const S4: f32 = 16.0;
pub const M2: i8 = 8;
pub const M3: i8 = 12;
pub const M4: i8 = 16;
pub const CONTROL_HEIGHT: f32 = 30.0;
/// Of the main action of a screen.
pub const LARGE_HEIGHT: f32 = 44.0;
/// With the gap below it.
pub const ROW_HEIGHT: f32 = 52.0;
pub const ROW_GAP: f32 = 2.0;

pub const R_SM: CornerRadius = CornerRadius::same(2);
pub const R_MD: CornerRadius = CornerRadius::same(2);
pub const R_LG: CornerRadius = CornerRadius::same(2);

pub const SHADOW_POPUP: Shadow = Shadow {
    offset: [0, 8],
    blur: 24,
    spread: 0,
    color: Color32::from_black_alpha(128),
};

// Type sizes in points.
/// The question before an action, and its result.
pub const DISPLAY: f32 = 22.0;
pub const TITLE: f32 = 18.0;
/// The text of a large button.
pub const LARGE: f32 = 15.0;
pub const HEADING: f32 = 13.0;
pub const BODY: f32 = 13.0;
pub const SMALL: f32 = 12.0;
pub const MONO: f32 = 12.0;

pub fn apply(ctx: &egui::Context) {
    fonts::install(ctx);
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        let mut visuals = Visuals::dark();
        visuals.panel_fill = CANVAS;
        visuals.window_fill = RAISED;
        visuals.window_stroke = Stroke::new(1.0, CONTROL_STROKE);
        visuals.window_corner_radius = R_LG;
        visuals.menu_corner_radius = R_MD;
        visuals.window_shadow = SHADOW_POPUP;
        visuals.popup_shadow = SHADOW_POPUP;
        visuals.extreme_bg_color = CANVAS;
        visuals.text_edit_bg_color = Some(CANVAS);
        visuals.faint_bg_color = GLASS;
        visuals.weak_text_color = Some(TEXT_SECONDARY);
        visuals.hyperlink_color = ACCENT;
        visuals.warn_fg_color = WAITING;
        visuals.error_fg_color = FAILED;
        visuals.selection = Selection {
            bg_fill: ACCENT_SOFT,
            stroke: Stroke::new(1.0, ACCENT),
        };
        visuals.text_cursor.stroke = Stroke::new(2.0, ACCENT);

        let w = &mut visuals.widgets;
        for (state, fill, stroke) in [
            (&mut w.noninteractive, CONTROL, GLASS_STROKE),
            (&mut w.inactive, CONTROL, CONTROL_STROKE),
            (&mut w.hovered, CONTROL_HOVER, CONTROL_STROKE_HOVER),
            (&mut w.active, CONTROL_ACTIVE, CONTROL_STROKE_HOVER),
            (&mut w.open, CONTROL_ACTIVE, CONTROL_STROKE_HOVER),
        ] {
            state.bg_fill = fill;
            state.weak_bg_fill = fill;
            state.bg_stroke = Stroke::new(1.0, stroke);
            state.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
            state.corner_radius = R_MD;
            state.expansion = 0.0;
        }
        // Keyboard focus on egui's own widgets (checkboxes, combo boxes).
        visuals.widgets.active.bg_stroke = Stroke::new(1.5, ACCENT);
        // What is off has its own colors. Fading them would give a dark red.
        visuals.disabled_alpha = 1.0;
        style.visuals = visuals;

        style.animation_time = motion::POPUP;
        style.interaction.tooltip_delay = 0.25;
        style.spacing.item_spacing = egui::vec2(S2, S1);
        style.spacing.button_padding = egui::vec2(S3, 6.0);
        style.spacing.interact_size.y = CONTROL_HEIGHT;
        style.spacing.icon_width = 16.0;
        style.spacing.icon_width_inner = 10.0;
        style.spacing.window_margin = Margin::same(M3);
        style.spacing.menu_margin = Margin::same(6);
        style.spacing.scroll = egui::style::ScrollStyle {
            bar_width: 6.0,
            floating_width: 2.0,
            // Without it, nothing says that there is more until the pointer is over it.
            dormant_handle_opacity: 0.35,
            active_handle_opacity: 0.35,
            interact_handle_opacity: 0.6,
            ..egui::style::ScrollStyle::floating()
        };
        style.text_styles = [
            (TextStyle::Heading, fonts::semibold(HEADING)),
            (TextStyle::Body, FontId::proportional(BODY)),
            (TextStyle::Button, FontId::proportional(BODY)),
            (TextStyle::Small, FontId::proportional(SMALL)),
            (TextStyle::Monospace, FontId::monospace(MONO)),
        ]
        .into();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear(c: u8) -> f64 {
        let c = f64::from(c) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn luminance([r, g, b]: [u8; 3]) -> f64 {
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    /// `top` over `bottom`, premultiplied, in gamma space like egui.
    fn over(top: Color32, bottom: [u8; 3]) -> [u8; 3] {
        let [r, g, b, a] = top.to_array();
        let keep = 1.0 - f64::from(a) / 255.0;
        let mix = |t: u8, d: u8| (f64::from(t) + f64::from(d) * keep).round() as u8;
        [mix(r, bottom[0]), mix(g, bottom[1]), mix(b, bottom[2])]
    }

    fn contrast(fg: Color32, bg: [u8; 3]) -> f64 {
        let [r, g, b, _] = fg.to_array();
        let (a, b) = (luminance([r, g, b]), luminance(bg));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn text_accent_and_status_colors_reach_4_5_on_glass_and_raised() {
        for (at, p) in PALETTES.into_iter().enumerate() {
            let canvas = over(p.canvas, [0; 3]);
            let check = |name: &str, color: Color32, bg: [u8; 3], least: f64| {
                let ratio = contrast(color, bg);
                assert!(ratio >= least, "palette {at}, {name}: {ratio:.2}");
            };
            let texts = [
                ("primary", p.text_primary),
                ("secondary", p.text_secondary),
                ("running", p.running),
                ("waiting", p.waiting),
                ("failed", p.failed),
                ("interrupted", p.interrupted),
                ("unknown", p.unknown),
            ];
            for (surface, bg) in [
                ("canvas", canvas),
                ("backdrop", over(p.backdrop_top, canvas)),
                ("glass", over(p.glass, canvas)),
                ("raised", over(p.raised, canvas)),
            ] {
                for (name, color) in texts.into_iter().chain([
                    ("tertiary", p.text_tertiary),
                    // Links; the focus ring and a ticked box need only 3.
                    ("accent", p.accent),
                ]) {
                    check(&format!("{name} on {surface}"), color, bg, 4.5);
                }
                let title = format!("danger icon on {surface}");
                check(&title, p.danger, bg, 3.0);
                for (state, fill) in [
                    ("rest", p.control),
                    ("hover", p.control_hover),
                    ("pressed", p.control_active),
                ] {
                    let name = format!("button on {surface}, {state}");
                    check(&name, p.text_primary, over(fill, bg), 4.5);
                }
            }
            for (row, fill) in [("hover", p.row_hover), ("selected", p.accent_soft)] {
                let bg = over(fill, canvas);
                // Errors are above the list, never on a row.
                let rows = texts
                    .iter()
                    .filter(|(_, c)| ![p.failed, p.interrupted].contains(c));
                for &(name, color) in rows {
                    check(&format!("{name} on {row} row"), color, bg, 4.5);
                }
                check(&format!("ring on {row} row"), p.accent, bg, 3.0);
                check(&format!("box on {row} row"), p.text_tertiary, bg, 3.0);
            }
            for fill in p.danger_states() {
                check("delete button", p.text_primary, over(fill, canvas), 4.5);
            }
            for fill in p.accent_states() {
                check("main button", p.on_accent, over(fill, canvas), 4.5);
            }
        }
    }
}
