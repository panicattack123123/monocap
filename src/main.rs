#![cfg_attr(not(test), windows_subsystem = "windows")]

//! monocap — minimalist Windows utility unifying NVENC instant replay and ShareX-style screenshots.

mod annotate;
mod audio;
mod config;
mod display;
mod replay;
mod screenshot;
mod tray;
mod ui;

use std::sync::Arc;

use eframe::egui;
use mono_core::win::SingleInstanceGuard;
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use config::AppConfig;
use tray::{build_app_icon_rgba, AppCore};
use ui::MonocapApp;

fn main() -> eframe::Result<()> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let start_minimized = std::env::args().any(|a| a == "--minimized");

    let Some(guard) = SingleInstanceGuard::acquire(
        "Local\\monocap_single_instance",
        "Local\\monocap_show_event",
    ) else {
        return Ok(());
    };

    let cfg = AppConfig::load();
    let core = AppCore::new(cfg, !start_minimized);

    let icon = Arc::new(egui::IconData {
        rgba: build_app_icon_rgba(),
        width: 64,
        height: 64,
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("monocap")
            .with_icon(icon)
            .with_inner_size([520.0, 490.0])
            .with_min_inner_size([480.0, 430.0])
            .with_decorations(false)
            .with_transparent(false)
            .with_visible(false),
        ..Default::default()
    };

    eframe::run_native(
        "monocap",
        options,
        Box::new(move |cc| Ok(Box::new(MonocapApp::new(cc, core, guard, start_minimized)))),
    )
}
