#![cfg_attr(not(test), windows_subsystem = "windows")]

//! monocap — minimalist Windows utility unifying NVENC/AMF/QSV instant replay and ShareX-style screenshots.

mod annotate;
mod audio;
mod config;
mod display;
mod i18n;
mod gallery;
mod replay;
mod screenshot;
mod toast;
mod tray;
mod ui;

use std::sync::Arc;

use eframe::egui;
use mono_core::win::SingleInstanceGuard;
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use config::AppConfig;
use i18n::Lang;
use tray::{build_app_icon_rgba, AppCore};
use ui::MonocapApp;

fn main() -> eframe::Result<()> {
    let raw: Vec<_> = std::env::args_os().collect();
    if let Some(pair) = raw.windows(2).find(|a| a[0] == "--gallery-test") {
        let root = std::path::PathBuf::from(&pair[1]);
        if let Some(send) = raw.windows(2).find(|a| a[0] == "--gallery-test-send") {
            return gallery::demo_send(root, std::path::PathBuf::from(&send[1]));
        }
        let lang = if raw.iter().any(|a| a == "--lang-en") { Lang::En } else { Lang::Ru };
        let shot = raw.windows(2).find(|a| a[0] == "--screenshot").map(|a| std::path::PathBuf::from(&a[1]));
        let scale = raw.windows(2).find(|a| a[0] == "--gallery-test-scale")
            .and_then(|a| a[1].to_str()).and_then(|a| a.parse::<f32>().ok()).unwrap_or(0.0);
        let all = raw.iter().any(|a| a == "--gallery-test-all");
        let select_png = raw.iter().any(|a| a == "--gallery-test-png");
        let size = raw.windows(2).find(|a| a[0] == "--gallery-test-size")
            .and_then(|a| a[1].to_str()).and_then(|s| s.split_once('x'))
            .and_then(|(w,h)| Some([w.parse::<f32>().ok()?.clamp(500.0, 1400.0), h.parse::<f32>().ok()?.clamp(440.0, 1100.0)]))
            .filter(|s| s.iter().all(|n| n.is_finite()));
        return gallery::run_demo(root, lang, shot, scale, all, select_png, size);
    }
    mono_core::updater::cleanup_old_update_files();

    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let args: Vec<String> = std::env::args().collect();
    let start_minimized = args.iter().any(|a| a == "--minimized");
    let force_en = args.iter().any(|a| a == "--lang-en");
    let debug_screenshots_cli = args.iter().any(|a| a == "--debug-screenshots");
    let screenshot_path = args
        .windows(2)
        .find(|w| w[0] == "--screenshot")
        .map(|w| w[1].clone());

    let guard = if screenshot_path.is_none() {
        match SingleInstanceGuard::acquire(
            "Local\\monocap_single_instance",
            "Local\\monocap_show_event",
        ) {
            Some(g) => Some(g),
            None => return Ok(()),
        }
    } else {
        None
    };

    let mut cfg = AppConfig::load();
    if force_en {
        cfg.lang = Lang::En;
    }
    if screenshot_path.is_some() {
        cfg.replay_enabled = false;
    }
    screenshot::init_debug_logging(debug_screenshots_cli, cfg.debug_screenshots);
    let core = AppCore::new(cfg, !start_minimized);

    let icon = Arc::new(egui::IconData {
        rgba: build_app_icon_rgba(),
        width: 64,
        height: 64,
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("mono.cap")
            .with_icon(icon)
            .with_inner_size([540.0, 650.0])
            .with_min_inner_size([500.0, 440.0])
            .with_decorations(false)
            .with_transparent(false)
            .with_active(!start_minimized)
            .with_visible(false),
        ..Default::default()
    };

    eframe::run_native(
        "mono.cap",
        options,
        Box::new(move |cc| {
            Ok(Box::new(MonocapApp::new(
                cc,
                core,
                guard,
                start_minimized,
                screenshot_path,
            )))
        }),
    )
}
