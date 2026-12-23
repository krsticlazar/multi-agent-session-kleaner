#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod claude;
mod codex;
mod dump;
// Only the interface uses the executor. No command line flag may ever reach it.
#[cfg(windows)]
mod execute;
mod inventory;
mod model;
mod plan;
mod preview;
mod proc;
#[cfg(windows)]
mod run;
mod store;
mod ui;
#[cfg(windows)]
mod update;

use eframe::egui;

fn main() -> eframe::Result {
    if std::env::args_os().skip(1).any(|arg| arg == "--dump") {
        std::process::exit(dump::run().is_err().into());
    }
    if std::env::args_os().skip(1).any(|arg| arg == "--plan") {
        std::process::exit(preview::run(std::env::args_os().skip(1)).is_err().into());
    }
    // The restart after an update.
    let updated = std::env::args_os().skip(1).any(|arg| arg == "--updated");
    #[cfg(windows)]
    if let Err(message) = update::windows::startup(updated) {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Info)
            .set_title("MASKL")
            .set_description(message)
            .show();
        return Ok(());
    }
    // Mica needs an alpha surface; some OpenGL drivers cannot make one, so retry opaque once.
    let mut result = run(cfg!(windows), updated);
    if cfg!(windows) && result.is_err() {
        result = run(false, updated);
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

fn run(transparent: bool, updated: bool) -> eframe::Result {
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
            let app = ui::screen::App::start(glass, &cc.egui_ctx, updated);
            // Only now, because the previous version may go once this one is known to start.
            #[cfg(windows)]
            if updated {
                update::windows::confirm_started();
            } else if let Ok(exe) = update::current_exe() {
                update::windows::clean_up(&exe);
            }
            Ok(Box::new(app))
        }),
    )
}
