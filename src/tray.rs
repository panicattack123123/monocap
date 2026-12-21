//! Shared runtime controller (`AppCore`) + native Win32 tray icon, silent notifications,
//! and live-reloadable global hotkeys running on a dedicated Win32 message thread.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chrono::Local;
use mono_core::win::{to_wide, wake_hidden_hwnd};
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU,
    VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_NOSOUND,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CallNextHookEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, SetWindowLongPtrW, SetWindowsHookExW, TrackPopupMenu,
    TranslateMessage, UnhookWindowsHookEx, CREATESTRUCTW, GWLP_USERDATA, HICON, ICONINFO,
    KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SM_CXSMICON,
    SW_SHOWNORMAL, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WH_KEYBOARD_LL, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONUP, WM_NCCREATE, WM_RBUTTONUP,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW,
};

use crate::config::{AppConfig, HotkeySpec};
use crate::replay::{ReplayEngine, ReplayParams, ReplayStatus};
use crate::screenshot;

const WM_TRAY: u32 = WM_APP + 1;
const WM_TOAST: u32 = WM_APP + 2;
const WM_RELOAD_HOTKEYS: u32 = WM_APP + 3;
const WM_UPDATE_ICON: u32 = WM_APP + 4;
const WM_SUSPEND_HOTKEYS: u32 = WM_APP + 5;
const WM_SYNC_TRAY: u32 = WM_APP + 6;

fn should_hide_tray() -> bool {
    if std::env::args().any(|a| a == "--no-tray") {
        return true;
    }
    unsafe {
        let name = to_wide("Local\\monohub_hide_child_trays");
        let h = windows_sys::Win32::System::Threading::OpenMutexW(
            0x0010_0000,
            0,
            name.as_ptr(),
        );
        if !h.is_null() {
            let _ = windows_sys::Win32::Foundation::CloseHandle(h);
            true
        } else {
            false
        }
    }
}

const HK_REPLAY: i32 = 1;
const HK_REGION: i32 = 2;
const HK_MONITOR: i32 = 3;
const HK_WINDOW: i32 = 4;

static HOOK_SPECS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static HOOK_PAUSED: AtomicBool = AtomicBool::new(false);
static HOOK_TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static LAST_FIRED_VK: AtomicU32 = AtomicU32::new(0);

fn pack_hotkey_spec(s: HotkeySpec) -> u64 {
    if !s.is_enabled() {
        return 0;
    }
    (s.vk as u64)
        | ((s.ctrl as u64) << 32)
        | ((s.alt as u64) << 33)
        | ((s.shift as u64) << 34)
        | ((s.win as u64) << 35)
        | (1u64 << 36)
}

unsafe extern "system" fn ll_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(null_mut(), code, wparam, lparam);
    }
    let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
    let msg = wparam as u32;
    let vk = kb.vkCode;

    if msg == WM_KEYUP || msg == WM_SYSKEYUP {
        if LAST_FIRED_VK.load(Ordering::Relaxed) == vk {
            LAST_FIRED_VK.store(0, Ordering::Relaxed);
        }
        return CallNextHookEx(null_mut(), code, wparam, lparam);
    }

    if (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN) && !HOOK_PAUSED.load(Ordering::Relaxed) {
        let is_mod = matches!(
            vk as u16,
            VK_SHIFT
                | VK_LSHIFT
                | VK_RSHIFT
                | VK_CONTROL
                | VK_LCONTROL
                | VK_RCONTROL
                | VK_MENU
                | VK_LMENU
                | VK_RMENU
                | VK_LWIN
                | VK_RWIN
        );
        if !is_mod {
            let down = |k: u16| (GetAsyncKeyState(k as i32) as u16 & 0x8000) != 0;
            let ctrl = down(VK_CONTROL) || down(VK_LCONTROL) || down(VK_RCONTROL);
            let alt = down(VK_MENU)
                || down(VK_LMENU)
                || down(VK_RMENU)
                || (kb.flags & LLKHF_ALTDOWN) != 0;
            let shift = down(VK_SHIFT) || down(VK_LSHIFT) || down(VK_RSHIFT);
            let win = down(VK_LWIN) || down(VK_RWIN);
            let candidate = (vk as u64)
                | ((ctrl as u64) << 32)
                | ((alt as u64) << 33)
                | ((shift as u64) << 34)
                | ((win as u64) << 35)
                | (1u64 << 36);

            for (idx, slot) in HOOK_SPECS.iter().enumerate() {
                if slot.load(Ordering::Relaxed) == candidate {
                    if LAST_FIRED_VK.load(Ordering::Relaxed) != vk {
                        LAST_FIRED_VK.store(vk, Ordering::Relaxed);
                        let hwnd = HOOK_TRAY_HWND.load(Ordering::Acquire) as HWND;
                        if !hwnd.is_null() {
                            PostMessageW(hwnd, WM_HOTKEY, (idx + 1) as WPARAM, 0);
                        }
                    }
                    break;
                }
            }
        }
    }

    CallNextHookEx(null_mut(), code, wparam, lparam)
}

const CMD_OPEN_UI: usize = 100;
const CMD_SAVE_REPLAY: usize = 101;
const CMD_TOGGLE_REPLAY: usize = 102;
const CMD_SHOT_REGION: usize = 103;
const CMD_SHOT_MONITOR: usize = 104;
const CMD_SHOT_WINDOW: usize = 105;
const CMD_OPEN_CLIPS: usize = 106;
const CMD_OPEN_SHOTS: usize = 107;
const CMD_QUIT: usize = 108;

#[derive(Clone, Copy)]
pub enum ShotMode {
    Region,
    Monitor,
    Window,
}

#[derive(Clone)]
pub struct RecentItem {
    pub is_clip: bool,
    pub label: String,
    pub detail: String,
    pub time: String,
    pub path: Option<PathBuf>,
}

pub enum UiEvent {
    ToggleWindow,
    ShowWindow,
    HideWindow,
    PickedDir { is_clips: bool, path: PathBuf },
    Toast(String),
    Quit,
}

pub struct AppCore {
    pub config: Mutex<AppConfig>,
    pub replay: Mutex<ReplayEngine>,
    pub recent: Mutex<VecDeque<RecentItem>>,
    pub busy_hotkeys: Mutex<Vec<String>>,
    pub ffmpeg_download_stage: Mutex<Option<String>>,
    ui_events: Mutex<VecDeque<UiEvent>>,
    egui_ctx: Mutex<Option<egui::Context>>,
    pub visible: AtomicBool,
    pub stop: AtomicBool,
    pub hotkeys_paused: AtomicBool,
    pub main_hwnd: AtomicIsize,
    tray_hwnd: AtomicIsize,
}

impl AppCore {
    pub fn new(config: AppConfig, initial_visible: bool) -> Arc<Self> {
        let mut engine = ReplayEngine::new(ReplayParams::from(&config));
        let start_err = if config.replay_enabled {
            engine.start().err()
        } else {
            None
        };
        let core = Arc::new(Self {
            config: Mutex::new(config),
            replay: Mutex::new(engine),
            recent: Mutex::new(VecDeque::with_capacity(8)),
            busy_hotkeys: Mutex::new(Vec::new()),
            ffmpeg_download_stage: Mutex::new(None),
            ui_events: Mutex::new(VecDeque::new()),
            egui_ctx: Mutex::new(None),
            visible: AtomicBool::new(initial_visible),
            stop: AtomicBool::new(false),
            hotkeys_paused: AtomicBool::new(false),
            main_hwnd: AtomicIsize::new(0),
            tray_hwnd: AtomicIsize::new(0),
        });
        if let Some(err) = start_err {
            core.push_ui(UiEvent::Toast(err));
        }
        core
    }

    pub fn bind_egui(&self, ctx: egui::Context, main_hwnd: isize) {
        self.main_hwnd.store(main_hwnd, Ordering::Relaxed);
        if let Ok(mut g) = self.egui_ctx.lock() {
            *g = Some(ctx);
        }
    }

    pub fn push_ui(&self, ev: UiEvent) {
        if let Ok(mut q) = self.ui_events.lock() {
            q.push_back(ev);
        }
        let hwnd = self.main_hwnd.load(Ordering::Relaxed);
        if !self.visible.load(Ordering::Relaxed) {
            wake_hidden_hwnd(hwnd);
        }
        if let Ok(g) = self.egui_ctx.lock() {
            if let Some(ctx) = g.as_ref() {
                ctx.request_repaint();
            }
        }
    }

    pub fn drain_ui(&self) -> Vec<UiEvent> {
        self.ui_events
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn replay_status(&self) -> (bool, ReplayStatus) {
        if let Ok(r) = self.replay.lock() {
            (r.has_ffmpeg(), r.status())
        } else {
            (
                false,
                ReplayStatus {
                    running: false,
                    saving: false,
                    privacy_paused: false,
                    seconds: 0,
                    max_seconds: 90,
                    bytes: 0,
                    encoder_label: "HEVC".to_string(),
                    last_error: None,
                },
            )
        }
    }

    pub fn push_recent(&self, item: RecentItem) {
        if let Ok(mut r) = self.recent.lock() {
            r.push_front(item);
            while r.len() > 6 {
                r.pop_back();
            }
        }
    }

    pub fn notify(&self, title: impl Into<String>, body: impl Into<String>) {
        let title = title.into();
        let body = body.into();
        let ui_msg = if body.is_empty() {
            title.clone()
        } else {
            format!("{title} — {body}")
        };
        self.push_ui(UiEvent::Toast(ui_msg));

        let show_sys = self
            .config
            .lock()
            .map(|c| c.notifications)
            .unwrap_or(true);
        if show_sys && !self.visible.load(Ordering::Relaxed) {
            self.post_tray_toast(title, body);
        }
    }

    fn post_tray_toast(&self, title: String, body: String) {
        let hwnd = self.tray_hwnd.load(Ordering::Relaxed) as HWND;
        if hwnd.is_null() {
            return;
        }
        let ptr = Box::into_raw(Box::new(ToastMsg { title, body })) as WPARAM;
        unsafe {
            if PostMessageW(hwnd, WM_TOAST, ptr, 0) == 0 {
                let _ = Box::from_raw(ptr as *mut ToastMsg);
            }
        }
    }

    pub fn post_update_tray_icon(&self) {
        let hwnd = self.tray_hwnd.load(Ordering::Relaxed) as HWND;
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_UPDATE_ICON, 0, 0) };
        }
    }

    pub fn post_reload_hotkeys(&self) {
        let hwnd = self.tray_hwnd.load(Ordering::Relaxed) as HWND;
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_RELOAD_HOTKEYS, 0, 0) };
        }
    }

    /// Temporarily pauses global hotkeys while the user is recording a new keybind
    /// so `monocap`'s own bindings never intercept the keypress.
    pub fn set_hotkeys_suspended(&self, suspended: bool) {
        self.hotkeys_paused.store(suspended, Ordering::Relaxed);
        HOOK_PAUSED.store(suspended, Ordering::Relaxed);
        let hwnd = self.tray_hwnd.load(Ordering::Relaxed) as HWND;
        if !hwnd.is_null() {
            let msg = if suspended {
                WM_SUSPEND_HOTKEYS
            } else {
                WM_RELOAD_HOTKEYS
            };
            unsafe { PostMessageW(hwnd, msg, 0, 0) };
        }
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut r) = self.replay.lock() {
            r.stop();
        }
        let hwnd = self.tray_hwnd.load(Ordering::Relaxed) as HWND;
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
        }
    }

    /// Waits briefly for the tray thread to remove the notification icon before process exit.
    pub fn wait_tray_closed(&self, max_wait: Duration) {
        let deadline = std::time::Instant::now() + max_wait;
        while self.tray_hwnd.load(Ordering::Relaxed) != 0 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn lang(&self) -> crate::i18n::Lang {
        self.config
            .lock()
            .map(|c| c.lang)
            .unwrap_or_else(|_| crate::i18n::Lang::detect_system())
    }

    pub fn download_ffmpeg_async(self: &Arc<Self>) {
        if let Ok(mut st) = self.ffmpeg_download_stage.lock() {
            if st.is_some() {
                return;
            }
            let l = self.lang();
            *st = Some(l.pick("Подготовка к загрузке…", "Preparing download…").to_string());
        } else {
            return;
        }
        self.request_ui_repaint();

        let core = self.clone();
        thread::spawn(move || {
            let core_stage = core.clone();
            let res = crate::replay::download_ffmpeg(move |stage| {
                if let Ok(mut st) = core_stage.ffmpeg_download_stage.lock() {
                    *st = Some(stage.to_string());
                }
                core_stage.request_ui_repaint();
            });

            if let Ok(mut st) = core.ffmpeg_download_stage.lock() {
                *st = None;
            }

            match res {
                Ok(_) => {
                    let want_on = core
                        .config
                        .lock()
                        .map(|c| c.replay_enabled)
                        .unwrap_or(true);
                    let start_err = if let Ok(mut r) = core.replay.lock() {
                        r.refresh_ffmpeg();
                        if want_on {
                            r.start().err()
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let l = core.lang();
                    core.post_update_tray_icon();
                    if let Some(e) = start_err {
                        core.notify(
                            l.pick("ffmpeg установлен, но буфер не стартовал", "ffmpeg installed, but buffer failed to start"),
                            e,
                        );
                    } else {
                        core.notify(
                            l.pick("ffmpeg установлен", "ffmpeg installed"),
                            l.pick("Буфер отката готов к работе", "Replay buffer is ready"),
                        );
                    }
                }
                Err(e) => core.notify(
                    core.lang().pick("Ошибка загрузки ffmpeg", "ffmpeg download failed"),
                    e,
                ),
            }
        });
    }

    fn request_ui_repaint(&self) {
        if let Ok(g) = self.egui_ctx.lock() {
            if let Some(ctx) = g.as_ref() {
                ctx.request_repaint();
            }
        }
    }

    pub fn toggle_replay(self: &Arc<Self>) {
        let now_running = {
            let Ok(mut r) = self.replay.lock() else {
                return;
            };
            if r.is_running() {
                r.stop();
                false
            } else {
                match r.start() {
                    Ok(()) => true,
                    Err(e) => {
                        drop(r);
                        self.notify(self.lang().pick("Откат не запущен", "Replay failed to start"), e);
                        return;
                    }
                }
            }
        };
        if let Ok(mut cfg) = self.config.lock() {
            cfg.replay_enabled = now_running;
            let _ = cfg.save();
        }
        let l = self.lang();
        self.post_update_tray_icon();
        self.push_ui(UiEvent::Toast(if now_running {
            l.pick("Буфер отката включён", "Replay buffer ON").into()
        } else {
            l.pick("Буфер отката остановлен", "Replay buffer OFF").into()
        }));
    }

    pub fn apply_config(self: &Arc<Self>, mut next: AppConfig) {
        next.sanitize();
        let prev = match self.config.lock() {
            Ok(mut g) => {
                let old = g.clone();
                *g = next.clone();
                old
            }
            Err(_) => return,
        };
        if let Err(e) = next.save() {
            self.notify(next.lang.pick("Ошибка сохранения настроек", "Failed to save settings"), e);
        }

        if prev.lang != next.lang {
            self.post_update_tray_icon();
        }

        if prev.replay_pipeline_differs(&next) || prev.replay_enabled != next.replay_enabled {
            let err = if let Ok(mut r) = self.replay.lock() {
                if !next.replay_enabled {
                    r.stop();
                    None
                } else if r.is_running() {
                    r.reconfigure(ReplayParams::from(&next)).err()
                } else {
                    let _ = r.reconfigure(ReplayParams::from(&next));
                    r.start().err()
                }
            } else {
                None
            };
            if let Some(e) = err {
                self.notify(next.lang.pick("Ошибка буфера", "Buffer error"), e);
            }
            self.post_update_tray_icon();
        }

        if prev.hotkeys_differ(&next) {
            self.post_reload_hotkeys();
        }
    }

    pub fn trigger_save_replay(self: &Arc<Self>) {
        let (clips_dir, play_sound, chime_vol, lang) = self
            .config
            .lock()
            .map(|c| (c.clips_path(), c.save_sound, c.save_chime_volume, c.lang))
            .unwrap_or_else(|_| {
                (
                    crate::config::default_clips_dir(),
                    true,
                    1.0,
                    crate::i18n::Lang::default(),
                )
            });

        let core = self.clone();
        let res = if let Ok(r) = self.replay.lock() {
            r.save_async(clips_dir, move |done| match done {
                Ok((path, secs, bytes)) => {
                    if play_sound {
                        crate::audio::play_save_chime(chime_vol);
                    }
                    crate::toast::show_replay_saved(lang.pick("Откат сохранён", "Replay saved"));
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Replay.mp4")
                        .to_string();
                    let mb = bytes as f64 / (1024.0 * 1024.0);
                    core.push_recent(RecentItem {
                        is_clip: true,
                        label: name.clone(),
                        detail: format!(
                            "{secs}{} · {mb:.1} {}",
                            lang.pick("с", "s"),
                            lang.pick("МБ", "MB")
                        ),
                        time: Local::now().format("%H:%M").to_string(),
                        path: Some(path),
                    });
                    core.notify(
                        format!(
                            "{} ({secs}{}, {mb:.1} {})",
                            lang.pick("Откат сохранён", "Replay saved"),
                            lang.pick("с", "s"),
                            lang.pick("МБ", "MB")
                        ),
                        name,
                    );
                }
                Err(e) => core.notify(lang.pick("Ошибка сохранения отката", "Replay save failed"), e),
            })
        } else {
            Err(lang.pick("Буфер недоступен", "Buffer unavailable").into())
        };

        if let Err(e) = res {
            self.notify(lang.pick("Откат не готов", "Replay not ready"), e);
        }
    }

    pub fn trigger_shot(self: &Arc<Self>, mode: ShotMode, hide_ui_first: bool) {
        let (dir, save_png) = self
            .config
            .lock()
            .map(|c| (c.screenshots_path(), c.save_png))
            .unwrap_or_else(|_| (crate::config::default_screenshots_dir(), true));

        let core = self.clone();
        let run = move || {
            let core_done = core.clone();
            let on_done = move |res: Result<screenshot::SavedShot, String>| match res {
                Ok(shot) => {
                    let l = core_done.lang();
                    let label = shot
                        .path
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| l.pick("В буфере обмена", "In clipboard").to_string());
                    let detail = format!("{}×{}", shot.width, shot.height);
                    core_done.push_recent(RecentItem {
                        is_clip: false,
                        label: label.clone(),
                        detail: detail.clone(),
                        time: Local::now().format("%H:%M").to_string(),
                        path: shot.path,
                    });
                    core_done.notify(
                        format!("{} ({detail})", l.pick("Скрин скопирован", "Screenshot copied")),
                        label,
                    );
                }
                Err(e) => core_done.notify(
                    core_done.lang().pick("Ошибка скриншота", "Screenshot failed"),
                    e,
                ),
            };
            match mode {
                ShotMode::Region => screenshot::capture_region_async(dir, save_png, on_done),
                ShotMode::Monitor => {
                    screenshot::capture_active_monitor_async(dir, save_png, on_done)
                }
                ShotMode::Window => screenshot::capture_active_window_async(dir, save_png, on_done),
            }
        };

        if hide_ui_first && self.visible.load(Ordering::Relaxed) {
            self.push_ui(UiEvent::HideWindow);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(160));
                run();
            });
        } else {
            run();
        }
    }
}

pub fn open_path(path: &Path) {
    if path.extension().is_none() {
        let _ = fs::create_dir_all(path);
    } else if !path.exists() {
        return;
    }
    let path_buf = path.to_path_buf();
    thread::spawn(move || {
        let verb = to_wide("open");
        let target = to_wide(&path_buf.to_string_lossy());
        unsafe {
            ShellExecuteW(
                null_mut(),
                verb.as_ptr(),
                target.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            );
        }
    });
}

struct ToastMsg {
    title: String,
    body: String,
}

struct TrayHostState {
    core: Arc<AppCore>,
    icon_on: HICON,
    icon_off: HICON,
    tray_shown: bool,
}

impl Drop for TrayHostState {
    fn drop(&mut self) {
        unsafe {
            if !self.icon_on.is_null() {
                DestroyIcon(self.icon_on);
            }
            if !self.icon_off.is_null() {
                DestroyIcon(self.icon_off);
            }
        }
    }
}

pub fn spawn_tray_and_hotkeys(core: Arc<AppCore>) -> JoinHandle<()> {
    thread::spawn(move || unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(null());
        let cls = to_wide("monocap_tray_host");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(tray_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: cls.as_ptr(),
        };
        RegisterClassW(&wc);

        let mut st = Box::new(TrayHostState {
            core: core.clone(),
            icon_on: create_tray_icon(true),
            icon_off: create_tray_icon(false),
            tray_shown: false,
        });
        let st_ptr: *mut TrayHostState = &mut *st;

        let hwnd = CreateWindowExW(
            0,
            cls.as_ptr(),
            cls.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinst,
            st_ptr as *const _,
        );
        if hwnd.is_null() {
            return;
        }
        core.tray_hwnd.store(hwnd as isize, Ordering::Relaxed);

        let (_, status) = core.replay_status();
        let l = core.lang();
        if !should_hide_tray() {
            add_tray_icon(
                hwnd,
                if status.running { st.icon_on } else { st.icon_off },
                l.pick("monocap — откаты и скриншоты", "monocap — replays & screenshots"),
            );
            st.tray_shown = true;
        }

        // Background watcher that syncs tray visibility with monohub every 1.5s
        {
            let core_w = core.clone();
            let hwnd_raw = hwnd as isize;
            thread::spawn(move || {
                while !core_w.stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(1500));
                    if core_w.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    PostMessageW(hwnd_raw as HWND, WM_SYNC_TRAY, 0, 0);
                }
            });
        }

        HOOK_TRAY_HWND.store(hwnd as isize, Ordering::Release);
        register_all_hotkeys(hwnd, &core);

        let ll_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), null_mut(), 0);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !ll_hook.is_null() {
            UnhookWindowsHookEx(ll_hook);
        }
        HOOK_TRAY_HWND.store(0, Ordering::Release);
        unregister_all_hotkeys(hwnd);
        if st.tray_shown {
            remove_tray_icon(hwnd);
            st.tray_shown = false;
        }
        core.tray_hwnd.store(0, Ordering::Relaxed);
    })
}

unsafe fn register_all_hotkeys(_hwnd: HWND, core: &AppCore) -> Vec<String> {
    let cfg = core
        .config
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();
    let specs = [cfg.hk_replay, cfg.hk_region, cfg.hk_monitor, cfg.hk_window];
    for (slot, spec) in HOOK_SPECS.iter().zip(specs) {
        slot.store(pack_hotkey_spec(spec), Ordering::Relaxed);
    }
    if let Ok(mut g) = core.busy_hotkeys.lock() {
        g.clear();
    }
    Vec::new()
}

unsafe fn unregister_all_hotkeys(_hwnd: HWND) {
    for slot in &HOOK_SPECS {
        slot.store(0, Ordering::Relaxed);
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lparam as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayHostState;
    if st_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *st_ptr;

    match msg {
        WM_HOTKEY => {
            if st.core.hotkeys_paused.load(Ordering::Relaxed) {
                return 0;
            }
            match wparam as i32 {
                HK_REPLAY => st.core.trigger_save_replay(),
                HK_REGION => st.core.trigger_shot(ShotMode::Region, false),
                HK_MONITOR => st.core.trigger_shot(ShotMode::Monitor, false),
                HK_WINDOW => st.core.trigger_shot(ShotMode::Window, false),
                _ => {}
            }
            0
        }
        WM_TRAY => {
            let ev = (lparam & 0xFFFF) as u32;
            if ev == WM_LBUTTONUP {
                st.core.push_ui(UiEvent::ToggleWindow);
            } else if ev == WM_RBUTTONUP {
                show_context_menu(hwnd, &st.core);
            }
            0
        }
        WM_COMMAND => {
            match wparam & 0xFFFF {
                CMD_OPEN_UI => st.core.push_ui(UiEvent::ShowWindow),
                CMD_SAVE_REPLAY => st.core.trigger_save_replay(),
                CMD_TOGGLE_REPLAY => st.core.toggle_replay(),
                CMD_SHOT_REGION => st.core.trigger_shot(ShotMode::Region, false),
                CMD_SHOT_MONITOR => st.core.trigger_shot(ShotMode::Monitor, false),
                CMD_SHOT_WINDOW => st.core.trigger_shot(ShotMode::Window, false),
                CMD_OPEN_CLIPS => {
                    if let Ok(c) = st.core.config.lock() {
                        open_path(&c.clips_path());
                    }
                }
                CMD_OPEN_SHOTS => {
                    if let Ok(c) = st.core.config.lock() {
                        open_path(&c.screenshots_path());
                    }
                }
                CMD_QUIT => st.core.push_ui(UiEvent::Quit),
                _ => {}
            }
            0
        }
        WM_RELOAD_HOTKEYS => {
            if st.core.hotkeys_paused.load(Ordering::Relaxed) {
                return 0;
            }
            let busy = register_all_hotkeys(hwnd, &st.core);
            if !busy.is_empty() {
                st.core.push_ui(UiEvent::Toast(format!(
                    "{}: {}",
                    st.core.lang().pick("Хоткей занят", "Hotkey busy"),
                    busy.join(", ")
                )));
            }
            0
        }
        WM_SUSPEND_HOTKEYS => {
            unregister_all_hotkeys(hwnd);
            0
        }
        WM_SYNC_TRAY => {
            let hide = should_hide_tray();
            if hide && st.tray_shown {
                remove_tray_icon(hwnd);
                st.tray_shown = false;
            } else if !hide && !st.tray_shown {
                let (_, status) = st.core.replay_status();
                let icon = if status.running { st.icon_on } else { st.icon_off };
                let l = st.core.lang();
                let tip = if status.running {
                    l.pick("monocap — откат ВКЛ", "monocap — replay ON")
                } else {
                    l.pick("monocap — откат ВЫКЛ", "monocap — replay OFF")
                };
                add_tray_icon(hwnd, icon, tip);
                st.tray_shown = true;
            }
            0
        }
        WM_UPDATE_ICON => {
            if st.tray_shown {
                let (_, status) = st.core.replay_status();
                let icon = if status.running { st.icon_on } else { st.icon_off };
                let l = st.core.lang();
                let tip = if status.running {
                    l.pick("monocap — откат ВКЛ", "monocap — replay ON")
                } else {
                    l.pick("monocap — откат ВЫКЛ", "monocap — replay OFF")
                };
                update_tray_icon(hwnd, icon, tip);
            }
            0
        }
        WM_TOAST => {
            let boxed = Box::from_raw(wparam as *mut ToastMsg);
            if st.tray_shown {
                show_toast(hwnd, &boxed.title, &boxed.body);
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_context_menu(hwnd: HWND, core: &AppCore) {
    let (has_ff, st) = core.replay_status();
    let cfg = core
        .config
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();
    let l = cfg.lang;

    let status_label = if !has_ff {
        l.pick("Откат: нет ffmpeg.exe", "Replay: no ffmpeg.exe").to_string()
    } else if st.running {
        let mb = st.bytes as f64 / (1024.0 * 1024.0);
        if st.seconds > 0 {
            format!(
                "{} ({}{} / {mb:.0} {})",
                l.pick("Откат: ВКЛ", "Replay: ON"),
                st.seconds,
                l.pick("с", "s"),
                l.pick("МБ", "MB")
            )
        } else {
            l.pick("Откат: запуск…", "Replay: starting…").to_string()
        }
    } else {
        l.pick("Откат: ВЫКЛ", "Replay: OFF").to_string()
    };

    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let add = |flags: u32, id: usize, text: &str| {
        let w = to_wide(text);
        AppendMenuW(menu, flags, id, w.as_ptr());
    };

    let with_hk = |name: &str, spec: crate::config::HotkeySpec| -> String {
        if spec.is_enabled() {
            format!("{name}\t{}", spec.label())
        } else {
            name.to_string()
        }
    };

    add(MF_STRING, CMD_OPEN_UI, l.pick("Открыть monocap", "Open monocap"));
    add(MF_STRING | MF_GRAYED, 0, &status_label);
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    add(
        MF_STRING,
        CMD_SAVE_REPLAY,
        &with_hk(l.pick("Сохранить откат", "Save Replay"), cfg.hk_replay),
    );
    add(
        MF_STRING,
        CMD_TOGGLE_REPLAY,
        if st.running {
            l.pick("Остановить буфер", "Stop Replay Buffer")
        } else {
            l.pick("Запустить буфер", "Start Replay Buffer")
        },
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    add(
        MF_STRING,
        CMD_SHOT_REGION,
        &with_hk(l.pick("Скрин области", "Screenshot Region"), cfg.hk_region),
    );
    add(
        MF_STRING,
        CMD_SHOT_MONITOR,
        &with_hk(l.pick("Скрин монитора", "Screenshot Monitor"), cfg.hk_monitor),
    );
    add(
        MF_STRING,
        CMD_SHOT_WINDOW,
        &with_hk(l.pick("Скрин окна", "Screenshot Window"), cfg.hk_window),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    add(MF_STRING, CMD_OPEN_CLIPS, l.pick("Папка клипов", "Clips Folder"));
    add(MF_STRING, CMD_OPEN_SHOTS, l.pick("Папка скриншотов", "Screenshots Folder"));
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    add(MF_STRING, CMD_QUIT, l.pick("Выход", "Quit"));

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, null());
    DestroyMenu(menu);
}

unsafe fn add_tray_icon(hwnd: HWND, icon: HICON, tip: &str) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = icon;
    write_wide_buf(&mut nid.szTip, tip);
    Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn update_tray_icon(hwnd: HWND, icon: HICON, tip: &str) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_TIP;
    nid.hIcon = icon;
    write_wide_buf(&mut nid.szTip, tip);
    Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn show_toast(hwnd: HWND, title: &str, body: &str) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_NOSOUND;
    write_wide_buf(&mut nid.szInfoTitle, title);
    write_wide_buf(&mut nid.szInfo, body);
    Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

/// Generates a crisp anti-aliased monochrome tray icon scaled to `SM_CXSMICON` (min 32x32).
unsafe fn create_tray_icon(active: bool) -> HICON {
    let n = GetSystemMetrics(SM_CXSMICON).max(32);
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = n;
    bmi.bmiHeader.biHeight = -n;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    let mut bits = null_mut();
    let color_bmp = CreateDIBSection(null_mut(), &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if color_bmp.is_null() || bits.is_null() {
        return null_mut();
    }

    let nf = n as f32;
    let center = (nf - 1.0) * 0.5;
    let ring_r = nf * 0.39;
    let ring_half = nf * 0.085;
    let dot_r = nf * 0.185;
    let shade: u8 = if active { 245 } else { 140 };

    let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, (n * n * 4) as usize);
    for y in 0..n {
        let dy = y as f32 - center;
        for x in 0..n {
            let dx = x as f32 - center;
            let r = (dx * dx + dy * dy).sqrt();
            let ring_cov = (ring_half + 0.6 - (r - ring_r).abs()).clamp(0.0, 1.0);
            let dot_cov = if active {
                (dot_r + 0.6 - r).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cov = ring_cov.max(dot_cov);
            let idx = ((y * n + x) * 4) as usize;
            if cov > 0.002 {
                let c = if dot_cov > ring_cov { 255 } else { shade };
                pixels[idx] = c;
                pixels[idx + 1] = c;
                pixels[idx + 2] = c;
                pixels[idx + 3] = (cov * 255.0).round() as u8;
            } else {
                pixels[idx] = 0;
                pixels[idx + 1] = 0;
                pixels[idx + 2] = 0;
                pixels[idx + 3] = 0;
            }
        }
    }

    let mask_stride = (((n + 31) / 32) * 4) as usize;
    let mask_bits = vec![0u8; mask_stride * (n as usize)];
    let mask_bmp = CreateBitmap(n, n, 1, 1, mask_bits.as_ptr() as *const _);
    let info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let icon = CreateIconIndirect(&info);
    DeleteObject(color_bmp);
    DeleteObject(mask_bmp);
    icon
}

/// Generates an anti-aliased 64x64 RGBA monochrome app icon for the eframe viewport.
pub fn build_app_icon_rgba() -> Vec<u8> {
    const N: usize = 64;
    let mut out = vec![0u8; N * N * 4];
    for y in 0..N {
        let dy = y as f32 - 31.5;
        for x in 0..N {
            let dx = x as f32 - 31.5;
            let r = (dx * dx + dy * dy).sqrt();
            let plate_cov = (31.0 - r).clamp(0.0, 1.0);
            let idx = (y * N + x) * 4;
            if plate_cov <= 0.002 {
                continue;
            }
            let ring_cov = (3.4 - (r - 24.25).abs()).clamp(0.0, 1.0);
            let dot_cov = (12.0 - r).clamp(0.0, 1.0);
            let fg_cov = ring_cov.max(dot_cov);
            let cr = (17.0 * (1.0 - fg_cov) + 250.0 * fg_cov).round() as u8;
            let cg = (17.0 * (1.0 - fg_cov) + 250.0 * fg_cov).round() as u8;
            let cb = (20.0 * (1.0 - fg_cov) + 250.0 * fg_cov).round() as u8;
            out[idx] = cr;
            out[idx + 1] = cg;
            out[idx + 2] = cb;
            out[idx + 3] = (plate_cov * 255.0).round() as u8;
        }
    }
    out
}

fn write_wide_buf(dst: &mut [u16], text: &str) {
    dst.fill(0);
    let max = dst.len().saturating_sub(1);
    for (slot, ch) in dst.iter_mut().take(max).zip(text.encode_utf16()) {
        *slot = ch;
    }
}
