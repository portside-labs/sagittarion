//! Shared by the integration tests and the demo.
#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily};

/// Loads the app's fonts (IBM Plex Sans and JetBrains Mono) from `app/assets/fonts`, so pictures look like
/// the app. Returns false (egui's default fonts stay) when they are not there.
pub fn install_fonts(ctx: &egui::Context) -> bool {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../app/assets/fonts");
    let read = |name: &str| std::fs::read(dir.join(name)).ok();
    let (Some(sans), Some(mono)) = (read("IBMPlexSans-Regular.ttf"), read("JetBrainsMono-Regular.ttf")) else {
        return false;
    };
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert("plex-sans".into(), Arc::new(FontData::from_owned(sans)));
    fonts.font_data.insert("jetbrains-mono".into(), Arc::new(FontData::from_owned(mono)));
    if let Some(f) = fonts.families.get_mut(&FontFamily::Proportional) {
        f.insert(0, "plex-sans".into());
    }
    if let Some(f) = fonts.families.get_mut(&FontFamily::Monospace) {
        f.insert(0, "jetbrains-mono".into());
    }
    ctx.set_fonts(fonts);
    true
}

/// Tests that render hold this for their whole run, so they take turns: every harness that renders makes
/// its own Vulkan instance, and the Vulkan loader on Linux crashes when several threads create or drop
/// instances at once (seen in CI with Mesa's software driver).
pub fn gpu_turn() -> std::sync::MutexGuard<'static, ()> {
    static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GPU.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
