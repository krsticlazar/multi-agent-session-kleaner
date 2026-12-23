use eframe::egui::{self, Id, emath::easing};

pub const HOVER: f32 = 0.14;
pub const PRESS: f32 = 0.08;
pub const SELECT: f32 = 0.18;
pub const POPUP: f32 = 0.16;

pub fn hover(ctx: &egui::Context, id: Id, on: bool) -> f32 {
    ctx.animate_bool_with_time_and_easing(id, on, HOVER, easing::cubic_out)
}

pub fn press(ctx: &egui::Context, id: Id, on: bool) -> f32 {
    ctx.animate_bool_with_time_and_easing(id, on, PRESS, easing::linear)
}

pub fn select(ctx: &egui::Context, id: Id, on: bool) -> f32 {
    ctx.animate_bool_with_time_and_easing(id, on, SELECT, easing::cubic_out)
}
