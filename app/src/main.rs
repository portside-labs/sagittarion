//! Sagittarion: a fast SQL editor and database browser.

#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

mod app;
mod chrome;
mod connect_screen;
mod dialogs;
mod export;
mod grid_model;
mod gridx;
mod hostkey;
mod keychain;
mod library;
mod logos;
mod palettes;
mod query_tab;
mod results;
mod session;
mod sidebar;
mod stars;
mod store;
mod styles;
mod table_tab;
mod task;
mod theme;
#[cfg(test)]
mod ui_tests;
mod widgets;

use std::sync::Arc;

fn icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(include_bytes!("../assets/icon.png")).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData { rgba: img.into_raw(), width, height })
}

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("SAG_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    sag_connect::init_tls();
    // Start the I/O runtime before the window, so the first connection doesn't pay for it.
    let _ = task::runtime();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Sagittarion")
        .with_app_id("io.portsidelabs.sagittarion")
        .with_inner_size([1360.0, 860.0])
        .with_min_inner_size([760.0, 480.0]);
    if let Some(icon) = icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    if cfg!(target_os = "macos") {
        // The app's top bar takes the title bar's place, beside the traffic lights (see `chrome`).
        viewport = viewport.with_fullsize_content_view(true).with_titlebar_shown(false).with_title_shown(false);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("Sagittarion", options, Box::new(|cc| Ok(Box::new(app::SagApp::new(cc)))))
}
