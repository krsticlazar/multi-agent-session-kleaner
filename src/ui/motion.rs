use eframe::egui::{self, Id, emath::easing};

pub const HOVER: f32 = 0.14;
pub const PRESS: f32 = 0.08;
pub const SELECT: f32 = 0.18;
pub const TAB: f32 = 0.22;
pub const PANEL: f32 = 0.24;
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

/// Value `t` seconds into a cubic in-out glide from `from` to `to` lasting `secs`.
fn eased(from: f32, to: f32, t: f32, secs: f32) -> f32 {
    from + (to - from) * easing::cubic_in_out((t / secs).clamp(0.0, 1.0))
}

/// Cubic in-out glide towards `target` over `secs`; a new target restarts from the current value.
pub fn value(ctx: &egui::Context, id: Id, target: f32, secs: f32) -> f32 {
    let now = ctx.input(|i| i.time);
    let (mut from, mut to, mut start) = ctx
        .data(|d| d.get_temp::<(f32, f32, f64)>(id))
        .unwrap_or((target, target, now));
    if to != target {
        from = eased(from, to, (now - start) as f32, secs);
        (to, start) = (target, now);
    }
    ctx.data_mut(|d| d.insert_temp(id, (from, to, start)));
    let t = (now - start) as f32;
    if t < secs {
        ctx.request_repaint();
    }
    eased(from, to, t, secs)
}

/// Opacity 0..1 that restarts at 0 whenever `key` changes.
pub fn fade(ctx: &egui::Context, id: Id, key: u64) -> f32 {
    let now = ctx.input(|i| i.time);
    let (seen, start) = ctx
        .data_mut(|d| d.get_temp::<(u64, f64)>(id))
        .filter(|(seen, _)| *seen == key)
        .unwrap_or((key, now));
    ctx.data_mut(|d| d.insert_temp(id, (seen, start)));
    let t = ((now - start) as f32 / PANEL).clamp(0.0, 1.0);
    if t < 1.0 {
        ctx.request_repaint();
    }
    easing::cubic_out(t)
}

#[cfg(test)]
mod tests {
    use super::eased;

    #[test]
    fn eased_hits_both_ends_and_the_midpoint() {
        assert_eq!(eased(10.0, 20.0, 0.0, 0.2), 10.0);
        assert_eq!(eased(10.0, 20.0, 0.5, 0.2), 20.0);
        assert!((eased(10.0, 20.0, 0.1, 0.2) - 15.0).abs() < 1e-4);
        assert!(eased(0.0, 1.0, 0.05, 0.2) < 0.25, "starts slowly");
    }
}
