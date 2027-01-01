//! Compact Neutral Studio UI (`mono-core`) with quick actions and persistent settings.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, FontFamily, FontId, Frame, Layout, Margin, RichText, Rounding, Sense,
    Stroke, Vec2, ViewportCommand,
};
use mono_core::theme::{active_tokens, font_mono_medium, handle_frameless_resize, ThemeSync};
use mono_core::updater::UpdaterHandle;
use mono_core::widgets::{
    mono_card, toast_overlay, update_badge_interactive, update_modal_overlay,
    update_settings_row,
};
use mono_core::win::{
    apply_dwm_style_for_theme, get_foreground_hwnd, hide_hwnd, hide_window_and_restore_focus,
    is_autostart_enabled, is_window_visible, park_hwnd_offscreen, position_hwnd_on_cursor_monitor,
    set_autostart, show_window_fullscreen_aware, wake_hidden_hwnd, MonitorTarget, RevealOptions,
    SingleInstanceGuard, WindowAnchor,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_BACK, VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN,
    VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};

use crate::audio::{list_audio_devices, AudioDeviceItem, CaptureKind};
use crate::config::{AppConfig, HotkeySpec, DISPLAY_VERSION};
use crate::display::{pick_folder_dialog, probe_hardware, DisplayTarget};
use crate::i18n::Lang;
use crate::tray::{open_path, spawn_tray_and_hotkeys, AppCore, ShotMode, UiEvent};

const AUTOSTART_NAME: &str = "monocap";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
    Overview,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RebindTarget {
    Replay,
    Region,
    Monitor,
    Window,
}

pub struct MonocapApp {
    core: Arc<AppCore>,
    _guard: Option<Arc<SingleInstanceGuard>>,
    _shutdown_listener: Option<mono_core::win::GracefulShutdownListener>,
    updater: UpdaterHandle,
    theme: ThemeSync,
    hwnd: isize,
    tab: Tab,
    gallery: crate::gallery::ClipGallery,
    draft: AppConfig,
    displays: Vec<DisplayTarget>,
    audio_outs: Vec<AudioDeviceItem>,
    audio_mics: Vec<AudioDeviceItem>,
    autostart: bool,
    rebinding: Option<RebindTarget>,
    rebind_prev_down: [bool; 256],
    toast: Option<(String, Instant)>,

    startup_stage: u8,
    hide_after_first_frame: bool,
    was_visible: bool,
    pending_reveal: bool,
    repaint_burst: u8,
    force_quit: bool,
    prev_fg_hwnd: isize,
    temp_topmost: bool,

    screenshot_path: Option<String>,
    screenshot_started: Instant,
    screenshot_requested: bool,
}

impl MonocapApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        core: Arc<AppCore>,
        guard: Option<SingleInstanceGuard>,
        start_minimized: bool,
        screenshot_path: Option<String>,
    ) -> Self {
        let theme = ThemeSync::load_and_apply(&cc.egui_ctx);

        let hwnd = cc
            .window_handle()
            .ok()
            .and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            })
            .unwrap_or(0);

        core.bind_egui(cc.egui_ctx.clone(), hwnd);

        if start_minimized {
            park_hwnd_offscreen(hwnd);
        } else {
            position_hwnd_on_cursor_monitor(hwnd);
            apply_dwm_style_for_theme(hwnd, theme.tokens.is_dark, theme.tokens.border_colorref());
        }

        if screenshot_path.is_none() {
            let _tray_thread = spawn_tray_and_hotkeys(core.clone());
        }

        let guard = guard.map(Arc::new);
        if let Some(ref g) = guard {
            let g_wait = g.clone();
            let c_wait = core.clone();
            thread::spawn(move || {
                while g_wait.wait_show_until_stopped() {
                    if c_wait.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    c_wait.push_ui(UiEvent::ShowWindow);
                }
            });
        }

        let draft = core.config.lock().map(|c| c.clone()).unwrap_or_default();
        let displays = probe_hardware().displays;
        let audio_outs = list_audio_devices(CaptureKind::Loopback);
        let audio_mics = list_audio_devices(CaptureKind::Microphone);
        let autostart = is_autostart_enabled(AUTOSTART_NAME);

        let updater = if screenshot_path.is_none() {
            let c_en = core.clone();
            let c_stop = core.clone();
            let c_vis = core.clone();
            let ctx_u = cc.egui_ctx.clone();
            UpdaterHandle::spawn(
                "panicattack123123/monocap",
                DISPLAY_VERSION,
                move || c_en.config.lock().map(|s| s.check_updates).unwrap_or(true),
                move || c_stop.stop.load(Ordering::Relaxed),
                move || {
                    if c_vis.visible.load(Ordering::Relaxed) {
                        ctx_u.request_repaint();
                    }
                },
            )
        } else {
            UpdaterHandle::disabled("panicattack123123/monocap", DISPLAY_VERSION)
        };

        let _shutdown_listener = mono_core::win::GracefulShutdownListener::spawn({
            let c_quit = core.clone();
            move || {
                c_quit.push_ui(UiEvent::Quit);
            }
        });

        Self {
            core,
            _guard: guard,
            _shutdown_listener,
            updater,
            theme,
            hwnd,
            tab: Tab::Overview,
            gallery: crate::gallery::ClipGallery::default(),
            draft,
            displays,
            audio_outs,
            audio_mics,
            autostart,
            rebinding: None,
            rebind_prev_down: [false; 256],
            toast: None,
            startup_stage: 0,
            hide_after_first_frame: start_minimized,
            was_visible: !start_minimized,
            pending_reveal: false,
            repaint_burst: 2,
            force_quit: false,
            prev_fg_hwnd: 0,
            temp_topmost: false,
            screenshot_path,
            screenshot_started: Instant::now(),
            screenshot_requested: false,
        }
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn set_visible(&mut self, ctx: &egui::Context, show: bool) {
        self.core.visible.store(show, Ordering::Relaxed);
        if show {
            self.theme.sync_now(ctx, self.hwnd);
            if !self.was_visible {
                self.was_visible = true;
                self.pending_reveal = true;
                wake_hidden_hwnd(self.hwnd);
                ctx.request_repaint();
            } else {
                let out = show_window_fullscreen_aware(
                    self.hwnd,
                    RevealOptions {
                        width_logical: 540.0,
                        height_logical: 650.0,
                        anchor: WindowAnchor::Center,
                        monitor: MonitorTarget::Cursor,
                        always_topmost: false,
                        toolwindow: false,
                    },
                );
                if out.prev_fg_hwnd != 0 {
                    self.prev_fg_hwnd = out.prev_fg_hwnd;
                }
                self.temp_topmost = out.topmost_applied;
                apply_dwm_style_for_theme(
                    self.hwnd,
                    self.theme.tokens.is_dark,
                    self.theme.tokens.border_colorref(),
                );
                self.repaint_burst = 2;
                ctx.request_repaint();
            }
        } else {
            self.gallery.suspend();
            self.was_visible = false;
            self.pending_reveal = false;
            self.repaint_burst = 0;
            self.cancel_rebind();
            let prev = std::mem::take(&mut self.prev_fg_hwnd);
            let drop_tm = std::mem::take(&mut self.temp_topmost);
            hide_window_and_restore_focus(self.hwnd, prev, drop_tm);
        }
    }

    fn quit_app(&mut self, ctx: &egui::Context) {
        self.gallery.suspend();
        self.force_quit = true;
        self.core.shutdown();
        if let Some(ref g) = self._guard {
            g.signal_waiter();
        }
        // Wait for Shell_NotifyIconW(NIM_DELETE), then exit directly so a hidden eframe/winit
        // window can never linger and hold the single-instance mutex.
        self.core.wait_tray_closed(Duration::from_millis(400));
        ctx.send_viewport_cmd(ViewportCommand::Close);
        std::process::exit(0);
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        for ev in self.core.drain_ui() {
            match ev {
                UiEvent::ToggleWindow => {
                    let open_and_focused =
                        is_window_visible(self.hwnd) && get_foreground_hwnd() == self.hwnd;
                    self.set_visible(ctx, !open_and_focused);
                }
                UiEvent::ShowWindow => self.set_visible(ctx, true),
                UiEvent::HideWindow => self.set_visible(ctx, false),
                UiEvent::PickedDir { is_clips, path } => {
                    let s = path.to_string_lossy().into_owned();
                    if is_clips {
                        self.draft.clips_dir = s;
                    } else {
                        self.draft.screenshots_dir = s;
                    }
                    self.commit_draft();
                    self.show_toast(self.draft.lang.pick("Папка обновлена", "Folder updated"));
                }
                UiEvent::Toast(msg) => self.show_toast(msg),
                UiEvent::Quit => self.quit_app(ctx),
            }
        }
    }

    fn commit_draft(&mut self) {
        self.core.apply_config(self.draft.clone());
    }

    fn cancel_rebind(&mut self) {
        if self.rebinding.take().is_some() {
            self.core.set_hotkeys_suspended(false);
        }
    }

    fn assign_hotkey(&mut self, target: RebindTarget, spec: HotkeySpec) {
        match target {
            RebindTarget::Replay => self.draft.hk_replay = spec,
            RebindTarget::Region => self.draft.hk_region = spec,
            RebindTarget::Monitor => self.draft.hk_monitor = spec,
            RebindTarget::Window => self.draft.hk_window = spec,
        }
    }

    fn handle_rebind_input(&mut self, ctx: &egui::Context) {
        let Some(target) = self.rebinding else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(16));

        let mut newly_pressed: Option<u32> = None;
        let mut esc_pressed = false;
        let mut back_pressed = false;
        unsafe {
            for vk in 0x08usize..=0xDFusize {
                let down = (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0;
                let prev = self.rebind_prev_down[vk];
                self.rebind_prev_down[vk] = down;
                if !down || prev {
                    continue;
                }
                if vk == VK_ESCAPE as usize {
                    esc_pressed = true;
                } else if vk == VK_BACK as usize {
                    back_pressed = true;
                } else if is_bindable_vk(vk as u32) && newly_pressed.is_none() {
                    newly_pressed = Some(vk as u32);
                }
            }
        }

        if esc_pressed {
            self.cancel_rebind();
            return;
        }

        if back_pressed {
            self.assign_hotkey(target, HotkeySpec::DISABLED);
            self.rebinding = None;
            self.commit_draft();
            self.core.set_hotkeys_suspended(false);
            self.show_toast(self.draft.lang.pick("Хоткей отключён", "Hotkey disabled"));
            return;
        }

        let Some(vk) = newly_pressed else {
            return;
        };

        let (ctrl, alt, shift, win) = held_modifiers();
        let spec = HotkeySpec {
            ctrl,
            alt,
            shift,
            win,
            vk,
        };

        let dup = [
            (RebindTarget::Replay, self.draft.hk_replay),
            (RebindTarget::Region, self.draft.hk_region),
            (RebindTarget::Monitor, self.draft.hk_monitor),
            (RebindTarget::Window, self.draft.hk_window),
        ]
        .iter()
        .any(|(t, s)| *t != target && s.is_enabled() && *s == spec);

        if dup {
            self.show_toast(format!(
                "{} {}",
                spec.label(),
                self.draft.lang.pick("уже занят другим действием", "is already used by another action")
            ));
            self.cancel_rebind();
            return;
        }

        self.assign_hotkey(target, spec);
        self.rebinding = None;
        self.commit_draft();
        self.core.set_hotkeys_suspended(false);
        self.show_toast(format!(
            "{}: {}",
            self.draft.lang.pick("Назначено", "Bound"),
            spec.label()
        ));
    }

    fn render_top_bar(&mut self, ctx: &egui::Context, running: bool, standby: bool, secs: usize) {
        match draw_cap_header(ctx, self.draft.lang, self.theme.tokens, running, standby, secs, self.tab, Some(&self.updater)) {
            Some(HeaderAction::ToggleReplay) => {
                self.core.toggle_replay();
                if let Ok(c) = self.core.config.lock() {
                    self.draft.replay_enabled = c.replay_enabled;
                }
            }
            Some(HeaderAction::Close) => self.set_visible(ctx, false),
            Some(HeaderAction::Navigate(t)) => {
                self.tab = t;
                self.cancel_rebind();
                if t == Tab::Settings {
                    self.gallery.suspend();
                    self.displays = probe_hardware().displays;
                    self.audio_outs = list_audio_devices(CaptureKind::Loopback);
                    self.audio_mics = list_audio_devices(CaptureKind::Microphone);
                }
            }
            None => {}
        }
    }

    fn render_overview(&mut self, ui: &mut egui::Ui) {
        let l = self.draft.lang;
        let (has_ff, st) = self.core.replay_status();
        let cfg = self.core.config.lock().map(|c| c.clone()).unwrap_or_default();
        let dl_stage = self.core.ffmpeg_download_stage.lock().ok().and_then(|s| s.clone());
        for action in draw_overview_controls(ui, l, &cfg, has_ff, &st, dl_stage) {
            match action {
                OverviewAction::DownloadFfmpeg => self.core.download_ffmpeg_async(),
                OverviewAction::SaveReplay => self.core.trigger_save_replay(),
                OverviewAction::ToggleReplay => {
                    self.core.toggle_replay();
                    if let Ok(c) = self.core.config.lock() { self.draft.replay_enabled = c.replay_enabled; }
                }
                OverviewAction::ToggleEco => {
                    self.core.toggle_eco_mode();
                    if let Ok(c) = self.core.config.lock() { self.draft.replay_eco_fullscreen_only = c.replay_eco_fullscreen_only; }
                }
                OverviewAction::OpenClipsFolder => open_path(&cfg.clips_path()),
                OverviewAction::OpenScreenshotsFolder => open_path(&cfg.screenshots_path()),
                OverviewAction::Screenshot(mode) => self.core.trigger_shot(mode, true),
            }
        }
        let items: Vec<_> = self.core.recent.lock().map(|r| r.iter().cloned().collect()).unwrap_or_default();
        self.gallery.show_recent(ui, &cfg.clips_path(), &items, l);
    }

    fn render_settings(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let mut changed = false;
        let l = self.draft.lang;
        let th = self.theme.tokens;

        // Replay settings
        mono_card(ui, |ui| {
            ui.label(
                RichText::new(l.pick("ОТКАТЫ (NVENC HEVC)", "REPLAY (NVENC HEVC)"))
                    .font(FontId::new(10.5, FontFamily::Monospace))
                    .color(th.muted),
            );
            ui.add_space(8.0);

            setting_row(ui, l.pick("Длина буфера", "Buffer length"), |ui| {
                let sec_u = l.pick("с", "s");
                for secs in [30u32, 60, 90, 120] {
                    if choice_pill(ui, &format!("{secs}{sec_u}"), self.draft.buffer_secs == secs) {
                        self.draft.buffer_secs = secs;
                        changed = true;
                    }
                }
            });

            setting_row(ui, l.pick("Качество (CQP)", "Quality (CQP)"), |ui| {
                for qp in [16u8, 18, 20, 23] {
                    if choice_pill(ui, &qp.to_string(), self.draft.cqp == qp) {
                        self.draft.cqp = qp;
                        changed = true;
                    }
                }
            });

            setting_row(ui, l.pick("Частота кадров", "Frame rate"), |ui| {
                for fps in [30u32, 60] {
                    if choice_pill(ui, &format!("{fps} fps"), self.draft.fps == fps) {
                        self.draft.fps = fps;
                        changed = true;
                    }
                }
            });

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(l.pick("Монитор для отката", "Capture display"))
                        .font(FontId::new(12.0, FontFamily::Proportional))
                        .color(th.muted),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(secondary_btn(ui.ctx(), "↻", 22.0))
                        .on_hover_text(l.pick("Обновить список мониторов", "Refresh displays"))
                        .clicked()
                    {
                        self.displays = probe_hardware().displays;
                    }
                });
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if choice_pill(
                    ui,
                    l.pick("Авто (основной)", "Auto (primary)"),
                    self.draft.display_name.is_empty(),
                ) {
                    self.draft.display_name.clear();
                    changed = true;
                }
                for (i, d) in self.displays.iter().enumerate() {
                    let sel = self.draft.display_name == d.device_name;
                    if choice_pill(ui, &d.label(i, l), sel) {
                        self.draft.display_name = d.device_name.clone();
                        changed = true;
                    }
                }
            });

            ui.add_space(4.0);
            if ui
                .checkbox(
                    &mut self.draft.record_mic,
                    RichText::new(self.draft.lang.pick(
                        "Записывать микрофон (3 дорожки: All / Games / Mic)",
                        "Record microphone (3 tracks: All / Games / Mic)",
                    ))
                    .font(FontId::new(12.0, FontFamily::Proportional))
                    .color(th.text),
                )
                .changed()
            {
                changed = true;
            }

            let l = self.draft.lang;
            let default_lbl = l.pick("По умолчанию", "System default");

            // WASAPI output & mic device pickers
            ui.add_space(4.0);
            setting_row(ui, l.pick("Звук ПК (вывод)", "Desktop audio"), |ui| {
                let sel_name = self
                    .audio_outs
                    .iter()
                    .find(|d| d.id == self.draft.audio_out_id)
                    .map(|d| d.name.as_str())
                    .unwrap_or(default_lbl);
                egui::ComboBox::from_id_salt("monocap_audio_out")
                    .width(230.0)
                    .selected_text(truncate_label(sel_name, 30))
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(self.draft.audio_out_id.is_empty(), default_lbl)
                            .clicked()
                        {
                            self.draft.audio_out_id.clear();
                            changed = true;
                        }
                        for d in &self.audio_outs {
                            if ui
                                .selectable_label(self.draft.audio_out_id == d.id, &d.name)
                                .clicked()
                            {
                                self.draft.audio_out_id = d.id.clone();
                                changed = true;
                            }
                        }
                    });
            });

            if self.draft.record_mic {
                setting_row(ui, l.pick("Микрофон", "Microphone"), |ui| {
                    let sel_name = self
                        .audio_mics
                        .iter()
                        .find(|d| d.id == self.draft.audio_mic_id)
                        .map(|d| d.name.as_str())
                        .unwrap_or(default_lbl);
                    egui::ComboBox::from_id_salt("monocap_audio_mic")
                        .width(230.0)
                        .selected_text(truncate_label(sel_name, 30))
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(self.draft.audio_mic_id.is_empty(), default_lbl)
                                .clicked()
                            {
                                self.draft.audio_mic_id.clear();
                                changed = true;
                            }
                            for d in &self.audio_mics {
                                if ui
                                    .selectable_label(self.draft.audio_mic_id == d.id, &d.name)
                                    .clicked()
                                {
                                    self.draft.audio_mic_id = d.id.clone();
                                    changed = true;
                                }
                            }
                        });
                });

                setting_row(ui, l.pick("Громкость микрофона", "Mic gain"), |ui| {
                    for pct in [200u16, 150, 100, 50] {
                        if choice_pill(ui, &format!("{pct}%"), self.draft.mic_gain_pct == pct) {
                            self.draft.mic_gain_pct = pct;
                            changed = true;
                        }
                    }
                });
            }

            ui.add_space(4.0);
            if ui
                .checkbox(
                    &mut self.draft.replay_eco_fullscreen_only,
                    RichText::new(l.pick(
                        "Эко-режим: записывать только в играх / fullscreen (GPU 0% на рабочем столе)",
                        "Eco mode: record only in games / fullscreen (0% GPU on desktop)",
                    ))
                    .font(FontId::new(12.0, FontFamily::Proportional))
                    .color(th.text),
                )
                .changed()
            {
                changed = true;
            }

            ui.add_space(4.0);
            if ui
                .checkbox(
                    &mut self.draft.stretch_16_9,
                    RichText::new(l.pick(
                        "Растянуть 4:3 до 16:9 (Discord/Telegram; откл. 0-copy)",
                        "Stretch 4:3 to 16:9 (Discord/Telegram; disables 0-copy)",
                    ))
                    .font(FontId::new(12.0, FontFamily::Proportional))
                    .color(th.text),
                )
                .changed()
            {
                changed = true;
            }

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(l.pick("Пауза вне игры (.exe):", "Pause outside game (.exe):"))
                        .font(FontId::new(12.0, FontFamily::Proportional))
                        .color(th.muted),
                );
                let te = ui.add(
                    egui::TextEdit::singleline(&mut self.draft.privacy_target_exe)
                        .hint_text(l.pick("напр. r5apex.exe", "e.g. r5apex.exe"))
                        .font(FontId::new(11.5, FontFamily::Monospace))
                        .desired_width((ui.available_width() - 160.0).max(110.0)),
                );
                if te.lost_focus() {
                    changed = true;
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(l.pick("Папка:", "Folder:"))
                        .font(FontId::new(12.0, FontFamily::Proportional))
                        .color(th.muted),
                );
                let te = ui.add(
                    egui::TextEdit::singleline(&mut self.draft.clips_dir)
                        .font(FontId::new(11.5, FontFamily::Monospace))
                        .desired_width((ui.available_width() - 142.0).max(120.0)),
                );
                if te.lost_focus() {
                    changed = true;
                }
                if ui.add(secondary_btn(ui.ctx(), l.pick("Обзор…", "Browse…"), 24.0)).clicked() {
                    let core = self.core.clone();
                    thread::spawn(move || {
                        if let Some(path) = pick_folder_dialog() {
                            core.push_ui(UiEvent::PickedDir { is_clips: true, path });
                        }
                    });
                }
                if ui.add(secondary_btn(ui.ctx(), l.pick("Открыть", "Open"), 24.0)).clicked() {
                    open_path(&self.draft.clips_path());
                }
            });
        });

        ui.add_space(10.0);

        // Screenshot settings
        mono_card(ui, |ui| {
            ui.label(
                RichText::new(l.pick("СКРИНШОТЫ", "SCREENSHOTS"))
                    .font(FontId::new(10.5, FontFamily::Monospace))
                    .color(th.muted),
            );
            ui.add_space(6.0);

            if ui
                .checkbox(
                    &mut self.draft.save_png,
                    RichText::new(l.pick(
                        "Сохранять PNG на диск (иначе только буфер обмена)",
                        "Save PNG to disk (otherwise clipboard only)",
                    ))
                    .font(FontId::new(12.0, FontFamily::Proportional))
                    .color(th.text),
                )
                .changed()
            {
                changed = true;
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(l.pick("Папка:", "Folder:"))
                        .font(FontId::new(12.0, FontFamily::Proportional))
                        .color(th.muted),
                );
                let te = ui.add(
                    egui::TextEdit::singleline(&mut self.draft.screenshots_dir)
                        .font(FontId::new(11.5, FontFamily::Monospace))
                        .desired_width((ui.available_width() - 142.0).max(120.0)),
                );
                if te.lost_focus() {
                    changed = true;
                }
                if ui.add(secondary_btn(ui.ctx(), l.pick("Обзор…", "Browse…"), 24.0)).clicked() {
                    let core = self.core.clone();
                    thread::spawn(move || {
                        if let Some(path) = pick_folder_dialog() {
                            core.push_ui(UiEvent::PickedDir {
                                is_clips: false,
                                path,
                            });
                        }
                    });
                }
                if ui.add(secondary_btn(ui.ctx(), l.pick("Открыть", "Open"), 24.0)).clicked() {
                    open_path(&self.draft.screenshots_path());
                }
            });
        });

        ui.add_space(10.0);

        // Hotkeys & system
        mono_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(l.pick("ХОТКЕИ И СИСТЕМА", "HOTKEYS & SYSTEM"))
                        .font(FontId::new(10.5, FontFamily::Monospace))
                        .color(th.muted),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(secondary_btn(ui.ctx(), l.pick("Сбросить", "Reset"), 20.0)).clicked() {
                        self.draft.reset_hotkeys();
                        self.cancel_rebind();
                        changed = true;
                    }
                });
            });
            ui.add_space(6.0);

            let hk_rows = [
                (l.pick("Сохранить откат", "Save replay"), RebindTarget::Replay, self.draft.hk_replay),
                (l.pick("Скрин области", "Region screenshot"), RebindTarget::Region, self.draft.hk_region),
                (l.pick("Скрин монитора", "Monitor screenshot"), RebindTarget::Monitor, self.draft.hk_monitor),
                (l.pick("Скрин окна", "Window screenshot"), RebindTarget::Window, self.draft.hk_window),
            ];
            for (name, target, spec) in hk_rows {
                let waiting = self.rebinding == Some(target);
                let label = if spec.is_enabled() {
                    spec.label()
                } else {
                    l.pick("Выкл", "Off").to_string()
                };
                setting_row(ui, name, |ui| {
                    if spec.is_enabled() && !waiting {
                        if ui
                            .add(secondary_btn(ui.ctx(), "×", 24.0))
                            .on_hover_text(l.pick("Отключить хоткей", "Disable hotkey"))
                            .clicked()
                        {
                            self.assign_hotkey(target, HotkeySpec::DISABLED);
                            changed = true;
                        }
                    }
                    let text = if waiting {
                        let mods = held_modifiers_label();
                        if mods.is_empty() {
                            l.pick(
                                "Нажми клавишу… (Backspace — выкл)",
                                "Press a key… (Backspace — off)",
                            )
                            .to_string()
                        } else {
                            format!("{mods}+…")
                        }
                    } else {
                        label
                    };
                    let resp = choice_pill_resp(ui, &text, waiting).on_hover_text(l.pick(
                        "Кликни для переназначения · Backspace — выкл · Esc — отмена",
                        "Click to rebind · Backspace — off · Esc — cancel",
                    ));
                    if resp.clicked() {
                        if waiting {
                            self.cancel_rebind();
                        } else {
                            unsafe {
                                for vk in 0..256usize {
                                    self.rebind_prev_down[vk] =
                                        (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0;
                                }
                            }
                            self.rebinding = Some(target);
                            self.core.set_hotkeys_suspended(true);
                        }
                    }
                });
            }

            let busy: Vec<String> = self
                .core
                .busy_hotkeys
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            if !busy.is_empty() {
                let l = self.draft.lang;
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        l.pick(
                            "Заняты другой программой (хук-фоллбэк, без admin-окон)",
                            "Busy in another app (hook fallback, no elevated windows)",
                        ),
                        busy.join(", ")
                    ))
                    .font(FontId::new(10.5, FontFamily::Monospace))
                    .color(th.warn),
                );
                if busy
                    .iter()
                    .any(|b| b.eq_ignore_ascii_case("Win+Shift+S") || b.eq_ignore_ascii_case("PrintScreen"))
                {
                    ui.label(
                        RichText::new(l.pick(
                            "Подсказка: хоткей занят Windows Snipping Tool — работает через хук (блокируется UIPI поверх Диспетчера задач и admin-игр). Кликни выше, чтобы переназначить",
                            "Tip: reserved by Windows Snipping Tool — running via hook fallback (blocked by UIPI over Task Manager / admin games). Click above to rebind",
                        ))
                        .font(FontId::new(10.5, FontFamily::Proportional))
                        .color(th.muted),
                    );
                }
            }

            let l = self.draft.lang;
            ui.add_space(8.0);
            setting_row(ui, l.pick("Язык / Language", "Language"), |ui| {
                for lang in Lang::ALL {
                    if choice_pill(ui, lang.display_name(), self.draft.lang == lang) {
                        self.draft.lang = lang;
                        changed = true;
                    }
                }
            });

            if ui
                .checkbox(
                    &mut self.draft.save_sound,
                    RichText::new(l.pick(
                        "Тихий звук при сохранении отката",
                        "Play soft chime when replay is saved",
                    ))
                    .font(FontId::new(12.0, FontFamily::Proportional))
                    .color(th.text),
                )
                .changed()
            {
                changed = true;
            }
            ui.add_enabled_ui(self.draft.save_sound, |ui| {
                setting_row(
                    ui,
                    l.pick("Громкость звука", "Chime volume"),
                    |ui| {
                        let sl = ui.add(
                            egui::Slider::new(&mut self.draft.save_chime_volume, 0.0..=1.0)
                                .custom_formatter(|v, _| format!("{}%", (v * 100.0).round() as u8)),
                        );
                        if sl.changed() {
                            changed = true;
                        }
                    },
                );
            });
            if ui
                .checkbox(
                    &mut self.autostart,
                    RichText::new(l.pick(
                        "Запускать вместе с Windows (свёрнутым в трей)",
                        "Start with Windows (minimized to tray)",
                    ))
                    .font(FontId::new(12.0, FontFamily::Proportional))
                    .color(th.text),
                )
                .changed()
            {
                match set_autostart(AUTOSTART_NAME, self.autostart) {
                    Ok(()) => self.show_toast(if self.autostart {
                        l.pick("Автозапуск включён", "Autostart enabled")
                    } else {
                        l.pick("Автозапуск выключен", "Autostart disabled")
                    }),
                    Err(e) => {
                        self.autostart = is_autostart_enabled(AUTOSTART_NAME);
                        self.show_toast(format!("{}: {e}", l.pick("Ошибка автозапуска", "Autostart error")));
                    }
                }
            }

            if ui
                .checkbox(
                    &mut self.draft.notifications,
                    RichText::new(l.pick("Тихие уведомления в трее", "Silent tray notifications"))
                        .font(FontId::new(12.0, FontFamily::Proportional))
                        .color(th.text),
                )
                .changed()
            {
                changed = true;
            }

            if ui
                .checkbox(
                    &mut self.draft.check_updates,
                    RichText::new(l.pick(
                        "Проверять обновления (GitHub Releases)",
                        "Check for updates (GitHub Releases)",
                    ))
                    .font(FontId::new(12.0, FontFamily::Proportional))
                    .color(th.text),
                )
                .changed()
            {
                changed = true;
            }

            ui.add_space(6.0);
            update_settings_row(ui, &self.updater, l == Lang::Ru);

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .add(secondary_btn(
                        ui.ctx(),
                        l.pick("Открыть config.json", "Open config.json"),
                        26.0,
                    ))
                    .clicked()
                {
                    let p = AppConfig::config_path();
                    if let Some(dir) = p.parent() {
                        open_path(dir);
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(secondary_btn(
                            ui.ctx(),
                            l.pick("Выйти из mono.cap", "Quit mono.cap"),
                            26.0,
                        ))
                        .clicked()
                    {
                        self.quit_app(ctx);
                    }
                });
            });
        });

        if changed {
            self.commit_draft();
        }
    }
}

impl eframe::App for MonocapApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.theme.tokens.clear_color()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events(ctx);

        if let Some(ref shot_path) = self.screenshot_path.clone() {
            let captured = ctx.input(|i| {
                i.events.iter().find_map(|ev| match ev {
                    egui::Event::Screenshot { image, .. } => Some(image.clone()),
                    _ => None,
                })
            });
            if let Some(img) = captured {
                save_egui_screenshot_png(&img, shot_path);
                self.quit_app(ctx);
                return;
            }
            if !self.screenshot_requested && self.screenshot_started.elapsed() >= Duration::from_millis(350) {
                self.screenshot_requested = true;
                ctx.send_viewport_cmd(ViewportCommand::Screenshot);
            }
        }

        if ctx.input(|i| i.viewport().close_requested()) && !self.force_quit {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.set_visible(ctx, false);
        }

        let mut is_vis = self.core.visible.load(Ordering::Relaxed);

        // Two-frame reveal avoids flashing a stale OpenGL back-buffer when reopening from tray.
        if self.startup_stage >= 2 {
            if is_vis && !self.was_visible {
                self.was_visible = true;
                self.pending_reveal = true;
            } else if !is_vis && self.was_visible {
                self.was_visible = false;
                self.pending_reveal = false;
                self.repaint_burst = 0;
                let prev = std::mem::take(&mut self.prev_fg_hwnd);
                let drop_tm = std::mem::take(&mut self.temp_topmost);
                hide_window_and_restore_focus(self.hwnd, prev, drop_tm);
            } else if self.pending_reveal && is_vis {
                self.pending_reveal = false;
                self.theme.sync_now(ctx, self.hwnd);
                let out = show_window_fullscreen_aware(
                    self.hwnd,
                    RevealOptions {
                        width_logical: 540.0,
                        height_logical: 650.0,
                        anchor: WindowAnchor::Center,
                        monitor: MonitorTarget::Cursor,
                        always_topmost: false,
                        toolwindow: false,
                    },
                );
                if out.prev_fg_hwnd != 0 {
                    self.prev_fg_hwnd = out.prev_fg_hwnd;
                }
                self.temp_topmost = out.topmost_applied;
                apply_dwm_style_for_theme(
                    self.hwnd,
                    self.theme.tokens.is_dark,
                    self.theme.tokens.border_colorref(),
                );
                self.repaint_burst = 3;
            }
        }

        // Frame 0 always renders once (even when --minimized, parked offscreen with active=false)
        // so GL swapchain is valid without stealing focus or desyncing winit's VISIBLE flag.
        let mut force_render = false;
        if self.startup_stage == 0 {
            force_render = true;
            self.startup_stage = 1;
            if self.hide_after_first_frame {
                self.was_visible = false;
                self.core.visible.store(false, Ordering::Relaxed);
                is_vis = false;
                ctx.request_repaint();
            }
        } else if self.startup_stage == 1 {
            self.startup_stage = 2;
            if self.hide_after_first_frame {
                self.hide_after_first_frame = false;
                self.was_visible = false;
                self.core.visible.store(false, Ordering::Relaxed);
                hide_hwnd(self.hwnd);
                return;
            }
            self.theme.sync_now(ctx, self.hwnd);
            let out = show_window_fullscreen_aware(
                self.hwnd,
                RevealOptions {
                    width_logical: 540.0,
                    height_logical: 650.0,
                    anchor: WindowAnchor::Center,
                    monitor: MonitorTarget::Cursor,
                    always_topmost: false,
                    toolwindow: false,
                },
            );
            if out.prev_fg_hwnd != 0 {
                self.prev_fg_hwnd = out.prev_fg_hwnd;
            }
            self.temp_topmost = out.topmost_applied;
            apply_dwm_style_for_theme(
                self.hwnd,
                self.theme.tokens.is_dark,
                self.theme.tokens.border_colorref(),
            );
            self.repaint_burst = 2;
        }

        if !is_vis { self.gallery.suspend(); }
        if !is_vis && !force_render {
            return;
        }

        if is_vis {
            self.theme.poll(ctx, self.hwnd);
            if self.rebinding.is_none()
                && !ctx.wants_keyboard_input()
                && !self.updater.snapshot().modal_open
                && ctx.input(|i| i.key_pressed(egui::Key::Escape))
            {
                self.set_visible(ctx, false);
                return;
            }
        }

        handle_frameless_resize(ctx);
        self.handle_rebind_input(ctx);

        let (_, st) = self.core.replay_status();
        self.render_top_bar(ctx, st.running, st.standby, st.seconds);

        egui::CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(self.theme.tokens.bg)
                    .inner_margin(Margin::symmetric(14.0, 12.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.tab {
                        Tab::Overview => self.render_overview(ui),
                        Tab::Settings => self.render_settings(ctx, ui),
                    });
            });

        if let Some((msg, at)) = &self.toast {
            if at.elapsed() < Duration::from_secs(3) {
                toast_overlay(ctx, "monocap_toast", msg);
            } else {
                self.toast = None;
            }
        }

        let mut restart_for_update = false;
        let is_ru = self.core.lang() == Lang::Ru;
        update_modal_overlay(ctx, &self.updater, "mono.cap", is_ru, || {
            restart_for_update = true;
        });
        if restart_for_update {
            self.quit_app(ctx);
            return;
        }

        if self.repaint_burst > 0 {
            self.repaint_burst -= 1;
            ctx.request_repaint();
        } else if self.pending_reveal || self.startup_stage < 2 || self.screenshot_path.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if is_vis && is_window_visible(self.hwnd) {
            let dl_active = self
                .core
                .ffmpeg_download_stage
                .lock()
                .ok()
                .is_some_and(|s| s.is_some());
            let interval = if self.rebinding.is_some() {
                Duration::from_millis(16)
            } else if self.toast.is_some() {
                Duration::from_millis(350)
            } else if st.running || st.saving || dl_active {
                Duration::from_millis(1000)
            } else {
                Duration::from_millis(2000)
            };
            ctx.request_repaint_after(interval);
        }
    }
}

fn setting_row(ui: &mut egui::Ui, label: &str, right: impl FnOnce(&mut egui::Ui)) {
    let th = active_tokens(ui.ctx());
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(label)
                .font(FontId::new(12.0, FontFamily::Proportional))
                .color(th.muted),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), right);
    });
    ui.add_space(4.0);
}

fn choice_pill_resp(ui: &mut egui::Ui, text: &str, selected: bool) -> egui::Response {
    let th = active_tokens(ui.ctx());
    let btn = egui::Button::new(
        RichText::new(text)
            .font(FontId::new(11.0, FontFamily::Monospace))
            .color(if selected { th.accent_fg } else { th.text }),
    )
    .fill(if selected { th.accent } else { th.surface })
    .stroke(Stroke::new(
        1.0_f32,
        if selected { th.accent } else { th.border },
    ))
    .rounding(Rounding::same(th.radius_control))
    .min_size(Vec2::new(0.0, 24.0));
    ui.add(btn)
}

fn choice_pill(ui: &mut egui::Ui, text: &str, selected: bool) -> bool {
    choice_pill_resp(ui, text, selected).clicked()
}

fn held_modifiers() -> (bool, bool, bool, bool) {
    unsafe {
        let down = |k: u16| (GetAsyncKeyState(k as i32) as u16 & 0x8000) != 0;
        (
            down(VK_CONTROL) || down(VK_LCONTROL) || down(VK_RCONTROL),
            down(VK_MENU) || down(VK_LMENU) || down(VK_RMENU),
            down(VK_SHIFT) || down(VK_LSHIFT) || down(VK_RSHIFT),
            down(VK_LWIN) || down(VK_RWIN),
        )
    }
}

fn held_modifiers_label() -> String {
    let (ctrl, alt, shift, win) = held_modifiers();
    let mut parts = Vec::new();
    if win {
        parts.push("Win");
    }
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    parts.join("+")
}

pub(crate) enum HeaderAction { ToggleReplay, Close, Navigate(Tab) }

// Keep this exclusion in sync with mono_core::theme::handle_frameless_resize:
// the six logical points around the client edge belong to resize, not move.
const TITLEBAR_RESIZE_BORDER: f32 = 6.0;

fn titlebar_drag_hit(
    screen: egui::Rect, titlebar: egui::Rect, controls: &[egui::Rect],
    pos: egui::Pos2, interaction_radius: f32,
) -> bool {
    screen.shrink(TITLEBAR_RESIZE_BORDER).contains(pos)
        && titlebar.contains(pos)
        && !controls.iter().any(|rect| rect.expand(interaction_radius).contains(pos))
}

pub(crate) fn draw_cap_header(
    ctx: &egui::Context, l: Lang, th: mono_core::theme::ThemeTokens,
    running: bool, standby: bool, secs: usize, tab: Tab,
    updater: Option<&UpdaterHandle>,
) -> Option<HeaderAction> {
    let mut action = None;
    let mut controls = Vec::with_capacity(5);
        let dot_col = if running && !standby {
            th.ok
        } else if running && standby {
            th.warn
        } else {
            th.muted
        };

        let panel = egui::TopBottomPanel::top("monocap_top")
            .frame(
                Frame::none()
                    .fill(th.bg)
                    .inner_margin(Margin::symmetric(16.0, 10.0))
                    .stroke(Stroke::new(1.0_f32, th.border)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.horizontal(|ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                            ui.painter()
                                .circle_filled(rect.center(), 3.5, dot_col);
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("mono.cap")
                                    .font(font_mono_medium(15.0))
                                    .color(th.text),
                            );
                        });

                    ui.add_space(6.0);

                    let pill = if running && standby {
                        if secs > 0 {
                            format!("ECO · {secs}{}", l.pick("с", "s"))
                        } else {
                            "ECO".to_string()
                        }
                    } else if running {
                        format!("ON · {secs}{}", l.pick("с", "s"))
                    } else {
                        "OFF".to_string()
                    };
                    let status = ui
                        .add(
                            egui::Button::new(
                                RichText::new(pill)
                                    .font(FontId::new(10.5, FontFamily::Monospace))
                                    .color(if running { dot_col } else { th.muted }),
                            )
                            .fill(th.surface)
                            .stroke(Stroke::new(
                                1.0_f32,
                                if running { dot_col.gamma_multiply(0.5) } else { th.border },
                            ))
                            .rounding(Rounding::same(th.radius_control))
                            .min_size(Vec2::new(0.0, 24.0)),
                        )
                        .on_hover_text(l.pick("Вкл / выкл буфер отката", "Toggle replay buffer"));
                    controls.push(status.rect);
                    if status.clicked() {
                        action = Some(HeaderAction::ToggleReplay);
                    }

                    if let Some(updater) = updater {
                        // This existing widget conditionally adds a button and
                        // returns no response. Measure the consumed row interval
                        // (without wrapping it or changing its layout).
                        let start = ui.next_widget_position().x;
                        update_badge_interactive(ui, updater, l == Lang::Ru, 24.0);
                        let end = ui.next_widget_position().x;
                        if end > start {
                            let row = ui.min_rect();
                            controls.push(egui::Rect::from_min_max(
                                egui::pos2(start, row.top()),
                                egui::pos2((end - ui.spacing().item_spacing.x).max(start), row.bottom()),
                            ));
                        }
                    } else {
                        mono_core::widgets::mini_tag(ui, "TEST");
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let close = ui
                            .add(
                                egui::Button::new(
                                    RichText::new("×")
                                        .font(FontId::new(15.0, FontFamily::Monospace))
                                        .color(th.muted),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::NONE)
                                .min_size(Vec2::splat(24.0)),
                            )
                            .on_hover_text(l.pick("Свернуть в трей", "Minimize to tray"));
                        controls.push(close.rect);
                        if close.clicked() {
                            action = Some(HeaderAction::Close);
                        }

                        ui.add_space(4.0);

                        for (t, label) in [
                            (Tab::Settings, l.pick("Настройки", "Settings")),
                            (Tab::Overview, l.pick("Обзор", "Overview")),
                        ] {
                            let active = tab == t;
                            let response = ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(label)
                                            .font(FontId::new(12.0, FontFamily::Proportional))
                                            .color(if active { th.accent_fg } else { th.muted }),
                                    )
                                    .fill(if active { th.accent } else { Color32::TRANSPARENT })
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if active { th.accent } else { Color32::TRANSPARENT },
                                    ))
                                    .rounding(Rounding::same(th.radius_control))
                                    .min_size(Vec2::new(0.0, 24.0)),
                                );
                            controls.push(response.rect);
                            if response.clicked() {
                                action = Some(HeaderAction::Navigate(t));
                            }
                        }
                    });
                });
            });

    // Native StartDrag must be sent on the actual mouse-down frame, not
    // after egui's drag threshold. In particular, do not move on a press
    // that started over a button, popup/modal, content, or resize border.
    let pressed = ctx.input(|i| {
        if i.pointer.primary_pressed() && i.pointer.primary_down() {
            i.pointer.press_origin()
        } else {
            None
        }
    });
    let modal_open = updater.is_some_and(|u| u.snapshot().modal_open);
    if let Some(pos) = pressed {
        let unobstructed = ctx.layer_id_at(pos).is_none_or(|layer| layer == panel.response.layer_id);
        if !modal_open && unobstructed && titlebar_drag_hit(
            ctx.screen_rect(), panel.response.rect, &controls, pos, ctx.style().interaction.interact_radius,
        ) {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
    }
    action
}


#[cfg(test)]
mod titlebar_drag_tests {
    use super::*;
    use egui::{pos2, Rect, RawInput, Event, PointerButton, Modifiers, ViewportId};

    #[test]
    fn drag_geometry_excludes_controls_and_resize_edges() {
        let screen = Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(540.0, 650.0));
        let header = Rect::from_min_max(pos2(0.0, 0.0), pos2(540.0, 44.0));
        let controls = [
            Rect::from_min_max(pos2(123.0, 10.0), pos2(181.0, 34.0)), // toggle
            Rect::from_min_max(pos2(187.0, 10.0), pos2(223.0, 34.0)), // updater
            Rect::from_min_max(pos2(360.0, 10.0), pos2(411.0, 34.0)), // Overview
            Rect::from_min_max(pos2(420.0, 10.0), pos2(491.0, 34.0)), // Settings
            Rect::from_min_max(pos2(500.0, 10.0), pos2(524.0, 34.0)), // Close
        ];
        for point in [pos2(70.0, 20.0), pos2(270.0, 20.0), pos2(270.0, 8.0), pos2(10.0, 36.0)] {
            assert!(titlebar_drag_hit(screen, header, &controls, point, 5.0), "free header point {point:?}");
        }
        for point in [pos2(150.0, 22.0), pos2(205.0, 22.0), pos2(385.0, 22.0), pos2(450.0, 22.0),
            pos2(512.0, 22.0), pos2(356.0, 22.0), pos2(270.0, 3.0),
            pos2(3.0, 22.0), pos2(538.0, 22.0), pos2(270.0, 45.0)] {
            assert!(!titlebar_drag_hit(screen, header, &controls, point, 5.0), "excluded point {point:?}");
        }
    }

    fn header_frame(ctx: &egui::Context, l: Lang, scale: f32, event: Option<(egui::Pos2, bool)>)
        -> (bool, bool, Option<HeaderAction>) {
        let mut input = RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(540.0, 650.0))), ..Default::default() };
        input.viewports.get_mut(&ViewportId::ROOT).unwrap().native_pixels_per_point = Some(scale);
        if let Some((pos, pressed)) = event {
            input.events.push(Event::PointerMoved(pos));
            input.events.push(Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE });
        }
        let mut action = None;
        let output = ctx.run(input, |ctx| {
            handle_frameless_resize(ctx);
            action = draw_cap_header(ctx, l, active_tokens(ctx), true, false, 60, Tab::Overview, None);
        });
        let commands = &output.viewport_output[&ViewportId::ROOT].commands;
        (commands.iter().any(|c| matches!(c, ViewportCommand::StartDrag)),
         commands.iter().any(|c| matches!(c, ViewportCommand::BeginResize(_))),
         action)
    }

    #[test]
    fn titlebar_emits_native_drag_immediately_only_for_free_points() {
        for (l, scale) in [(Lang::Ru, 1.0), (Lang::En, 1.5), (Lang::Ru, 2.0)] {
            for (p, drag, resize) in [
                (pos2(68.0, 22.0), true, false),  // logo
                (pos2(270.0, 22.0), true, false), // entire central gap
                (pos2(270.0, 8.0), true, false),  // upper free padding
                (pos2(150.0, 22.0), false, false), // replay toggle
                (pos2(385.0, 22.0), false, false), // Overview
                (pos2(450.0, 22.0), false, false), // Settings
                (pos2(512.0, 22.0), false, false), // Close
                (pos2(270.0, 3.0), false, true), // resize top
                (pos2(3.0, 22.0), false, true),  // resize left
                (pos2(270.0, 80.0), false, false), // content
            ] {
                let ctx = egui::Context::default();
                mono_core::theme::init_suite_theme(&ctx, &mono_core::theme::ThemeConfig::default());
                header_frame(&ctx, l, scale, None);
                let (actual_drag, actual_resize, action) = header_frame(&ctx, l, scale, Some((p, true)));
                assert_eq!(actual_drag, drag, "drag at {p:?}, scale {scale}");
                assert_eq!(actual_resize, resize, "resize at {p:?}, scale {scale}");
                assert!(action.is_none(), "buttons activate only on release");
                // Holding/releasing must not start another native move.
                assert!(!header_frame(&ctx, l, scale, None).0);
                assert!(!header_frame(&ctx, l, scale, Some((p, false))).0);
            }
        }
    }

    #[test]
    fn titlebar_controls_still_click_without_moving_window() {
        let ctx = egui::Context::default();
        mono_core::theme::init_suite_theme(&ctx, &mono_core::theme::ThemeConfig::default());
        let l = Lang::Ru;
        header_frame(&ctx, l, 1.0, None);
        for (point, expected) in [(pos2(150.0,22.0), HeaderAction::ToggleReplay),
            (pos2(450.0,22.0), HeaderAction::Navigate(Tab::Settings)),
            (pos2(512.0,22.0), HeaderAction::Close)] {
            let press = header_frame(&ctx, l, 1.0, Some((point, true)));
            assert!(!press.0 && press.2.is_none());
            let release = header_frame(&ctx, l, 1.0, Some((point, false)));
            assert!(!release.0);
            match (release.2, expected) {
                (Some(HeaderAction::ToggleReplay), HeaderAction::ToggleReplay)
                | (Some(HeaderAction::Navigate(Tab::Settings)), HeaderAction::Navigate(Tab::Settings))
                | (Some(HeaderAction::Close), HeaderAction::Close) => {},
                _ => panic!("missing click at {point:?}"),
            }
        }
    }
}

pub(crate) enum OverviewAction {
    DownloadFfmpeg, SaveReplay, ToggleReplay, ToggleEco,
    OpenClipsFolder, OpenScreenshotsFolder, Screenshot(ShotMode),
}

pub(crate) fn draw_overview_controls(
    ui: &mut egui::Ui, l: Lang, cfg: &AppConfig,
    has_ff: bool, st: &crate::replay::ReplayStatus, dl_stage: Option<String>,
) -> Vec<OverviewAction> {
    let th = active_tokens(ui.ctx());
    let mut actions = Vec::new();
        // Card 1: Replay buffer
        mono_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(l.pick("ОТКАТЫ", "INSTANT REPLAY"))
                        .font(FontId::new(10.5, FontFamily::Monospace))
                        .color(th.muted),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let tracks = if cfg.record_mic {
                        l.pick("3 дорожки", "3 tracks")
                    } else {
                        l.pick("1 дорожка", "1 track")
                    };
                    ui.label(
                        RichText::new(format!(
                            "{} · CQP {} · {} fps · {}",
                            st.encoder_label, cfg.cqp, cfg.fps, tracks
                        ))
                        .font(FontId::new(10.5, FontFamily::Monospace))
                        .color(th.muted),
                    );
                });
            });
            ui.add_space(6.0);

            let mb = st.bytes as f64 / (1024.0 * 1024.0);
            let status_text = if let Some(ref stage) = dl_stage {
                stage.clone()
            } else if !has_ff {
                l.pick(
                    "ffmpeg.exe не найден (нужен только для откатов)",
                    "ffmpeg.exe not found (required for replays only)",
                )
                .to_string()
            } else if st.saving {
                l.pick("Сохранение отката…", "Saving replay…").to_string()
            } else if st.running {
                if st.standby {
                    let target = cfg.privacy_target_exe.trim();
                    let base = if !target.is_empty() {
                        format!("{} {} · GPU 0%", l.pick("Ожидание", "Waiting for"), target)
                    } else {
                        l.pick(
                            "Ожидание fullscreen / игры · GPU 0%",
                            "Standby (waiting for fullscreen) · GPU 0%",
                        )
                        .to_string()
                    };
                    if st.seconds > 0 {
                        format!("{base}  ·  {} {}", st.seconds, l.pick("с в RAM", "s in RAM"))
                    } else {
                        base
                    }
                } else if st.privacy_paused {
                    format!(
                        "{} ({})  ·  {} / {} {}  ·  {:.0} {}",
                        l.pick("Пауза вне", "Paused outside"),
                        cfg.privacy_target_exe.trim(),
                        st.seconds,
                        st.max_seconds,
                        l.pick("с", "s"),
                        mb,
                        l.pick("МБ", "MB")
                    )
                } else if st.seconds > 0 {
                    format!(
                        "{}: {} / {} {}  ·  {:.0} {}",
                        l.pick("Буфер в RAM", "RAM buffer"),
                        st.seconds,
                        st.max_seconds,
                        l.pick("с", "s"),
                        mb,
                        l.pick("МБ", "MB")
                    )
                } else {
                    l.pick("Запуск захвата экрана…", "Starting screen capture…")
                        .to_string()
                }
            } else {
                l.pick("Буфер остановлен", "Replay buffer stopped").to_string()
            };
            ui.label(
                RichText::new(status_text)
                    .font(FontId::new(13.5, FontFamily::Proportional))
                    .color(th.text),
            );

            if let Some(ref err) = st.last_error {
                if st.running && st.seconds == 0 {
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(err)
                            .font(FontId::new(10.5, FontFamily::Monospace))
                            .color(th.danger),
                    );
                }
            }

            ui.add_space(8.0);
            let frac = if st.running && st.max_seconds > 0 {
                (st.seconds as f32 / st.max_seconds as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let (bar_rect, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 4.0), Sense::hover());
            ui.painter()
                .rect_filled(bar_rect, Rounding::same(2.0), th.elevated);
            if frac > 0.0 {
                let mut fill = bar_rect;
                fill.set_width(bar_rect.width() * frac);
                let fill_col = if st.privacy_paused || st.standby {
                    th.warn
                } else {
                    th.ok
                };
                ui.painter()
                    .rect_filled(fill, Rounding::same(2.0), fill_col);
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if !has_ff {
                    let busy = dl_stage.is_some();
                    let dl_btn = egui::Button::new(
                        RichText::new(if busy {
                            l.pick("Загрузка…", "Downloading…")
                        } else {
                            l.pick("Скачать ffmpeg (~121 МБ)", "Download ffmpeg (~121 MB)")
                        })
                        .font(FontId::new(12.0, FontFamily::Proportional))
                        .color(if busy { th.muted } else { th.accent_fg }),
                    )
                    .fill(if busy { th.surface } else { th.accent })
                    .stroke(Stroke::new(1.0_f32, if busy { th.border } else { th.accent }))
                    .rounding(Rounding::same(th.radius_control))
                    .min_size(Vec2::new(0.0, 30.0));
                    if ui.add_enabled(!busy, dl_btn).clicked() {
                        actions.push(OverviewAction::DownloadFfmpeg);
                    }
                } else {
                    let save_enabled = st.seconds > 0 && !st.saving;
                    let save_btn = egui::Button::new(
                        RichText::new(format!(
                            "{} ({})",
                            l.pick("Сохранить откат", "Save Replay"),
                            cfg.hk_replay.label()
                        ))
                        .font(FontId::new(12.0, FontFamily::Proportional))
                        .color(if save_enabled { th.accent_fg } else { th.muted }),
                    )
                    .fill(if save_enabled { th.accent } else { th.surface })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if save_enabled { th.accent } else { th.border },
                    ))
                    .rounding(Rounding::same(th.radius_control))
                    .min_size(Vec2::new(0.0, 30.0));
                    if ui.add_enabled(save_enabled, save_btn).clicked() {
                        actions.push(OverviewAction::SaveReplay);
                    }

                    if ui
                        .add(secondary_btn(
                            ui.ctx(),
                            if st.running {
                                l.pick("Стоп", "Stop")
                            } else {
                                l.pick("Старт", "Start")
                            },
                            30.0,
                        ))
                        .clicked()
                    {
                        actions.push(OverviewAction::ToggleReplay);
                    }
                    if ui
                        .add(secondary_btn(
                            ui.ctx(),
                            if cfg.replay_eco_fullscreen_only {
                                l.pick("Эко: Fullscreen", "Eco: Fullscreen")
                            } else {
                                l.pick("Режим: 24/7", "Mode: 24/7")
                            },
                            30.0,
                        ))
                        .on_hover_text(l.pick(
                            "Автостарт ffmpeg только в полноэкранных играх/приложениях (GPU 0% на рабочем столе)",
                            "Auto-start ffmpeg only in fullscreen apps/games (0% GPU on desktop)",
                        ))
                        .clicked()
                    {
                        actions.push(OverviewAction::ToggleEco);
                    }
                }

                if ui.add(secondary_btn(ui.ctx(), l.pick("Папка", "Folder"), 30.0)).clicked() {
                    actions.push(OverviewAction::OpenClipsFolder);
                }
            });
        });

        ui.add_space(10.0);

        // Card 2: Screenshots
        mono_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(l.pick("СКРИНШОТЫ", "SCREENSHOTS"))
                        .font(FontId::new(10.5, FontFamily::Monospace))
                        .color(th.muted),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(secondary_btn(ui.ctx(), l.pick("Папка", "Folder"), 22.0)).clicked() {
                        actions.push(OverviewAction::OpenScreenshotsFolder);
                    }
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(if cfg.save_png {
                            l.pick("Буфер + PNG", "Clipboard + PNG")
                        } else {
                            l.pick("Только буфер", "Clipboard only")
                        })
                        .font(FontId::new(10.5, FontFamily::Monospace))
                        .color(th.muted),
                    );
                });
            });
            ui.add_space(8.0);

            let spacing = 8.0;
            let btn_w = ((ui.available_width() - spacing * 2.0) / 3.0).max(90.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = spacing;
                for (title, hk, mode) in [
                    (l.pick("Область", "Region"), cfg.hk_region.label(), ShotMode::Region),
                    (l.pick("Монитор", "Monitor"), cfg.hk_monitor.label(), ShotMode::Monitor),
                    (l.pick("Окно", "Window"), cfg.hk_window.label(), ShotMode::Window),
                ] {
                    let resp = ui
                        .allocate_ui_with_layout(
                            Vec2::new(btn_w, 50.0),
                            Layout::top_down(Align::Center),
                            |ui| {
                                let (rect, resp) = ui.allocate_exact_size(
                                    Vec2::new(btn_w, 50.0),
                                    Sense::click(),
                                );
                                let fill = if resp.hovered() {
                                    th.elevated
                                } else {
                                    th.surface
                                };
                                let stroke = if resp.hovered() {
                                    th.border_strong
                                } else {
                                    th.border
                                };
                                ui.painter().rect(rect, Rounding::same(th.radius_card), fill, Stroke::new(1.0_f32, stroke));
                                ui.painter().text(
                                    egui::pos2(rect.center().x, rect.top() + 17.0),
                                    egui::Align2::CENTER_CENTER,
                                    title,
                                    FontId::new(12.5, FontFamily::Proportional),
                                    th.text,
                                );
                                ui.painter().text(
                                    egui::pos2(rect.center().x, rect.top() + 35.0),
                                    egui::Align2::CENTER_CENTER,
                                    hk,
                                    FontId::new(10.0, FontFamily::Monospace),
                                    th.muted,
                                );
                                resp
                            },
                        )
                        .inner;
                    if resp.clicked() {
                        actions.push(OverviewAction::Screenshot(mode));
                    }
                }
            });
        });

        ui.add_space(10.0);


    actions
}

pub(crate) fn secondary_btn<'a>(ctx: &egui::Context, text: &'a str, h: f32) -> egui::Button<'a> {
    let th = active_tokens(ctx);
    egui::Button::new(
        RichText::new(text)
            .font(FontId::new(11.5, FontFamily::Proportional))
            .color(th.text),
    )
    .fill(th.surface)
    .stroke(Stroke::new(1.0_f32, th.border))
    .rounding(Rounding::same(th.radius_control))
    .min_size(Vec2::new(0.0, h))
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub(crate) fn save_egui_screenshot_png(img: &egui::ColorImage, path: &str) {
    let w = img.size[0] as u32;
    let h = img.size[1] as u32;
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for c in &img.pixels {
        rgb.push(c.r());
        rgb.push(c.g());
        rgb.push(c.b());
    }
    if let Some(parent) = std::path::Path::new(path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(file) = std::fs::File::create(path) {
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        if let Ok(mut writer) = enc.write_header() {
            let _ = writer.write_image_data(&rgb);
        }
    }
}

fn is_bindable_vk(vk: u32) -> bool {
    matches!(
        vk,
        0x09
            | 0x13..=0x14
            | 0x20..=0x24
            | 0x2C..=0x2E
            | 0x30..=0x39
            | 0x41..=0x5A
            | 0x60..=0x6B
            | 0x6D..=0x87
            | 0x91
            | 0xBA..=0xC0
            | 0xDB..=0xDF
    )
}
