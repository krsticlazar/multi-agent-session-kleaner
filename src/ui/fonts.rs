use std::sync::Arc;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily, FontId};

const INTER: &str = "Inter-Regular";
const INTER_SEMIBOLD: &str = "Inter-SemiBold";
const MONO: &str = "JetBrainsMono-Regular";
const LUCIDE: &str = "lucide-subset";

/// Bundled fonts in front of egui's defaults, which stay as fallbacks for other scripts.
pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    for (name, bytes) in [
        (
            INTER,
            &include_bytes!("../../assets/fonts/Inter-Regular.ttf")[..],
        ),
        (
            INTER_SEMIBOLD,
            &include_bytes!("../../assets/fonts/Inter-SemiBold.ttf")[..],
        ),
        (
            MONO,
            &include_bytes!("../../assets/fonts/JetBrainsMono-Regular.ttf")[..],
        ),
        (
            LUCIDE,
            &include_bytes!("../../assets/fonts/lucide-subset.ttf")[..],
        ),
    ] {
        fonts
            .font_data
            .insert(name.to_owned(), Arc::new(FontData::from_static(bytes)));
    }

    let proportional = fonts.families.entry(FontFamily::Proportional).or_default();
    proportional.insert(0, INTER.to_owned());
    let defaults = proportional[1..].to_vec();

    let mut semibold = vec![INTER_SEMIBOLD.to_owned()];
    semibold.extend(defaults);
    fonts
        .families
        .insert(FontFamily::Name("semibold".into()), semibold);

    let monospace = fonts.families.entry(FontFamily::Monospace).or_default();
    monospace.insert(0, MONO.to_owned());
    // Inter maps its own glyphs onto Lucide's Private Use Area codepoints, so icons need
    // a family of their own instead of a fallback slot.
    fonts
        .families
        .insert(FontFamily::Name("icons".into()), vec![LUCIDE.to_owned()]);

    ctx.set_fonts(fonts);
}

/// The Lucide icon font: render every `icons::*` constant with this.
pub fn icon(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("icons".into()))
}

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}
