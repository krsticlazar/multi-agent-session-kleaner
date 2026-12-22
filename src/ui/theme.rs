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

// Surfaces
pub const CANVAS: Color32 = Color32::from_rgb(0x0F, 0x10, 0x13);
pub const BACKDROP_TOP: Color32 = Color32::from_rgb(0x18, 0x1A, 0x20);
pub const GLASS: Color32 = wa(9);
pub const GLASS_STROKE: Color32 = wa(18);
pub const GLASS_HIGHLIGHT: Color32 = wa(14);
pub const CONTROL: Color32 = wa(10);
pub const CONTROL_HOVER: Color32 = wa(18);
pub const CONTROL_ACTIVE: Color32 = wa(26);
pub const CONTROL_STROKE: Color32 = wa(20);
pub const CONTROL_STROKE_HOVER: Color32 = wa(40);
pub const ROW_HOVER: Color32 = wa(11);
// Opaque: without a real blur, text under a translucent popup bleeds through.
pub const RAISED: Color32 = Color32::from_rgb(0x1B, 0x1C, 0x21);

// Text and accent
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xED, 0xED, 0xF0);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(0xA3, 0xA5, 0xAD);
pub const TEXT_TERTIARY: Color32 = Color32::from_rgb(0x86, 0x88, 0x92);
pub const ACCENT: Color32 = Color32::from_rgb(0x8E, 0x9B, 0xFF);
// ACCENT at 14%, premultiplied.
pub const ACCENT_SOFT: Color32 = Color32::from_rgba_premultiplied(20, 22, 36, 36);
pub const ON_ACCENT: Color32 = CANVAS;

/// The fill of buttons that delete, and of nothing else.
pub const DANGER: Color32 = Color32::from_rgb(0xBE, 0x33, 0x40);

// Status lamps: with DANGER, the only hues in the chrome.
pub const RUNNING: Color32 = Color32::from_rgb(0x6F, 0xD0, 0x8C);
pub const COMPLETED: Color32 = Color32::from_rgb(0x6C, 0xC9, 0xB9);
pub const WAITING: Color32 = Color32::from_rgb(0xE3, 0xC2, 0x6D);
pub const FAILED: Color32 = Color32::from_rgb(0xF2, 0x87, 0x8F);
pub const INTERRUPTED: Color32 = Color32::from_rgb(0xF0, 0xA1, 0x74);
pub const UNKNOWN: Color32 = Color32::from_rgb(0x9C, 0x9E, 0xA5);

// Spacing: 4 pt grid.
pub const S1: f32 = 4.0;
pub const S2: f32 = 8.0;
pub const S3: f32 = 12.0;
pub const S4: f32 = 16.0;
pub const S6: f32 = 24.0;
pub const M2: i8 = 8;
pub const M3: i8 = 12;
pub const M4: i8 = 16;
pub const CONTROL_HEIGHT: f32 = 30.0;
pub const ROW_HEIGHT: f32 = 44.0;

pub const R_SM: CornerRadius = CornerRadius::same(6);
pub const R_MD: CornerRadius = CornerRadius::same(8);
pub const R_LG: CornerRadius = CornerRadius::same(12);
/// Larger than any half height: epaint clamps it to a full pill.
pub const R_PILL: CornerRadius = CornerRadius::same(255);

pub const SHADOW_PANEL: Shadow = Shadow {
    offset: [0, 6],
    blur: 20,
    spread: 0,
    color: Color32::from_black_alpha(77),
};
pub const SHADOW_POPUP: Shadow = Shadow {
    offset: [0, 10],
    blur: 28,
    spread: 0,
    color: Color32::from_black_alpha(128),
};

// Type sizes in points.
pub const DISPLAY: f32 = 28.0;
pub const TITLE: f32 = 18.0;
pub const HEADING: f32 = 13.0;
pub const BODY: f32 = 13.0;
pub const SMALL: f32 = 11.5;
pub const MONO: f32 = 12.0;

/// The status color at 12%: the fill of a status pill.
pub fn status_tint(color: Color32) -> Color32 {
    let [r, g, b, _] = color.to_array();
    Color32::from_rgba_unmultiplied(r, g, b, 31)
}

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
        visuals.text_edit_bg_color = Some(CONTROL);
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
        style.visuals = visuals;

        style.animation_time = motion::POPUP;
        style.interaction.tooltip_delay = 0.25;
        style.spacing.item_spacing = egui::vec2(S2, S1);
        style.spacing.button_padding = egui::vec2(S3, 6.0);
        style.spacing.interact_size.y = CONTROL_HEIGHT;
        style.spacing.window_margin = Margin::same(M3);
        style.spacing.menu_margin = Margin::same(6);
        style.spacing.scroll = egui::style::ScrollStyle {
            bar_width: 6.0,
            floating_width: 2.0,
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
        let canvas = [0x0F, 0x10, 0x13];
        let glass = over(GLASS, canvas);
        let raised = over(RAISED, canvas);
        assert!(contrast(TEXT_PRIMARY, over(DANGER, canvas)) >= 4.5);
        for (name, color) in [
            ("TEXT_PRIMARY", TEXT_PRIMARY),
            ("TEXT_SECONDARY", TEXT_SECONDARY),
            ("TEXT_TERTIARY", TEXT_TERTIARY),
            ("ACCENT", ACCENT),
            ("RUNNING", RUNNING),
            ("COMPLETED", COMPLETED),
            ("WAITING", WAITING),
            ("FAILED", FAILED),
            ("INTERRUPTED", INTERRUPTED),
            ("UNKNOWN", UNKNOWN),
        ] {
            for (surface, bg) in [("glass", glass), ("raised", raised)] {
                let ratio = contrast(color, bg);
                assert!(ratio >= 4.5, "{name} on {surface}: {ratio:.2}");
            }
        }
    }

    #[test]
    fn status_tint_is_twelve_percent() {
        assert_eq!(status_tint(RUNNING).a(), 31);
    }
}
