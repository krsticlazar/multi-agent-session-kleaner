#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod claude;
mod codex;
mod dump;
// The interface will use the executor. No command line flag may ever reach it.
#[cfg(windows)]
#[allow(dead_code)]
mod execute;
mod inventory;
mod model;
// The interface will use the planner.
#[allow(dead_code)]
mod plan;
mod preview;
mod proc;
#[cfg(windows)]
#[allow(dead_code)]
mod run;
mod store;
// Shared design components will be used as the application grows.
#[allow(dead_code)]
mod ui;

use eframe::egui;

fn main() -> eframe::Result {
    if std::env::args_os().skip(1).any(|arg| arg == "--dump") {
        std::process::exit(dump::run().is_err().into());
    }
    if std::env::args_os().skip(1).any(|arg| arg == "--plan") {
        std::process::exit(preview::run(std::env::args_os().skip(1)).is_err().into());
    }
    // Mica needs an alpha surface; some OpenGL drivers cannot make one, so retry opaque once.
    let mut result = run(cfg!(windows));
    if cfg!(windows) && result.is_err() {
        result = run(false);
    }
    if let Err(error) = &result {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("MASKL")
            .set_description(format!(
                "MASKL could not start its window. It needs a graphics driver with OpenGL 2.0 or newer.\n\n{error}"
            ))
            .show();
    }
    result
}

fn run(transparent: bool) -> eframe::Result {
    eframe::run_native(
        "MASKL",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([960.0, 680.0])
                .with_min_inner_size([680.0, 400.0])
                .with_transparent(transparent)
                .with_icon(
                    eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
                        .expect("embedded icon.png is a valid PNG"),
                ),
            ..Default::default()
        },
        Box::new(move |cc| {
            #[cfg(windows)]
            let glass = transparent && window_vibrancy::apply_mica(cc, Some(true)).is_ok();
            #[cfg(not(windows))]
            let glass = false;
            ui::theme::apply(&cc.egui_ctx);
            Ok(Box::new(Maskl { glass }))
        }),
    )
}

struct Maskl {
    glass: bool,
}

impl eframe::App for Maskl {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.glass {
            [0.0; 4]
        } else {
            ui::theme::CANVAS.to_normalized_gamma_f32()
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx();
        ui::widgets::paint_backdrop(
            &ctx.layer_painter(egui::LayerId::background()),
            ctx.content_rect(),
            self.glass,
        );
        ui.vertical_centered(|ui| {
            ui.add_space(ui::theme::S6);
            ui.label(egui::RichText::new("MASKL").font(ui::fonts::semibold(ui::theme::DISPLAY)));
            ui.label("In development");
        });
    }
}
