//! Components of the design system. Colors and sizes come from `theme`,
//! timings from `motion`. Every animated part keys its state on the response id.

use std::{sync::Arc, time::Duration};

use eframe::egui::{
    self, Align, Color32, Direction, FontId, Galley, Id, Key, Layout, Margin, Painter, Pos2, Rect,
    Response, RichText, Role, Sense, Shape, Stroke, StrokeKind, Ui, Vec2, WidgetInfo, pos2,
    style::ScrollAnimation, vec2,
};

use super::{fonts, icons, motion, theme};

const ICON_SIZE: f32 = 14.0;

fn galley(ui: &Ui, text: &str, font: FontId) -> Arc<Galley> {
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER)
}

/// Paints the parts side by side, centered in `rect`.
fn paint_parts(painter: &Painter, rect: Rect, parts: &[&Arc<Galley>], gap: f32, color: Color32) {
    let width: f32 =
        parts.iter().map(|g| g.size().x).sum::<f32>() + gap * parts.len().saturating_sub(1) as f32;
    let mut x = rect.center().x - width / 2.0;
    for part in parts {
        painter.galley(
            pos2(x, rect.center().y - part.size().y / 2.0),
            (*part).clone(),
            color,
        );
        x += part.size().x + gap;
    }
}

pub fn focus_ring(painter: &Painter, rect: Rect, radius: egui::CornerRadius) {
    painter.rect_stroke(
        rect.expand(1.0),
        radius,
        Stroke::new(1.5, theme::ACCENT),
        StrokeKind::Outside,
    );
}

/// Lets the keyboard scroll the scroll area that `ui` is in.
// shortcut: with the details beside the list, a key scrolls both; give them focus if that annoys.
pub fn scroll_keys(ui: &Ui) {
    // These keys move the cursor in a text field.
    if ui.ctx().text_edit_focused() {
        return;
    }
    // Once something has the focus, the arrows move it.
    let free = ui.memory(|memory| memory.focused().is_none());
    let line = if free { theme::ROW_HEIGHT } else { 0.0 };
    let page = ui.clip_rect().height() * 0.9;
    // Far past either end; the scroll area stops there.
    let end = 1e9;
    let delta: f32 = ui.input(|input| {
        [
            (Key::ArrowUp, line),
            (Key::ArrowDown, -line),
            (Key::PageUp, page),
            (Key::PageDown, -page),
            (Key::Home, end),
            (Key::End, -end),
        ]
        .into_iter()
        .filter(|(key, _)| input.key_pressed(*key))
        .map(|(_, delta)| delta)
        .sum()
    });
    if delta != 0.0 {
        ui.scroll_with_delta_animation(vec2(0.0, delta), ScrollAnimation::none());
    }
}

/// With `glass` the canvas is translucent so the OS backdrop (Mica) shows through.
pub fn paint_backdrop(painter: &Painter, rect: Rect, glass: bool) {
    let tint = |c: Color32| {
        if glass {
            Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 110)
        } else {
            c
        }
    };
    let canvas = tint(theme::CANVAS);
    let top = Rect::from_min_size(rect.min, vec2(rect.width(), rect.height() * 0.4));
    // Below the gradient only: translucent layers must not overlap or the seam shows.
    painter.rect_filled(
        Rect::from_min_max(pos2(rect.left(), top.bottom()), rect.max),
        0,
        canvas,
    );
    painter.add(Shape::gradient_rect(
        top,
        Direction::TopDown,
        [tint(theme::BACKDROP_TOP), canvas],
    ));
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Secondary,
    Primary,
    Danger,
    Ghost,
}

/// One painted control: `text` is the exact button text, `label` the accessible name.
fn control(
    ui: &mut Ui,
    kind: Kind,
    icon: Option<&str>,
    text: &str,
    label: &str,
    fixed: Option<Vec2>,
) -> Response {
    let ghost = kind == Kind::Ghost;
    let font = FontId::proportional(if ghost { theme::SMALL } else { theme::BODY });
    let text_galley = (!text.is_empty()).then(|| galley(ui, text, font));
    let icon_galley = icon.map(|i| galley(ui, i, fonts::icon(ICON_SIZE)));
    let parts: Vec<&Arc<Galley>> = icon_galley.iter().chain(text_galley.iter()).collect();
    let gap = theme::S1 + 2.0;
    let content =
        parts.iter().map(|g| g.size().x).sum::<f32>() + gap * parts.len().saturating_sub(1) as f32;
    let pad = if ghost { theme::S2 } else { theme::S3 };
    let height = if ghost { 24.0 } else { theme::CONTROL_HEIGHT };
    let size = fixed.unwrap_or(vec2(content + 2.0 * pad, height));

    let enabled = ui.is_enabled();
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    if !ui.is_rect_visible(rect) {
        return response;
    }

    let ctx = ui.ctx();
    let hover = motion::hover(ctx, response.id.with("hover"), response.hovered());
    let press = motion::press(
        ctx,
        response.id.with("press"),
        response.is_pointer_button_down_on(),
    );
    let (rest, over, down, stroke_rest, stroke_over, text_rest, text_over) = match kind {
        Kind::Secondary => (
            theme::CONTROL,
            theme::CONTROL_HOVER,
            theme::CONTROL_ACTIVE,
            theme::CONTROL_STROKE,
            theme::CONTROL_STROKE_HOVER,
            theme::TEXT_PRIMARY,
            theme::TEXT_PRIMARY,
        ),
        Kind::Primary => (
            theme::ACCENT,
            theme::ACCENT.lerp_to_gamma(Color32::WHITE, 0.12),
            theme::ACCENT.lerp_to_gamma(Color32::BLACK, 0.12),
            Color32::TRANSPARENT,
            Color32::TRANSPARENT,
            theme::ON_ACCENT,
            theme::ON_ACCENT,
        ),
        Kind::Danger => (
            theme::DANGER,
            theme::DANGER.lerp_to_gamma(Color32::BLACK, 0.12),
            theme::DANGER.lerp_to_gamma(Color32::BLACK, 0.24),
            Color32::TRANSPARENT,
            Color32::TRANSPARENT,
            theme::TEXT_PRIMARY,
            theme::TEXT_PRIMARY,
        ),
        Kind::Ghost => (
            Color32::TRANSPARENT,
            theme::CONTROL_HOVER,
            theme::CONTROL_ACTIVE,
            Color32::TRANSPARENT,
            Color32::TRANSPARENT,
            theme::TEXT_SECONDARY,
            theme::TEXT_PRIMARY,
        ),
    };
    let fill = rest.lerp_to_gamma(over, hover).lerp_to_gamma(down, press);
    let outline = stroke_rest.lerp_to_gamma(stroke_over, hover);
    let radius = if ghost { theme::R_SM } else { theme::R_MD };
    let painter = ui.painter();
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(rect, radius, Stroke::new(1.0, outline), StrokeKind::Inside);
    paint_parts(
        painter,
        rect,
        &parts,
        gap,
        text_rest.lerp_to_gamma(text_over, hover),
    );
    if response.has_focus() {
        focus_ring(painter, rect, radius);
    }
    response
}

pub fn button(ui: &mut Ui, icon: Option<&str>, text: &str) -> Response {
    control(ui, Kind::Secondary, icon, text, text, None)
}

pub fn primary_button(ui: &mut Ui, icon: Option<&str>, text: &str) -> Response {
    control(ui, Kind::Primary, icon, text, text, None)
}

/// Only for what deletes.
pub fn danger_button(ui: &mut Ui, icon: Option<&str>, text: &str) -> Response {
    control(ui, Kind::Danger, icon, text, text, None)
}

pub fn ghost_button(ui: &mut Ui, icon: Option<&str>, text: &str) -> Response {
    control(ui, Kind::Ghost, icon, text, text, None)
}

/// A glyph beside text that already says it all: screen readers skip it.
pub fn icon(ui: &mut Ui, glyph: &str, size: f32, color: Color32) {
    let response = ui.label(RichText::new(glyph).font(fonts::icon(size)).color(color));
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_hidden());
}

pub fn search_field(ui: &mut Ui, text: &mut String, hint: &str) -> Response {
    let response = ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(RichText::new(hint).color(theme::TEXT_TERTIARY))
            .desired_width(f32::INFINITY)
            .margin(Margin {
                left: 30,
                right: theme::M2,
                top: 7,
                bottom: 7,
            })
            .min_size(vec2(0.0, theme::CONTROL_HEIGHT)),
    );
    // The hint is not a name: a screen reader would find an unnamed field.
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_label(hint));
    ui.painter().text(
        pos2(response.rect.left() + 15.0, response.rect.center().y),
        egui::Align2::CENTER_CENTER,
        icons::SEARCH,
        fonts::icon(ICON_SIZE),
        theme::TEXT_TERTIARY,
    );
    response
}

pub fn paint_lamp(painter: &Painter, center: Pos2, color: Color32) {
    painter.circle_filled(center, 3.0, color);
}

pub fn lamp(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    paint_lamp(ui.painter(), rect.center(), color);
}

pub fn stat(ui: &mut Ui, lamp_color: Option<Color32>, value: &str, label: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::S1;
        if let Some(color) = lamp_color {
            lamp(ui, color);
        }
        ui.label(RichText::new(value).monospace().color(theme::TEXT_PRIMARY));
        ui.label(RichText::new(label).color(theme::TEXT_SECONDARY));
    });
}

pub fn section_heading(ui: &mut Ui, icon: Option<&str>, text: &str) {
    ui.add_space(theme::S2);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::S2;
        if let Some(glyph) = icon {
            self::icon(ui, glyph, ICON_SIZE, theme::TEXT_TERTIARY);
        }
        ui.label(
            RichText::new(text)
                .font(fonts::semibold(theme::HEADING))
                .color(theme::TEXT_SECONDARY),
        );
    });
    ui.add_space(theme::S1);
}

/// A label and its value. Both sit in rows at least `LINE` tall with items centered, so a
/// one-line value lines up with its label and a wrapped value keeps the label on its first row.
pub fn property_row(ui: &mut Ui, label: &str, add_value: impl FnOnce(&mut Ui)) {
    const LINE: f32 = 24.0;
    const LABEL: f32 = 144.0;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().interact_size.y = LINE;
        ui.allocate_ui_with_layout(
            vec2(LABEL, LINE),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_size(vec2(LABEL, LINE));
                ui.label(RichText::new(label).color(theme::TEXT_SECONDARY));
            },
        );
        ui.horizontal_wrapped(add_value);
    });
}

pub fn empty_state(ui: &mut Ui, glyph: &str, title: &str, detail: Option<&str>) {
    ui.vertical(|ui| {
        ui.add_space(theme::S4);
        icon(ui, glyph, 20.0, theme::TEXT_TERTIARY);
        ui.label(RichText::new(title).color(theme::TEXT_PRIMARY));
        if let Some(detail) = detail {
            ui.label(RichText::new(detail).color(theme::TEXT_SECONDARY));
        }
    });
}

pub fn copy_button(ui: &mut Ui, id_salt: &str, label: &str, value: &str) {
    let id = ui.make_persistent_id(id_salt);
    let now = ui.input(|input| input.time);
    let copied = ui
        .ctx()
        .data(|data| data.get_temp::<f64>(id))
        .is_some_and(|until| now < until);
    let (icon, text) = if copied {
        (icons::CHECK, "Copied")
    } else {
        (icons::COPY, label)
    };
    if ghost_button(ui, Some(icon), text).clicked() {
        ui.ctx().copy_text(value.to_owned());
        ui.ctx().data_mut(|data| data.insert_temp(id, now + 1.5));
        ui.ctx().request_repaint_after(Duration::from_millis(1500));
    }
}

pub fn row_background(ui: &Ui, rect: Rect, id: Id, hovered: bool, selected: bool, focused: bool) {
    let hover = motion::hover(ui.ctx(), id.with("row-hover"), hovered);
    let select = motion::select(ui.ctx(), id.with("row-select"), selected);
    let painter = ui.painter();
    if hover > 0.0 {
        painter.rect_filled(rect, theme::R_SM, theme::ROW_HOVER.gamma_multiply(hover));
    }
    if select > 0.0 {
        painter.rect_filled(rect, theme::R_SM, theme::ACCENT_SOFT.gamma_multiply(select));
        let height = (rect.height() - 20.0).max(0.0) * select;
        let bar =
            Rect::from_center_size(pos2(rect.left() + 1.0, rect.center().y), vec2(2.0, height));
        painter.rect_filled(bar, 1, theme::ACCENT);
    }
    if focused {
        painter.rect_stroke(
            rect,
            theme::R_SM,
            Stroke::new(1.5, theme::ACCENT),
            StrokeKind::Inside,
        );
    }
}
