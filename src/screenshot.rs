//! ShareX-style screenshots: active monitor, active window, and frozen interactive region overlay.
//! Copies directly to the Windows clipboard (`CF_DIB`) and saves PNGs asynchronously.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, COLORREF, ERROR_ACCESS_DENIED, HANDLE, HINSTANCE, HWND,
    LPARAM, LRESULT, POINT, RECT, WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, EndPaint, FillRect, GdiFlush, GetDC,
    GetMonitorInfoW, GetStockObject, InvalidateRect, MonitorFromPoint, MonitorFromWindow,
    ReleaseDC, RoundRect, ScreenToClient, SelectObject, SetBkMode, SetTextColor, TextOutW,
    UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HBRUSH, HDC,
    HFONT, HGDIOBJ, HOLLOW_BRUSH, HPEN, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
    PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_sys::Win32::System::Threading::{
    AttachThreadInput, CreateEventW, GetCurrentProcess, GetCurrentThreadId, OpenProcess,
    OpenProcessToken, QueryFullProcessImageNameW, SetEvent, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, RegisterHotKey, ReleaseCapture, SetCapture, SetFocus,
    UnregisterHotKey, VK_CONTROL, VK_ESCAPE, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetAncestor, GetCursorPos, GetForegroundWindow, GetMessageW, GetSystemMetrics,
    GetWindowDisplayAffinity, GetWindowLongPtrW, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsZoomed, KillTimer, LoadCursorW, PostMessageW,
    PostQuitMessage, RegisterClassW, SetCursor, SetForegroundWindow, SetTimer, SetWindowLongPtrW,
    SetWindowPos, TranslateMessage, CREATESTRUCTW, GA_ROOT, GWLP_USERDATA, GWL_EXSTYLE, HCURSOR,
    HWND_TOPMOST, IDC_ARROW, IDC_CROSS, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    WDA_EXCLUDEFROMCAPTURE, WDA_MONITOR, WDA_NONE, WM_APP, WM_CREATE, WM_DESTROY, WM_ERASEBKGND,
    WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCREATE, WM_PAINT,
    WM_RBUTTONDOWN, WM_SETCURSOR, WM_SYSKEYDOWN, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::annotate::{
    draw_arrow_aa, draw_ellipse_aa, draw_filled_circle_aa, draw_segment_aa,
    rasterize_annotations_into_bgra, AnnotColor, AnnotTool, Annotation,
};
use crate::config::AppConfig;
use crate::i18n::Lang;

const CF_DIB: u32 = 8;
const OVERLAY_ESC_HK_ID: i32 = 1;
const OVERLAY_ESC_TIMER_ID: usize = 1;
const WM_CANCEL_OVERLAY: u32 = WM_APP + 99;
const MAX_DEBUG_LOG_BYTES: u64 = 2 * 1024 * 1024;

static OVERLAY_ACTIVE: AtomicBool = AtomicBool::new(false);
static OVERLAY_CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
static OVERLAY_HWND: AtomicIsize = AtomicIsize::new(0);

/// Returns true while the interactive region screenshot overlay is starting or open.
pub fn is_region_overlay_active() -> bool {
    OVERLAY_ACTIVE.load(Ordering::Acquire)
}

/// Immediately cancels the active region screenshot overlay from any thread (e.g. `WH_KEYBOARD_LL`).
pub fn cancel_region_overlay() -> bool {
    if !OVERLAY_ACTIVE.load(Ordering::Acquire) {
        return false;
    }
    OVERLAY_CANCEL_REQUESTED.store(true, Ordering::Release);
    let hwnd = OVERLAY_HWND.load(Ordering::Acquire) as HWND;
    unsafe {
        if !hwnd.is_null() && IsWindow(hwnd) != 0 {
            PostMessageW(hwnd, WM_CANCEL_OVERLAY, 0, 0);
        }
    }
    true
}
static DEBUG_LOG_CLI: AtomicBool = AtomicBool::new(false);
static DEBUG_LOG_CFG: AtomicBool = AtomicBool::new(false);
static DEBUG_LOG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static SELF_ELEVATED: OnceLock<bool> = OnceLock::new();

/// Opt-in diagnostic logging control (strictly off by default; zero disk I/O unless enabled).
pub fn init_debug_logging(cli_flag: bool, config_flag: bool) {
    DEBUG_LOG_CLI.store(cli_flag, Ordering::Relaxed);
    DEBUG_LOG_CFG.store(config_flag, Ordering::Relaxed);
    if is_debug_logging_enabled() {
        debug_log(&format!(
            "init debug_screenshots enabled (cli={cli_flag}, config={config_flag}, self_elevated={})",
            is_self_elevated()
        ));
    }
}

pub fn set_debug_logging_config(config_flag: bool) {
    let was = is_debug_logging_enabled();
    DEBUG_LOG_CFG.store(config_flag, Ordering::Relaxed);
    let now = is_debug_logging_enabled();
    if now && !was {
        debug_log(&format!(
            "config enabled debug_screenshots (self_elevated={})",
            is_self_elevated()
        ));
    }
}

pub fn is_debug_logging_enabled() -> bool {
    DEBUG_LOG_CLI.load(Ordering::Relaxed) || DEBUG_LOG_CFG.load(Ordering::Relaxed)
}

fn debug_log_path() -> PathBuf {
    AppConfig::config_path()
        .parent()
        .map(|p| p.join("screenshots.log"))
        .unwrap_or_else(|| PathBuf::from("screenshots.log"))
}

/// Zero-allocation diagnostic log macro (evaluates format args only when debug logging is enabled).
macro_rules! dlog {
    ($($arg:tt)*) => {
        if is_debug_logging_enabled() {
            debug_log(&format!($($arg)*));
        }
    };
}

pub fn debug_log(line: &str) {
    if !is_debug_logging_enabled() {
        return;
    }
    let lock = DEBUG_LOG_LOCK.get_or_init(|| Mutex::new(()));
    let Ok(_guard) = lock.lock() else {
        return;
    };
    let path = debug_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_DEBUG_LOG_BYTES {
        let _ = fs::write(&path, b"");
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let _ = writeln!(f, "[{ts}] {line}");
    }
}

#[derive(Clone, Debug)]
pub struct ShotContext {
    pub hotkey: String,
    pub mechanism: &'static str,
    pub replay_running: bool,
    pub lang: Lang,
}

impl Default for ShotContext {
    fn default() -> Self {
        Self {
            hotkey: String::new(),
            mechanism: "unknown",
            replay_running: false,
            lang: Lang::En,
        }
    }
}

#[derive(Clone, Debug)]
struct ForegroundInfo {
    hwnd: isize,
    pid: u32,
    exe: String,
    is_elevated: Option<bool>,
    elevation_detail: &'static str,
    is_topmost: bool,
    display_affinity: Option<u32>,
    window_rect: Option<(i32, i32, i32, i32)>,
    dwm_bounds: Option<(i32, i32, i32, i32)>,
    dwm_hr: i32,
    dpi: u32,
}

impl ForegroundInfo {
    fn format_log(&self) -> String {
        let aff = match self.display_affinity {
            Some(a) if a == WDA_NONE => "WDA_NONE(0x0)".to_string(),
            Some(a) if a == WDA_MONITOR => "WDA_MONITOR(0x1)".to_string(),
            Some(a) if a == WDA_EXCLUDEFROMCAPTURE => "WDA_EXCLUDEFROMCAPTURE(0x11)".to_string(),
            Some(a) => format!("0x{a:X}"),
            None => "err".to_string(),
        };
        format!(
            "hwnd=0x{:X} exe={} pid={} elevated={:?}({}) topmost={} affinity={} dpi={} win_rect={:?} dwm_bounds={:?} dwm_hr=0x{:08X}",
            self.hwnd as usize,
            self.exe,
            self.pid,
            self.is_elevated,
            self.elevation_detail,
            self.is_topmost,
            aff,
            self.dpi,
            self.window_rect,
            self.dwm_bounds,
            self.dwm_hr as u32
        )
    }
}

fn is_self_elevated() -> bool {
    *SELF_ELEVATED.get_or_init(|| unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elev as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        CloseHandle(token);
        ok != 0 && elev.TokenIsElevated != 0
    })
}

fn query_pid_elevation(pid: u32) -> (Option<bool>, &'static str) {
    if pid == 0 {
        return (None, "pid0");
    }
    unsafe {
        let hproc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if hproc.is_null() {
            let err = GetLastError();
            if err == ERROR_ACCESS_DENIED && !is_self_elevated() {
                return (Some(true), "access_denied_proc");
            }
            return (None, "open_proc_err");
        }
        let mut token: HANDLE = null_mut();
        let tok_ok = OpenProcessToken(hproc, TOKEN_QUERY, &mut token);
        if tok_ok == 0 {
            let err = GetLastError();
            CloseHandle(hproc);
            // From a standard-integrity process, OpenProcessToken(TOKEN_QUERY) returns
            // ERROR_ACCESS_DENIED specifically on elevated / higher-integrity targets.
            if err == ERROR_ACCESS_DENIED && !is_self_elevated() {
                return (Some(true), "access_denied_token");
            }
            return (None, "open_token_err");
        }
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elev as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        CloseHandle(token);
        CloseHandle(hproc);
        if ok != 0 {
            if elev.TokenIsElevated != 0 {
                (Some(true), "token_elevated")
            } else {
                (Some(false), "normal")
            }
        } else {
            (None, "token_info_err")
        }
    }
}

fn inspect_foreground_window(raw_hwnd: isize) -> ForegroundInfo {
    if raw_hwnd == 0 {
        return ForegroundInfo {
            hwnd: 0,
            pid: 0,
            exe: "none".to_string(),
            is_elevated: None,
            elevation_detail: "no_hwnd",
            is_topmost: false,
            display_affinity: None,
            window_rect: None,
            dwm_bounds: None,
            dwm_hr: -1,
            dpi: 0,
        };
    }
    unsafe {
        let raw = raw_hwnd as HWND;
        let root = GetAncestor(raw, GA_ROOT);
        let hwnd = if root.is_null() { raw } else { root };
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let exe = exe_stem_for_hwnd(hwnd as isize).unwrap_or_else(|| "unknown".to_string());
        let (is_elevated, elevation_detail) = query_pid_elevation(pid);
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let is_topmost = (ex_style & WS_EX_TOPMOST) != 0;
        let mut aff = 0u32;
        let display_affinity = if GetWindowDisplayAffinity(hwnd, &mut aff) != 0 {
            Some(aff)
        } else {
            None
        };
        let mut wr: RECT = std::mem::zeroed();
        let window_rect = if GetWindowRect(hwnd, &mut wr) != 0 {
            Some((wr.left, wr.top, wr.right, wr.bottom))
        } else {
            None
        };
        let mut dr: RECT = std::mem::zeroed();
        let dwm_hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut dr as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        );
        let dwm_bounds = if dwm_hr == 0 {
            Some((dr.left, dr.top, dr.right, dr.bottom))
        } else {
            None
        };
        let dpi = GetDpiForWindow(hwnd);
        ForegroundInfo {
            hwnd: hwnd as isize,
            pid,
            exe,
            is_elevated,
            elevation_detail,
            is_topmost,
            display_affinity,
            window_rect,
            dwm_bounds,
            dwm_hr,
            dpi,
        }
    }
}

struct OverlayGuard;
impl Drop for OverlayGuard {
    fn drop(&mut self) {
        OVERLAY_HWND.store(0, Ordering::Release);
        OVERLAY_CANCEL_REQUESTED.store(false, Ordering::Release);
        OVERLAY_ACTIVE.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub struct ImageBgra {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl ImageBgra {
    pub fn crop(&self, x: u32, y: u32, w: u32, h: u32) -> Option<Self> {
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return None;
        }
        let w = w.min(self.width - x);
        let h = h.min(self.height - y);
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        let stride = (self.width * 4) as usize;
        let row_bytes = (w * 4) as usize;
        for row in y..(y + h) {
            let start = row as usize * stride + (x * 4) as usize;
            out.extend_from_slice(&self.bgra[start..start + row_bytes]);
        }
        Some(Self {
            width: w,
            height: h,
            bgra: out,
        })
    }
}

pub struct SavedShot {
    pub path: Option<PathBuf>,
    pub width: u32,
    pub height: u32,
}

pub fn capture_active_monitor_async<F>(
    dir: PathBuf,
    save_file: bool,
    ctx: ShotContext,
    on_done: F,
) where
    F: FnOnce(Result<SavedShot, String>) + Send + 'static,
{
    let fg_hwnd = foreground_hwnd();
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut pt);
    }
    thread::spawn(move || {
        let fg = inspect_foreground_window(fg_hwnd);
        let prefix = sanitize_prefix(&fg.exe);
        debug_log(&format!(
            "trigger mode=Monitor hotkey='{}' via={} replay_active={} cursor=({},{}) fg=[{}]",
            ctx.hotkey,
            ctx.mechanism,
            ctx.replay_running,
            pt.x,
            pt.y,
            fg.format_log()
        ));
        let img = capture_active_monitor_at(pt, &ctx);
        finish_shot_on_worker(img, prefix, dir, save_file, on_done);
    });
}

pub fn capture_active_window_async<F>(
    dir: PathBuf,
    save_file: bool,
    ctx: ShotContext,
    on_done: F,
) where
    F: FnOnce(Result<SavedShot, String>) + Send + 'static,
{
    let fg_hwnd = foreground_hwnd();
    thread::spawn(move || {
        let fg = inspect_foreground_window(fg_hwnd);
        let prefix = sanitize_prefix(&fg.exe);
        debug_log(&format!(
            "trigger mode=Window hotkey='{}' via={} replay_active={} fg=[{}]",
            ctx.hotkey,
            ctx.mechanism,
            ctx.replay_running,
            fg.format_log()
        ));
        let img = capture_active_window_for(&fg, &ctx);
        finish_shot_on_worker(img, prefix, dir, save_file, on_done);
    });
}

pub fn capture_region_async<F>(dir: PathBuf, save_file: bool, ctx: ShotContext, on_done: F)
where
    F: FnOnce(Result<SavedShot, String>) + Send + 'static,
{
    if OVERLAY_ACTIVE
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        let existing = OVERLAY_HWND.load(Ordering::Acquire) as HWND;
        let raised = unsafe {
            if !existing.is_null() && IsWindow(existing) != 0 {
                let mut note = String::new();
                SetWindowPos(
                    existing,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
                let _ = force_foreground_window(existing, &mut note);
                true
            } else {
                false
            }
        };
        debug_log(&format!(
            "trigger mode=Region hotkey='{}' via={} ignored: overlay_already_active (re_raised={raised})",
            ctx.hotkey, ctx.mechanism
        ));
        return;
    }

    OVERLAY_CANCEL_REQUESTED.store(false, Ordering::Release);
    let fg_hwnd = foreground_hwnd();
    thread::spawn(move || {
        let _guard = OverlayGuard;
        let fg = inspect_foreground_window(fg_hwnd);
        let prefix = sanitize_prefix(&fg.exe);
        debug_log(&format!(
            "trigger mode=Region hotkey='{}' via={} replay_active={} fg=[{}]",
            ctx.hotkey,
            ctx.mechanism,
            ctx.replay_running,
            fg.format_log()
        ));
        let res = run_region_overlay(&fg, &ctx);
        match res {
            Ok(Some(img)) => {
                if let Err(e) = copy_to_clipboard(&img) {
                    on_done(Err(e));
                    return;
                }
                if save_file {
                    on_done(save_png(&img, &dir, &prefix));
                } else {
                    on_done(Ok(SavedShot {
                        path: None,
                        width: img.width,
                        height: img.height,
                    }));
                }
            }
            Ok(None) => {
                debug_log("region result=cancelled");
            }
            Err(e) => {
                debug_log(&format!("region result=error('{e}')"));
                on_done(Err(e));
            }
        }
    });
}

fn finish_shot_on_worker<F>(
    img: Result<ImageBgra, String>,
    prefix: String,
    dir: PathBuf,
    save_file: bool,
    on_done: F,
) where
    F: FnOnce(Result<SavedShot, String>) + Send + 'static,
{
    match img {
        Ok(img) => {
            if let Err(e) = copy_to_clipboard(&img) {
                on_done(Err(e));
                return;
            }
            if !save_file {
                on_done(Ok(SavedShot {
                    path: None,
                    width: img.width,
                    height: img.height,
                }));
                return;
            }
            on_done(save_png(&img, &dir, &prefix));
        }
        Err(e) => {
            debug_log(&format!("capture failed: {e}"));
            on_done(Err(e));
        }
    }
}

fn virtual_desktop_rect() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

fn capture_active_monitor_at(pt: POINT, ctx: &ShotContext) -> Result<ImageBgra, String> {
    // Prefer active fullscreen monitor when a fullscreen app has focus (even if cursor is on another display).
    if let Some(mon) = mono_core::win::active_monitor_for_hotkey(0) {
        let r = mon.monitor;
        if r.width() > 0 && r.height() > 0 {
            return capture_rect(r.left, r.top, r.width(), r.height(), ctx);
        }
    }
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) == 0 {
            let (vx, vy, vw, vh) = virtual_desktop_rect();
            return capture_rect(vx, vy, vw, vh, ctx);
        }
        let r = mi.rcMonitor;
        capture_rect(r.left, r.top, r.right - r.left, r.bottom - r.top, ctx)
    }
}

fn clip_window_bounds(
    bounds: (i32, i32, i32, i32),
    clip: (i32, i32, i32, i32),
) -> Option<(i32, i32, i32, i32)> {
    let left = bounds.0.max(clip.0);
    let top = bounds.1.max(clip.1);
    let right = bounds.2.min(clip.2);
    let bottom = bounds.3.min(clip.3);
    if right <= left || bottom <= top {
        None
    } else {
        Some((left, top, right - left, bottom - top))
    }
}

fn capture_active_window_for(fg: &ForegroundInfo, ctx: &ShotContext) -> Result<ImageBgra, String> {
    if fg.hwnd == 0 {
        return Err("No active window".to_string());
    }
    unsafe {
        let hwnd = fg.hwnd as HWND;
        if IsIconic(hwnd) != 0 {
            return Err("Active window is minimized".to_string());
        }

        // Prefer DWMWA_EXTENDED_FRAME_BOUNDS (no invisible shadow borders); fall back to GetWindowRect
        // if DWM fails or reports an empty rect.
        let raw_bounds = fg
            .dwm_bounds
            .filter(|&(l, t, r, b)| r > l && b > t)
            .or_else(|| fg.window_rect.filter(|&(l, t, r, b)| r > l && b > t))
            .ok_or_else(|| "Failed to query window bounds".to_string())?;

        let (vx, vy, vw, vh) = virtual_desktop_rect();
        let mut clip = (vx, vy, vx + vw, vy + vh);
        // Maximized windows (especially on GetWindowRect fallback) can overhang by ~7px onto a neighbor monitor.
        if IsZoomed(hwnd) != 0 {
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                let mr = mi.rcMonitor;
                clip = (
                    clip.0.max(mr.left),
                    clip.1.max(mr.top),
                    clip.2.min(mr.right),
                    clip.3.min(mr.bottom),
                );
            }
        }

        let (x, y, w, h) = clip_window_bounds(raw_bounds, clip)
            .ok_or_else(|| "Active window is off-screen or empty".to_string())?;
        if fg.display_affinity == Some(WDA_EXCLUDEFROMCAPTURE)
            || fg.display_affinity == Some(WDA_MONITOR)
        {
            debug_log(&format!(
                "window capture note: target has display affinity {:?} (OS may mask window content)",
                fg.display_affinity
            ));
        }
        capture_rect(x, y, w, h, ctx)
    }
}

fn capture_rect(x: i32, y: i32, w: i32, h: i32, ctx: &ShotContext) -> Result<ImageBgra, String> {
    if w <= 0 || h <= 0 {
        return Err("Empty capture area".to_string());
    }
    if let Some(img) = try_capture_rect_dxgi(x, y, w, h, ctx) {
        return Ok(img);
    }
    capture_rect_gdi(x, y, w, h, "full_fallback")
}

/// Converts IEEE 754 binary16 (f16) to f32 without external crates.
fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits >> 15) & 1) as u32;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let mant = (bits & 0x3FF) as u32;
    let f_bits = if exp == 0 {
        if mant == 0 {
            sign << 31
        } else {
            let mut m = mant;
            let mut e: i32 = -14;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x3FF;
            (sign << 31) | (((e + 127) as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        (sign << 31) | (0xFF << 23) | (mant << 13)
    } else {
        (sign << 31) | ((exp + 112) << 23) | (mant << 13)
    };
    f32::from_bits(f_bits)
}

fn scrgb_linear_to_srgb_u8(v: f32, sdr_white_scale: f32) -> u8 {
    if !v.is_finite() || v <= 0.0 {
        return 0;
    }
    let scale = if sdr_white_scale.is_finite() && sdr_white_scale > 0.2 {
        sdr_white_scale
    } else {
        1.0
    };
    let mut n = v / scale;
    // Soft highlight roll-off above 0.90 only when HDR headroom exceeds 1.0,
    // preserving exact 1:1 SDR white (1.0 -> 255) on SDR displays.
    if n > 1.0 {
        let k = 0.90_f32;
        let r = 1.0 - k;
        n = k + r * ((n - k) / (r + (n - k)));
    }
    let c = n.clamp(0.0, 1.0);
    let srgb = if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

/// Converts 10-bit ST.2084 PQ code value (0..1023) to linear scRGB units (`1.0 == 80 nits`).
fn pq10_to_scrgb_linear(code10: u32) -> f32 {
    let v = (code10 as f32) / 1023.0;
    if v <= 0.0 {
        return 0.0;
    }
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = (2523.0 / 4096.0) * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = (2413.0 / 4096.0) * 32.0;
    const C3: f32 = (2392.0 / 4096.0) * 32.0;
    let vp = v.powf(1.0 / M2);
    let num = (vp - C1).max(0.0);
    let den = (C2 - C3 * vp).max(1e-6);
    let nits = (num / den).powf(1.0 / M1) * 10_000.0;
    nits / 80.0
}

/// Queries Windows' per-monitor HDR SDR white level multiplier (`1.0` = 80 nits SDR baseline).
fn query_sdr_white_scale(device_name: &str) -> f32 {
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };

    unsafe {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count).0 != 0
            || path_count == 0
        {
            return 1.0;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .0 != 0
        {
            return 1.0;
        }
        for path in &paths[..path_count as usize] {
            let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut src_name.header) != 0 {
                continue;
            }
            if utf16_z(&src_name.viewGdiDeviceName).eq_ignore_ascii_case(device_name) {
                let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                    header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                        size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                        adapterId: path.targetInfo.adapterId,
                        id: path.targetInfo.id,
                    },
                    SDRWhiteLevel: 1000,
                };
                if DisplayConfigGetDeviceInfo(&mut white.header) == 0 && white.SDRWhiteLevel >= 1000 {
                    return (white.SDRWhiteLevel as f32 / 1000.0).clamp(1.0, 6.0);
                }
                break;
            }
        }
    }
    1.0
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PixelLayout {
    Bgra8,
    Rgba8,
    Rgb10A2,
    Rgba16F,
}

impl PixelLayout {
    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bgra8 | Self::Rgba8 | Self::Rgb10A2 => 4,
            Self::Rgba16F => 8,
        }
    }
}

fn convert_surface_rect_to_bgra(
    src_base: &[u8],
    pitch: usize,
    tex_h: usize,
    off_x: usize,
    off_y: usize,
    w: usize,
    h: usize,
    layout: PixelLayout,
    sdr_white_scale: f32,
) -> Option<Vec<u8>> {
    let bpp = layout.bytes_per_pixel();
    let src_row_bytes = w.checked_mul(bpp)?;
    let start_col_bytes = off_x.checked_mul(bpp)?;
    if start_col_bytes.checked_add(src_row_bytes)? > pitch || off_y.checked_add(h)? > tex_h {
        return None;
    }
    let needed_src = (off_y + h - 1)
        .checked_mul(pitch)?
        .checked_add(start_col_bytes + src_row_bytes)?;
    if needed_src > src_base.len() {
        return None;
    }

    let out_row_bytes = w.checked_mul(4)?;
    let mut bgra = vec![0u8; out_row_bytes.checked_mul(h)?];
    for row in 0..h {
        let src_start = (off_y + row) * pitch + start_col_bytes;
        let src_row = &src_base[src_start..src_start + src_row_bytes];
        let dst_row = &mut bgra[row * out_row_bytes..(row + 1) * out_row_bytes];
        match layout {
            PixelLayout::Bgra8 => dst_row.copy_from_slice(src_row),
            PixelLayout::Rgba8 => {
                for (d, s) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
            PixelLayout::Rgb10A2 => {
                let is_hdr = sdr_white_scale > 1.05;
                for (d, s) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
                    let px = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                    let r10 = px & 0x3FF;
                    let g10 = (px >> 10) & 0x3FF;
                    let b10 = (px >> 20) & 0x3FF;
                    if is_hdr {
                        d[0] = scrgb_linear_to_srgb_u8(pq10_to_scrgb_linear(b10), sdr_white_scale);
                        d[1] = scrgb_linear_to_srgb_u8(pq10_to_scrgb_linear(g10), sdr_white_scale);
                        d[2] = scrgb_linear_to_srgb_u8(pq10_to_scrgb_linear(r10), sdr_white_scale);
                    } else {
                        d[0] = ((b10 * 255 + 511) / 1023) as u8;
                        d[1] = ((g10 * 255 + 511) / 1023) as u8;
                        d[2] = ((r10 * 255 + 511) / 1023) as u8;
                    }
                    d[3] = 255;
                }
            }
            PixelLayout::Rgba16F => {
                for (d, s) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(8)) {
                    let r = f16_to_f32(u16::from_le_bytes([s[0], s[1]]));
                    let g = f16_to_f32(u16::from_le_bytes([s[2], s[3]]));
                    let b = f16_to_f32(u16::from_le_bytes([s[4], s[5]]));
                    d[0] = scrgb_linear_to_srgb_u8(b, sdr_white_scale);
                    d[1] = scrgb_linear_to_srgb_u8(g, sdr_white_scale);
                    d[2] = scrgb_linear_to_srgb_u8(r, sdr_white_scale);
                    d[3] = 255;
                }
            }
        }
    }
    Some(bgra)
}

fn utf16_z(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Captures `(x, y, w, h)` using per-output DXGI Desktop Duplication on each output's own adapter
/// (supports hybrid dGPU+iGPU multi-monitor layouts and HDR formats), with per-output GDI fallback.
fn try_capture_rect_dxgi(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    ctx: &ShotContext,
) -> Option<ImageBgra> {
    use windows::core::Interface;
    use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_MODE_ROTATION_IDENTITY, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
        IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource, DXGI_ADAPTER_FLAG_SOFTWARE,
        DXGI_ERROR_ACCESS_DENIED, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
        DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO,
    };

    struct FrameGuard<'a>(&'a IDXGIOutputDuplication);
    impl Drop for FrameGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                let _ = self.0.ReleaseFrame();
            }
        }
    }

    struct MapGuard<'a>(&'a ID3D11DeviceContext, &'a ID3D11Texture2D);
    impl Drop for MapGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                self.0.Unmap(self.1, 0);
            }
        }
    }

    struct OutputOverlap {
        adapter: IDXGIAdapter1,
        adapter_idx: u32,
        adapter_name: String,
        output: IDXGIOutput,
        output_idx: u32,
        output_name: String,
        monitor: windows::Win32::Graphics::Gdi::HMONITOR,
        mon_rect: (i32, i32, i32, i32),
        tile: (i32, i32, i32, i32), // (tx, ty, tw, th) in virtual desktop coords
    }

    /// Captures a monitor tile using Windows.Graphics.Capture (`CreateFreeThreaded`).
    /// Solves static/paused fullscreen frames (0 FPS), 4-session DXGI DDA exhaustion when
    /// `replay.rs` `ddagrab` is active, Flip Model / MPO, rotated monitors, and native HDR->SDR.
    unsafe fn capture_tile_wgc(
        ov: &OutputOverlap,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        sdr_white_scale: f32,
    ) -> Option<ImageBgra> {
        use windows::Foundation::TypedEventHandler;
        use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
        use windows::Graphics::DirectX::DirectXPixelFormat;
        use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;
        use windows::Win32::System::WinRT::Direct3D11::{
            CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
        };
        use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
        use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

        let tag = format!(
            "wgc[adapter={} '{}' out={} '{}']",
            ov.adapter_idx, ov.adapter_name, ov.output_idx, ov.output_name
        );

        let _ = RoInitialize(RO_INIT_MULTITHREADED);

        let dxgi_device: IDXGIDevice = device.cast().ok()?;
        let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device).ok()?;
        let d3d_device: IDirect3DDevice = inspectable.cast().ok()?;

        let interop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().ok()?;
        let item: GraphicsCaptureItem = match interop.CreateForMonitor(ov.monitor) {
            Ok(i) => i,
            Err(e) => {
                dlog!("{tag} CreateForMonitor failed hr=0x{:08X}", e.code().0 as u32);
                return None;
            }
        };
        let size = item.Size().ok()?;
        if size.Width <= 0 || size.Height <= 0 {
            return None;
        }

        let pool = match Direct3D11CaptureFramePool::CreateFreeThreaded(
            &d3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            1,
            size,
        ) {
            Ok(p) => p,
            Err(e) => {
                dlog!("{tag} CreateFreeThreaded failed hr=0x{:08X}", e.code().0 as u32);
                return None;
            }
        };

        let ev = CreateEventW(null(), 1, 0, null());
        if ev.is_null() {
            let _ = pool.Close();
            return None;
        }
        let ev_raw = ev as usize;
        let token = pool.FrameArrived(&TypedEventHandler::<
            Direct3D11CaptureFramePool,
            windows::core::IInspectable,
        >::new(move |_, _| {
            SetEvent(ev_raw as HANDLE);
            Ok(())
        }));
        if token.is_err() {
            let _ = CloseHandle(ev);
            let _ = pool.Close();
            return None;
        }

        let session = match pool.CreateCaptureSession(&item) {
            Ok(s) => s,
            Err(e) => {
                dlog!("{tag} CreateCaptureSession failed hr=0x{:08X}", e.code().0 as u32);
                let _ = CloseHandle(ev);
                let _ = pool.Close();
                return None;
            }
        };
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(false);

        if let Err(e) = session.StartCapture() {
            dlog!("{tag} StartCapture failed hr=0x{:08X}", e.code().0 as u32);
            let _ = session.Close();
            let _ = pool.Close();
            let _ = CloseHandle(ev);
            return None;
        }

        let wait_rc = WaitForSingleObject(ev, 450);
        let frame_res = if wait_rc == WAIT_OBJECT_0 {
            pool.TryGetNextFrame().ok()
        } else {
            dlog!("{tag} FrameArrived timeout (wait_rc={wait_rc})");
            None
        };

        let result = frame_res.and_then(|frame| {
            let surface = frame.Surface().ok()?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast().ok()?;
            let tex: ID3D11Texture2D = access.GetInterface().ok()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);

            let layout = if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM {
                PixelLayout::Bgra8
            } else if desc.Format == DXGI_FORMAT_R8G8B8A8_UNORM {
                PixelLayout::Rgba8
            } else if desc.Format == DXGI_FORMAT_R10G10B10A2_UNORM {
                PixelLayout::Rgb10A2
            } else if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                PixelLayout::Rgba16F
            } else {
                return None;
            };

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .ok()?;
            let staging = staging?;
            context.CopyResource(&staging, &tex);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .ok()?;
            let _map_guard = MapGuard(context, &staging);

            let (tx, ty, tw, th) = ov.tile;
            let off_x = (tx - ov.mon_rect.0) as usize;
            let off_y = (ty - ov.mon_rect.1) as usize;
            let uw = tw as usize;
            let uh = th as usize;
            let pitch = mapped.RowPitch as usize;
            let total_bytes = pitch.checked_mul(desc.Height as usize)?;
            let src = std::slice::from_raw_parts(mapped.pData as *const u8, total_bytes);
            let bgra = convert_surface_rect_to_bgra(
                src,
                pitch,
                desc.Height as usize,
                off_x,
                off_y,
                uw,
                uh,
                layout,
                sdr_white_scale,
            )?;
            let _ = frame.Close();
            dlog!(
                "{tag} captured {}x{} ({layout:?}) tile=({tx},{ty},{tw}x{th})",
                desc.Width,
                desc.Height
            );
            Some(ImageBgra {
                width: tw as u32,
                height: th as u32,
                bgra,
            })
        });

        let _ = session.Close();
        let _ = pool.Close();
        let _ = CloseHandle(ev);
        result
    }

    unsafe fn create_duplicator(
        output: &IDXGIOutput,
        device: &ID3D11Device,
        tag: &str,
    ) -> Option<IDXGIOutputDuplication> {
        let supported = [
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_FORMAT_R10G10B10A2_UNORM,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
        ];
        if let Ok(output5) = output.cast::<IDXGIOutput5>() {
            match output5.DuplicateOutput1(device, 0, &supported) {
                Ok(dupl) => {
                    debug_log(&format!("{tag} DuplicateOutput1 ok"));
                    return Some(dupl);
                }
                Err(e) => {
                    let hr = e.code().0 as u32;
                    let note = if e.code() == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE {
                        "NOT_CURRENTLY_AVAILABLE(dda_limit_or_ddagrab)"
                    } else if e.code() == E_ACCESSDENIED || e.code() == DXGI_ERROR_ACCESS_DENIED {
                        "ACCESS_DENIED(uac_or_secure_desktop)"
                    } else if e.code() == DXGI_ERROR_SESSION_DISCONNECTED {
                        "SESSION_DISCONNECTED"
                    } else if e.code() == DXGI_ERROR_UNSUPPORTED {
                        "UNSUPPORTED"
                    } else {
                        "err"
                    };
                    debug_log(&format!(
                        "{tag} DuplicateOutput1 failed hr=0x{hr:08X} ({note}), trying DuplicateOutput"
                    ));
                    // No point retrying DuplicateOutput if access denied or DDA slots exhausted.
                    if e.code() == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
                        || e.code() == E_ACCESSDENIED
                        || e.code() == DXGI_ERROR_ACCESS_DENIED
                        || e.code() == DXGI_ERROR_SESSION_DISCONNECTED
                    {
                        return None;
                    }
                }
            }
        }
        let output1: IDXGIOutput1 = match output.cast() {
            Ok(o) => o,
            Err(e) => {
                debug_log(&format!(
                    "{tag} cast IDXGIOutput1 failed hr=0x{:08X}",
                    e.code().0 as u32
                ));
                return None;
            }
        };
        match output1.DuplicateOutput(device) {
            Ok(dupl) => {
                debug_log(&format!("{tag} DuplicateOutput ok"));
                Some(dupl)
            }
            Err(e) => {
                debug_log(&format!(
                    "{tag} DuplicateOutput failed hr=0x{:08X}",
                    e.code().0 as u32
                ));
                None
            }
        }
    }

    unsafe fn capture_tile_dxgi(ov: &OutputOverlap, replay_running: bool) -> Option<ImageBgra> {
        let tag = format!(
            "dxgi[adapter={} '{}' out={} '{}' replay={replay_running}]",
            ov.adapter_idx, ov.adapter_name, ov.output_idx, ov.output_name
        );
        let dxgi_adapter: IDXGIAdapter = ov.adapter.cast().ok()?;
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        if let Err(e) = D3D11CreateDevice(
            &dxgi_adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        ) {
            debug_log(&format!(
                "{tag} D3D11CreateDevice failed hr=0x{:08X}",
                e.code().0 as u32
            ));
            return None;
        }
        let device = device?;
        let context = context?;

        let (tx, ty, tw, th) = ov.tile;
        let off_x = (tx - ov.mon_rect.0) as usize;
        let off_y = (ty - ov.mon_rect.1) as usize;
        let uw = tw as usize;
        let uh = th as usize;
        let sdr_white_scale = query_sdr_white_scale(&ov.output_name);

        // Primary #1: Windows.Graphics.Capture (instant on static screens, Flip Model, MPO,
        // rotated displays, native HDR->SDR, and immune to 4-session DXGI DDA limits).
        if let Some(img) = capture_tile_wgc(ov, &device, &context, sdr_white_scale) {
            return Some(img);
        }

        // Fallback #2: DXGI Desktop Duplication (helps on legacy Exclusive Fullscreen).
        for session in 0..2 {
            let Some(dupl) = create_duplicator(&ov.output, &device, &tag) else {
                return None;
            };
            let dupl_desc = dupl.GetDesc();
            if dupl_desc.Rotation != DXGI_MODE_ROTATION_IDENTITY {
                debug_log(&format!(
                    "{tag} rotated output (rot={:?}), falling back to GDI",
                    dupl_desc.Rotation
                ));
                return None;
            }

            let deadline = Instant::now() + Duration::from_millis(120);
            let mut recreate = false;
            let mut skipped_no_present = 0u32;
            let mut wait_timeouts = 0u32;
            for attempt in 0..64u32 {
                let rem_ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u32;
                let timeout_ms = if attempt == 0 {
                    25
                } else if rem_ms == 0 {
                    break;
                } else {
                    rem_ms.min(40)
                };

                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut res: Option<IDXGIResource> = None;
                match dupl.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
                    Ok(()) => {
                        let _frame_guard = FrameGuard(&dupl);
                        // LastPresentTime == 0 means no desktop image update (cursor/metadata-only
                        // or uninitialized initial frame); release and keep waiting for a real present.
                        if info.LastPresentTime == 0 || info.AccumulatedFrames == 0 {
                            skipped_no_present += 1;
                            continue;
                        }
                        dlog!(
                            "{tag} AcquireNextFrame[s={session},a={attempt}] ok last_present={} accum={} protected={} skipped_empty={skipped_no_present} timeouts={wait_timeouts}",
                            info.LastPresentTime,
                            info.AccumulatedFrames,
                            info.ProtectedContentMaskedOut.as_bool()
                        );
                        let tex: ID3D11Texture2D = match res.and_then(|r| r.cast().ok()) {
                            Some(t) => t,
                            None => {
                                debug_log(&format!("{tag} cast ID3D11Texture2D failed"));
                                return None;
                            }
                        };
                        let mut desc = D3D11_TEXTURE2D_DESC::default();
                        tex.GetDesc(&mut desc);
                        let layout = if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM {
                            PixelLayout::Bgra8
                        } else if desc.Format == DXGI_FORMAT_R8G8B8A8_UNORM {
                            PixelLayout::Rgba8
                        } else if desc.Format == DXGI_FORMAT_R10G10B10A2_UNORM {
                            PixelLayout::Rgb10A2
                        } else if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                            PixelLayout::Rgba16F
                        } else {
                            debug_log(&format!(
                                "{tag} unsupported texture format={:?} ({}x{})",
                                desc.Format, desc.Width, desc.Height
                            ));
                            return None;
                        };
                        debug_log(&format!(
                            "{tag} texture {}x{} format={:?} ({layout:?})",
                            desc.Width, desc.Height, desc.Format
                        ));

                        let staging_desc = D3D11_TEXTURE2D_DESC {
                            Width: desc.Width,
                            Height: desc.Height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: desc.Format,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Usage: D3D11_USAGE_STAGING,
                            BindFlags: 0,
                            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                            MiscFlags: 0,
                        };
                        let mut staging: Option<ID3D11Texture2D> = None;
                        if let Err(e) =
                            device.CreateTexture2D(&staging_desc, None, Some(&mut staging))
                        {
                            debug_log(&format!(
                                "{tag} CreateTexture2D staging failed hr=0x{:08X}",
                                e.code().0 as u32
                            ));
                            return None;
                        }
                        let staging = staging?;
                        context.CopyResource(&staging, &tex);

                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                        if let Err(e) =
                            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        {
                            debug_log(&format!(
                                "{tag} Map staging failed hr=0x{:08X}",
                                e.code().0 as u32
                            ));
                            return None;
                        }
                        let _map_guard = MapGuard(&context, &staging);

                        let pitch = mapped.RowPitch as usize;
                        let total_src = pitch.checked_mul(desc.Height as usize)?;
                        let src_slice =
                            std::slice::from_raw_parts(mapped.pData as *const u8, total_src);
                        let bgra = convert_surface_rect_to_bgra(
                            src_slice,
                            pitch,
                            desc.Height as usize,
                            off_x,
                            off_y,
                            uw,
                            uh,
                            layout,
                            sdr_white_scale,
                        )?;
                        return Some(ImageBgra {
                            width: tw as u32,
                            height: th as u32,
                            bgra,
                        });
                    }
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        wait_timeouts += 1;
                        dlog!(
                            "{tag} AcquireNextFrame[s={session},a={attempt}] WAIT_TIMEOUT({timeout_ms}ms) hr=0x{:08X}",
                            e.code().0 as u32
                        );
                        continue;
                    }
                    Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                        dlog!(
                            "{tag} AcquireNextFrame[s={session},a={attempt}] ACCESS_LOST hr=0x{:08X}, recreating",
                            e.code().0 as u32
                        );
                        recreate = true;
                        break;
                    }
                    Err(e) => {
                        dlog!(
                            "{tag} AcquireNextFrame[s={session},a={attempt}] failed hr=0x{:08X}",
                            e.code().0 as u32
                        );
                        return None;
                    }
                }
            }
            if !recreate {
                if skipped_no_present > 0 || wait_timeouts > 0 {
                    dlog!(
                        "{tag} no presented frame within budget (skipped_empty={skipped_no_present}, timeouts={wait_timeouts}), falling back to GDI"
                    );
                }
                break;
            }
        }
        None
    }

    unsafe {
        let factory = match CreateDXGIFactory1::<IDXGIFactory1>() {
            Ok(f) => f,
            Err(e) => {
                debug_log(&format!(
                    "dxgi CreateDXGIFactory1 failed hr=0x{:08X}",
                    e.code().0 as u32
                ));
                return None;
            }
        };

        let mut overlaps: Vec<OutputOverlap> = Vec::new();
        let req_r = x + w;
        let req_b = y + h;
        let mut adapter_idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            if let Ok(ad) = adapter.GetDesc1() {
                let is_sw = (ad.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                if !is_sw {
                    let adapter_name = utf16_z(&ad.Description);
                    let mut output_idx = 0u32;
                    while let Ok(output) = adapter.EnumOutputs(output_idx) {
                        if let Ok(od) = output.GetDesc() {
                            if od.AttachedToDesktop.as_bool() {
                                let r = od.DesktopCoordinates;
                                let ix0 = x.max(r.left);
                                let iy0 = y.max(r.top);
                                let ix1 = req_r.min(r.right);
                                let iy1 = req_b.min(r.bottom);
                                if ix1 > ix0 && iy1 > iy0 {
                                    overlaps.push(OutputOverlap {
                                        adapter: adapter.clone(),
                                        adapter_idx,
                                        adapter_name: adapter_name.clone(),
                                        output,
                                        output_idx,
                                        output_name: utf16_z(&od.DeviceName),
                                        monitor: od.Monitor,
                                        mon_rect: (r.left, r.top, r.right, r.bottom),
                                        tile: (ix0, iy0, ix1 - ix0, iy1 - iy0),
                                    });
                                }
                            }
                        }
                        output_idx += 1;
                    }
                }
            }
            adapter_idx += 1;
        }

        if overlaps.is_empty() {
            debug_log(&format!("dxgi no overlapping outputs for rect=({x},{y},{w}x{h})"));
            return None;
        }

        // Fast path: capture rect sits completely inside a single output.
        if overlaps.len() == 1 && overlaps[0].tile == (x, y, w, h) {
            return capture_tile_dxgi(&overlaps[0], ctx.replay_running);
        }

        // Multi-monitor composite path: capture each monitor tile via its own GPU adapter
        // with per-monitor GDI fallback so static secondary screens never break dGPU fullscreen capture.
        let uw = w as usize;
        let uh = h as usize;
        let mut canvas = vec![0u8; uw.checked_mul(uh)?.checked_mul(4)?];
        for px in canvas.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let mut dxgi_tiles = 0usize;
        let mut gdi_tiles = 0usize;
        for ov in &overlaps {
            let (tx, ty, tw, th) = ov.tile;
            let tile_img = match capture_tile_dxgi(ov, ctx.replay_running) {
                Some(img) => {
                    dxgi_tiles += 1;
                    img
                }
                None => match capture_rect_gdi(tx, ty, tw, th, "tile_fallback") {
                    Ok(img) => {
                        gdi_tiles += 1;
                        img
                    }
                    Err(_) => return None,
                },
            };
            let dst_x = (tx - x) as usize;
            let dst_y = (ty - y) as usize;
            let tile_row_bytes = (tile_img.width as usize) * 4;
            let canvas_stride = uw * 4;
            for row in 0..(tile_img.height as usize) {
                let src_off = row * tile_row_bytes;
                let dst_off = (dst_y + row) * canvas_stride + dst_x * 4;
                canvas[dst_off..dst_off + tile_row_bytes]
                    .copy_from_slice(&tile_img.bgra[src_off..src_off + tile_row_bytes]);
            }
        }
        debug_log(&format!(
            "dxgi composite rect=({x},{y},{w}x{h}) outputs={} dxgi_tiles={dxgi_tiles} gdi_tiles={gdi_tiles}",
            overlaps.len()
        ));
        Some(ImageBgra {
            width: w as u32,
            height: h as u32,
            bgra: canvas,
        })
    }
}

fn capture_rect_gdi(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    reason: &str,
) -> Result<ImageBgra, String> {
    if w <= 0 || h <= 0 {
        return Err("Empty capture area".to_string());
    }
    unsafe {
        let screen_dc = GetDC(null_mut());
        if screen_dc.is_null() {
            debug_log(&format!(
                "gdi[{reason}] GetDC failed err={}",
                GetLastError()
            ));
            return Err("GetDC failed".to_string());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_null() {
            let err = GetLastError();
            ReleaseDC(null_mut(), screen_dc);
            debug_log(&format!("gdi[{reason}] CreateCompatibleDC failed err={err}"));
            return Err("CreateCompatibleDC failed".to_string());
        }

        let (bmp, bits) = create_topdown_dib(mem_dc, w, h);
        if bmp.is_null() || bits.is_null() {
            let err = GetLastError();
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
            debug_log(&format!("gdi[{reason}] CreateDIBSection failed err={err}"));
            return Err("CreateDIBSection failed".to_string());
        }

        let old = SelectObject(mem_dc, bmp);
        let ok = BitBlt(mem_dc, 0, 0, w, h, screen_dc, x, y, SRCCOPY);
        let err = if ok == 0 { GetLastError() } else { 0 };
        let len = (w as usize) * (h as usize) * 4;
        let bgra = if ok != 0 {
            std::slice::from_raw_parts(bits, len).to_vec()
        } else {
            Vec::new()
        };

        SelectObject(mem_dc, old);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
        ReleaseDC(null_mut(), screen_dc);

        debug_log(&format!(
            "gdi[{reason}] BitBlt(SRCCOPY) rect=({x},{y},{w}x{h}) ok={} err={err}",
            ok != 0
        ));
        if ok == 0 {
            return Err("BitBlt failed".to_string());
        }
        Ok(ImageBgra {
            width: w as u32,
            height: h as u32,
            bgra,
        })
    }
}

unsafe fn create_topdown_dib(dc: HDC, w: i32, h: i32) -> (HBITMAP, *mut u8) {
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = w;
    bmi.bmiHeader.biHeight = -h; // negative = top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    let mut bits = null_mut();
    let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    (bmp, bits as *mut u8)
}

/// Builds a standard bottom-up 32-bit `CF_DIB` buffer (header + BGRX pixels).
pub fn build_cf_dib(img: &ImageBgra) -> Vec<u8> {
    let hdr_size = std::mem::size_of::<BITMAPINFOHEADER>();
    let stride = (img.width as usize) * 4;
    let mut out = Vec::with_capacity(hdr_size + img.bgra.len());
    let hdr = BITMAPINFOHEADER {
        biSize: hdr_size as u32,
        biWidth: img.width as i32,
        biHeight: img.height as i32, // positive = bottom-up, universally accepted by Discord/Telegram/Paint
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: img.bgra.len() as u32,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    let hdr_bytes = unsafe {
        std::slice::from_raw_parts(&hdr as *const _ as *const u8, hdr_size)
    };
    out.extend_from_slice(hdr_bytes);
    for row in (0..img.height as usize).rev() {
        let start = row * stride;
        out.extend_from_slice(&img.bgra[start..start + stride]);
    }
    out
}

// Saved PNGs may have been modified after capture. Bound decoder allocations,
 // header dimensions and encoded data before allocating the output image.
const SAVED_PNG_MAX_BYTES: u64 = 128 * 1024 * 1024;
const SAVED_PNG_MAX_PIXELS: usize = 40_000_000;
const SAVED_PNG_MAX_SIDE: u32 = 16384;
const SAVED_PNG_DECODE_LIMIT: Duration = Duration::from_secs(8);

pub(crate) struct DecodedPng {
    pub width: u32,
    pub height: u32,
    pub dpi: Option<(u32, u32)>,
    channels: usize,
    bytes: Vec<u8>,
}
impl DecodedPng {
    pub fn rgba_at(&self, x: usize, y: usize) -> [u8; 4] {
        let start = (y * self.width as usize + x) * self.channels;
        let p = &self.bytes[start..start + self.channels];
        match self.channels {
            1 => [p[0], p[0], p[0], 255],
            2 => [p[0], p[0], p[0], p[1]],
            3 => [p[0], p[1], p[2], 255],
            4 => [p[0], p[1], p[2], p[3]],
            _ => unreachable!("normalised PNG channels"),
        }
    }

    fn into_bgra(self) -> ImageBgra {
        let (width, height) = (self.width, self.height);
        let bgra = if self.channels == 4 {
            let mut bgra = self.bytes;
            for pixel in bgra.chunks_exact_mut(4) { pixel.swap(0, 2); }
            bgra
        } else {
            let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let [r, g, b, a] = self.rgba_at(x, y);
                    bgra.extend_from_slice(&[b, g, r, a]);
                }
            }
            bgra
        };
        ImageBgra { width, height, bgra }
    }
}

struct PngRead<R, F> { inner: R, cancelled: F, deadline: Instant }
impl<R: std::io::Read, F: Fn() -> bool> std::io::Read for PngRead<R, F> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if (self.cancelled)() || Instant::now() >= self.deadline {
            // Interrupted would make read_exact retry forever.
            return Err(std::io::Error::other("PNG decode cancelled or timed out"));
        }
        self.inner.read(buf)
    }
}

fn saved_png_pixels(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > SAVED_PNG_MAX_SIDE || height > SAVED_PNG_MAX_SIDE { return None; }
    (width as usize).checked_mul(height as usize).filter(|n| *n <= SAVED_PNG_MAX_PIXELS)
}

pub(crate) fn decode_saved_png(path: &Path, cancelled: impl Fn() -> bool) -> Result<DecodedPng, String> {
    use std::io::Read;
    let file = File::open(path).map_err(|e| format!("Open PNG: {e}"))?;
    let metadata = file.metadata().map_err(|e| format!("PNG metadata: {e}"))?;
    if !metadata.is_file() || metadata.len() > SAVED_PNG_MAX_BYTES { return Err("PNG exceeds the file limit (128 MiB)".into()); }
    let deadline = Instant::now() + SAVED_PNG_DECODE_LIMIT;
    let input = PngRead { inner: file.take(SAVED_PNG_MAX_BYTES), cancelled: &cancelled, deadline };
    let mut decoder = png::Decoder::new(std::io::BufReader::new(input));
    decoder.set_limits(png::Limits { bytes: 32 * 1024 * 1024 });
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let header = decoder.read_header_info().map_err(|e| format!("PNG header: {e}"))?;
    let pixels = saved_png_pixels(header.width, header.height).ok_or("PNG dimensions exceed the limit (40 MP, 16384 px per side)")?;
    if cancelled() { return Err("PNG decode cancelled".into()); }
    let mut reader = decoder.read_info().map_err(|e| format!("PNG info: {e}"))?;
    if reader.info().animation_control.is_some() { return Err("Animated PNG is not a saved screenshot".into()); }
    let dpi = reader.info().pixel_dims.filter(|d| d.unit == png::Unit::Meter && d.xppu != 0 && d.yppu != 0)
        .map(|d| ((d.xppu as f64 * 0.0254).round() as u32, (d.yppu as f64 * 0.0254).round() as u32));
    let bytes = reader.output_buffer_size();
    if bytes == 0 || bytes > pixels * 4 { return Err("PNG output exceeds the pixel limit".into()); }
    let mut buf = Vec::new();
    buf.try_reserve_exact(bytes).map_err(|_| "Not enough memory to decode PNG")?;
    buf.resize(bytes, 0);
    let info = reader.next_frame(&mut buf).map_err(|e| format!("PNG decode: {e}"))?;
    let channels = info.color_type.samples();
    if info.bit_depth != png::BitDepth::Eight || !(1..=4).contains(&channels) ||
        saved_png_pixels(info.width, info.height).and_then(|n| n.checked_mul(channels)) != Some(info.buffer_size()) ||
        info.buffer_size() > buf.len() || info.color_type == png::ColorType::Indexed {
        return Err("Invalid decoded PNG dimensions or format".into());
    }
    if cancelled() || Instant::now() >= deadline { return Err("PNG decode cancelled or timed out".into()); }
    buf.truncate(info.buffer_size());
    Ok(DecodedPng { width: info.width, height: info.height, dpi, channels, bytes: buf })
}

pub(crate) fn copy_decoded_png_to_clipboard(decoded: DecodedPng, cancelled: impl Fn() -> bool) -> Result<(), String> {
    let img = decoded.into_bgra();
    if cancelled() { return Err("PNG copy cancelled".into()); }
    copy_to_clipboard(&img)
}

fn copy_to_clipboard(img: &ImageBgra) -> Result<(), String> {
    let expected = (img.width as usize)
        .checked_mul(img.height as usize)
        .and_then(|n| n.checked_mul(4))
        .unwrap_or(0);
    if img.width == 0 || img.height == 0 || img.bgra.len() != expected {
        debug_log(&format!(
            "clipboard aborted: invalid image {}x{} len={}",
            img.width,
            img.height,
            img.bgra.len()
        ));
        return Err("Empty or invalid screenshot image".to_string());
    }
    let dib = build_cf_dib(img);
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, dib.len());
        if hmem.is_null() {
            debug_log(&format!("clipboard GlobalAlloc failed err={}", GetLastError()));
            return Err("GlobalAlloc failed".to_string());
        }
        let dst = GlobalLock(hmem) as *mut u8;
        if dst.is_null() {
            let err = GetLastError();
            GlobalFree(hmem);
            debug_log(&format!("clipboard GlobalLock failed err={err}"));
            return Err("GlobalLock failed".to_string());
        }
        std::ptr::copy_nonoverlapping(dib.as_ptr(), dst, dib.len());
        GlobalUnlock(hmem);

        let mut opened = false;
        let mut attempts = 0u32;
        let mut last_err = 0u32;
        for i in 1..=10u32 {
            attempts = i;
            if OpenClipboard(null_mut()) != 0 {
                opened = true;
                break;
            }
            last_err = GetLastError();
            if i < 10 {
                thread::sleep(Duration::from_millis(20));
            }
        }
        if !opened {
            GlobalFree(hmem);
            debug_log(&format!(
                "clipboard OpenClipboard failed attempts={attempts} err={last_err}"
            ));
            return Err("OpenClipboard failed (clipboard busy)".to_string());
        }

        EmptyClipboard();
        let res = SetClipboardData(CF_DIB, hmem);
        let set_err = if res.is_null() { GetLastError() } else { 0 };
        CloseClipboard();
        debug_log(&format!(
            "clipboard OpenClipboard ok attempts={attempts} SetClipboardData(CF_DIB) ok={} err={set_err} bytes={}",
            !res.is_null(),
            dib.len()
        ));
        if res.is_null() {
            GlobalFree(hmem);
            return Err("SetClipboardData failed".to_string());
        }
    }
    Ok(())
}

pub fn encode_png_rgb(img: &ImageBgra) -> Result<Vec<u8>, String> {
    let expected = (img.width as usize)
        .checked_mul(img.height as usize)
        .and_then(|n| n.checked_mul(4))
        .unwrap_or(0);
    if img.width == 0 || img.height == 0 || img.bgra.len() != expected {
        return Err("Empty or invalid screenshot image".to_string());
    }
    let mut rgb = Vec::with_capacity((img.width * img.height * 3) as usize);
    for px in img.bgra.chunks_exact(4) {
        rgb.push(px[2]); // R
        rgb.push(px[1]); // G
        rgb.push(px[0]); // B
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, img.width, img.height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc
            .write_header()
            .map_err(|e| format!("PNG header error: {e}"))?;
        writer
            .write_image_data(&rgb)
            .map_err(|e| format!("PNG write error: {e}"))?;
    }
    Ok(out)
}

fn save_png(img: &ImageBgra, dir: &Path, prefix: &str) -> Result<SavedShot, String> {
    if let Err(e) = fs::create_dir_all(dir) {
        debug_log(&format!("png create_dir_all({}) failed: {e}", dir.display()));
        return Err(format!("Create screenshots dir failed: {e}"));
    }
    let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
    let mut path = dir.join(format!("{prefix}_{stamp}.png"));
    if path.exists() {
        let ms = Local::now().timestamp_subsec_millis();
        path = dir.join(format!("{prefix}_{stamp}-{ms:03}.png"));
    }

    let png_bytes = encode_png_rgb(img)?;
    let file = match File::create(&path) {
        Ok(f) => f,
        Err(e) => {
            debug_log(&format!("png create({}) failed: {e}", path.display()));
            return Err(format!("Create PNG failed: {e}"));
        }
    };
    let mut writer = BufWriter::new(file);
    if let Err(e) = std::io::Write::write_all(&mut writer, &png_bytes) {
        debug_log(&format!("png write({}) failed: {e}", path.display()));
        return Err(format!("Write PNG failed: {e}"));
    }
    debug_log(&format!(
        "png saved path='{}' size={}x{} bytes={}",
        path.display(),
        img.width,
        img.height,
        png_bytes.len()
    ));

    Ok(SavedShot {
        path: Some(path),
        width: img.width,
        height: img.height,
    })
}

pub fn foreground_hwnd() -> isize {
    unsafe { GetForegroundWindow() as isize }
}

pub fn exe_stem_for_hwnd(raw_hwnd: isize) -> Option<String> {
    if raw_hwnd == 0 {
        return None;
    }
    unsafe {
        let hwnd = raw_hwnd as HWND;
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return None;
        }
        let hproc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if hproc.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(hproc, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(hproc);
        if ok == 0 || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        PathBuf::from(full)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
    }
}

fn sanitize_prefix(raw: &str) -> String {
    let stem = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect::<String>();
    if stem.is_empty() || stem.eq_ignore_ascii_case("none") || stem.eq_ignore_ascii_case("unknown")
    {
        "Screenshot".to_string()
    } else {
        stem
    }
}

// --- Native Win32 frozen-screen region selection & annotation overlay ---

const BAR_W: i32 = 503;
const BAR_H: i32 = 38;

#[derive(Clone, Copy)]
enum ToolbarAction {
    Tool(AnnotTool),
    Color(AnnotColor),
    Width(f32),
    Undo,
    Clear,
    Cancel,
}

struct OverlayState {
    w: i32,
    h: i32,
    bright_dc: HDC,
    bright_bmp: HBITMAP,
    bright_old: HGDIOBJ,
    dim_dc: HDC,
    dim_bmp: HBITMAP,
    dim_old: HGDIOBJ,
    back_dc: HDC,
    back_bmp: HBITMAP,
    back_old: HGDIOBJ,
    back_bits: *mut u8,
    border_pen: HPEN,
    badge_brush: HBRUSH,
    badge_font: HFONT,
    toolbar_rect: RECT,
    tool: AnnotTool,
    color: AnnotColor,
    stroke_width: f32,
    annotations: Vec<Annotation>,
    freehand_pts: Vec<(f32, f32)>,
    hover_btn: Option<usize>,
    cursor_cross: HCURSOR,
    cursor_arrow: HCURSOR,
    dragging: bool,
    start_x: i32,
    start_y: i32,
    cur_x: i32,
    cur_y: i32,
    result_rect: Option<(u32, u32, u32, u32)>,
}

impl Drop for OverlayState {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.bright_dc, self.bright_old);
            DeleteObject(self.bright_bmp);
            DeleteDC(self.bright_dc);

            SelectObject(self.dim_dc, self.dim_old);
            DeleteObject(self.dim_bmp);
            DeleteDC(self.dim_dc);

            SelectObject(self.back_dc, self.back_old);
            DeleteObject(self.back_bmp);
            DeleteDC(self.back_dc);

            DeleteObject(self.border_pen);
            DeleteObject(self.badge_brush);
            DeleteObject(self.badge_font);
        }
    }
}

fn toolbar_rect_for_cursor_monitor(vx: i32, vy: i32, vw: i32, vh: i32) -> RECT {
    let (mon_x, mon_y, mon_w) = unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) != 0 {
            let r = mi.rcMonitor;
            (r.left - vx, r.top - vy, (r.right - r.left).max(BAR_W))
        } else {
            (0, 0, vw)
        }
    };
    let left = (mon_x + (mon_w - BAR_W) / 2).clamp(0, (vw - BAR_W).max(0));
    let top = (mon_y + 14).clamp(0, (vh - BAR_H).max(0));
    RECT {
        left,
        top,
        right: left + BAR_W,
        bottom: top + BAR_H,
    }
}

fn toolbar_buttons(bar: RECT) -> [(RECT, ToolbarAction); 15] {
    let y0 = bar.top + 5;
    let y1 = y0 + 28;
    let mut x = bar.left + 6;
    let mut mk = |gap: i32, act: ToolbarAction| {
        let r = RECT {
            left: x,
            top: y0,
            right: x + 28,
            bottom: y1,
        };
        x += 28 + gap;
        (r, act)
    };

    [
        mk(4, ToolbarAction::Tool(AnnotTool::Select)),
        mk(4, ToolbarAction::Tool(AnnotTool::Arrow)),
        mk(4, ToolbarAction::Tool(AnnotTool::Ellipse)),
        mk(4, ToolbarAction::Tool(AnnotTool::Freehand)),
        mk(9, ToolbarAction::Tool(AnnotTool::Blur)),
        mk(4, ToolbarAction::Color(AnnotColor::Red)),
        mk(4, ToolbarAction::Color(AnnotColor::Yellow)),
        mk(4, ToolbarAction::Color(AnnotColor::Green)),
        mk(9, ToolbarAction::Color(AnnotColor::White)),
        mk(4, ToolbarAction::Width(2.0)),
        mk(4, ToolbarAction::Width(4.0)),
        mk(9, ToolbarAction::Width(6.0)),
        mk(4, ToolbarAction::Undo),
        mk(4, ToolbarAction::Clear),
        mk(0, ToolbarAction::Cancel),
    ]
}

fn pt_in_rect(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

unsafe fn force_foreground_window(hwnd: HWND, log: &mut String) -> bool {
    if SetForegroundWindow(hwnd) != 0 {
        *log = "SetForegroundWindow=ok(direct)".to_string();
        return true;
    }
    let fg = GetForegroundWindow();
    let fg_tid = if !fg.is_null() {
        GetWindowThreadProcessId(fg, null_mut())
    } else {
        0
    };
    let cur_tid = GetCurrentThreadId();
    let mut attached = false;
    if fg_tid != 0 && fg_tid != cur_tid {
        attached = AttachThreadInput(cur_tid, fg_tid, 1) != 0;
    }
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
    );
    BringWindowToTop(hwnd);
    let fg_ok = SetForegroundWindow(hwnd) != 0;
    SetFocus(hwnd);
    if attached {
        AttachThreadInput(cur_tid, fg_tid, 0);
    }
    *log = format!(
        "SetForegroundWindow=retry(attached={attached},ok={fg_ok},actual_fg=0x{:X})",
        GetForegroundWindow() as usize
    );
    fg_ok
}

fn fg_covers_cursor_monitor(fg: &ForegroundInfo) -> bool {
    let Some((fl, ft, fr, fb)) = fg.dwm_bounds.or(fg.window_rect) else {
        return false;
    };
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) == 0 {
            return false;
        }
        let m = mi.rcMonitor;
        let mw = (m.right - m.left).max(1) as i64;
        let mh = (m.bottom - m.top).max(1) as i64;
        let ow = (fr.min(m.right) - fl.max(m.left)).max(0) as i64;
        let oh = (fb.min(m.bottom) - ft.max(m.top)).max(0) as i64;
        ow * oh * 10 >= mw * mh * 7
    }
}

fn run_region_overlay(fg: &ForegroundInfo, ctx: &ShotContext) -> Result<Option<ImageBgra>, String> {
    // Capture strictly BEFORE creating or activating the overlay window so fullscreen apps never minimize first.
    let (vx, vy, vw, vh) = virtual_desktop_rect();
    let frozen = capture_rect(vx, vy, vw, vh, ctx)?;
    if OVERLAY_CANCEL_REQUESTED.load(Ordering::Acquire) {
        return Ok(None);
    }

    unsafe {
        let screen_dc = GetDC(null_mut());
        let bright_dc = CreateCompatibleDC(screen_dc);
        let dim_dc = CreateCompatibleDC(screen_dc);
        let back_dc = CreateCompatibleDC(screen_dc);

        let (bright_bmp, bright_bits) = create_topdown_dib(bright_dc, vw, vh);
        let (dim_bmp, dim_bits) = create_topdown_dib(dim_dc, vw, vh);
        let (back_bmp, back_bits) = create_topdown_dib(back_dc, vw, vh);
        ReleaseDC(null_mut(), screen_dc);

        if bright_bmp.is_null()
            || dim_bmp.is_null()
            || back_bmp.is_null()
            || bright_bits.is_null()
            || dim_bits.is_null()
            || back_bits.is_null()
        {
            if !bright_bmp.is_null() {
                DeleteObject(bright_bmp);
            }
            if !dim_bmp.is_null() {
                DeleteObject(dim_bmp);
            }
            if !back_bmp.is_null() {
                DeleteObject(back_bmp);
            }
            if !bright_dc.is_null() {
                DeleteDC(bright_dc);
            }
            if !dim_dc.is_null() {
                DeleteDC(dim_dc);
            }
            if !back_dc.is_null() {
                DeleteDC(back_dc);
            }
            return Err("Failed to allocate overlay bitmaps".to_string());
        }

        std::ptr::copy_nonoverlapping(frozen.bgra.as_ptr(), bright_bits, frozen.bgra.len());
        let dim_slice = std::slice::from_raw_parts_mut(dim_bits, frozen.bgra.len());
        for (dst, src) in dim_slice.chunks_exact_mut(4).zip(frozen.bgra.chunks_exact(4)) {
            dst[0] = ((src[0] as u16 * 135) >> 8) as u8;
            dst[1] = ((src[1] as u16 * 135) >> 8) as u8;
            dst[2] = ((src[2] as u16 * 135) >> 8) as u8;
            dst[3] = 255;
        }

        let bright_old = SelectObject(bright_dc, bright_bmp);
        let dim_old = SelectObject(dim_dc, dim_bmp);
        let back_old = SelectObject(back_dc, back_bmp);

        let font_name: Vec<u16> = "Consolas\0".encode_utf16().collect();
        let badge_font = CreateFontW(
            14,
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            font_name.as_ptr(),
        );

        let mut state = Box::new(OverlayState {
            w: vw,
            h: vh,
            bright_dc,
            bright_bmp,
            bright_old,
            dim_dc,
            dim_bmp,
            dim_old,
            back_dc,
            back_bmp,
            back_old,
            back_bits,
            border_pen: CreatePen(PS_SOLID, 1, 0x00FF_FFFF),
            badge_brush: CreateSolidBrush(0x0014_1414),
            badge_font,
            toolbar_rect: toolbar_rect_for_cursor_monitor(vx, vy, vw, vh),
            tool: AnnotTool::Select,
            color: AnnotColor::Red,
            stroke_width: 4.0,
            annotations: Vec::new(),
            freehand_pts: Vec::new(),
            hover_btn: None,
            cursor_cross: LoadCursorW(null_mut(), IDC_CROSS),
            cursor_arrow: LoadCursorW(null_mut(), IDC_ARROW),
            dragging: false,
            start_x: 0,
            start_y: 0,
            cur_x: 0,
            cur_y: 0,
            result_rect: None,
        });

        let hinst: HINSTANCE = GetModuleHandleW(null());
        let cls_name: Vec<u16> = "monocap_region_overlay\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(overlay_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: state.cursor_cross,
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: cls_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let state_ptr: *mut OverlayState = &mut *state;
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            cls_name.as_ptr(),
            cls_name.as_ptr(),
            WS_POPUP,
            vx,
            vy,
            vw,
            vh,
            null_mut(),
            null_mut(),
            hinst,
            state_ptr as *const _,
        );
        if hwnd.is_null() {
            debug_log(&format!(
                "overlay CreateWindowExW failed err={}",
                GetLastError()
            ));
            return Err("CreateWindowExW for region overlay failed".to_string());
        }
        OVERLAY_HWND.store(hwnd as isize, Ordering::Release);
        if OVERLAY_CANCEL_REQUESTED.load(Ordering::Acquire) {
            DestroyWindow(hwnd);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            return Ok(None);
        }

        let pos_ok = SetWindowPos(hwnd, HWND_TOPMOST, vx, vy, vw, vh, SWP_SHOWWINDOW) != 0;
        let pos_err = if pos_ok { 0 } else { GetLastError() };
        BringWindowToTop(hwnd);
        UpdateWindow(hwnd);

        let mut focus_note = String::new();
        let fg_ok = force_foreground_window(hwnd, &mut focus_note);
        let actual_fg = GetForegroundWindow();
        // Flush any stale Escape press latch before arming the elevated-window polling fallback.
        let _ = GetAsyncKeyState(VK_ESCAPE as i32);
        let esc_hk_ok = RegisterHotKey(hwnd, OVERLAY_ESC_HK_ID, 0, VK_ESCAPE as u32) != 0;
        SetTimer(hwnd, OVERLAY_ESC_TIMER_ID, 30, None);

        debug_log(&format!(
            "overlay shown hwnd=0x{:X} rect=({vx},{vy},{vw}x{vh}) SetWindowPos={pos_ok}(err={pos_err}) {focus_note} esc_hk={esc_hk_ok}",
            hwnd as usize
        ));

        // If an elevated Always-on-Top window covers the active monitor and UIPI blocks our overlay
        // from rising above it, fail cleanly with a clear hint instead of hanging invisibly underneath.
        if fg.is_elevated == Some(true)
            && fg.is_topmost
            && !fg_ok
            && actual_fg != hwnd
            && fg_covers_cursor_monitor(fg)
        {
            debug_log(&format!(
                "overlay aborted: UIPI blocked above elevated topmost window '{}'",
                fg.exe
            ));
            DestroyWindow(hwnd);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            return Err(format!(
                "{} ({}) — {}",
                ctx.lang.pick(
                    "Оверлей области заблокирован Windows UIPI поверх admin-окна",
                    "Region overlay blocked by Windows UIPI over elevated window",
                ),
                fg.exe,
                ctx.lang.pick(
                    "используй PrintScreen или Alt+PrintScreen",
                    "use PrintScreen or Alt+PrintScreen",
                ),
            ));
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Restore focus cleanly back to the fullscreen/foreground app after closing selection overlay.
        mono_core::win::restore_foreground_hwnd(fg.hwnd, hwnd as isize);

        let mut cropped = state
            .result_rect
            .and_then(|(x, y, w, h)| frozen.crop(x, y, w, h));
        if let (Some((cx, cy, _, _)), Some(ref mut img)) = (state.result_rect, cropped.as_mut()) {
            rasterize_annotations_into_bgra(
                &mut img.bgra,
                img.width,
                img.height,
                cx as i32,
                cy as i32,
                &state.annotations,
            );
        }
        Ok(cropped)
    }
}

fn normalized_rect(x0: i32, y0: i32, x1: i32, y1: i32, max_w: i32, max_h: i32) -> (i32, i32, i32, i32) {
    let left = x0.min(x1).clamp(0, max_w);
    let top = y0.min(y1).clamp(0, max_h);
    let right = x0.max(x1).clamp(0, max_w);
    let bottom = y0.max(y1).clamp(0, max_h);
    (left, top, right - left, bottom - top)
}

unsafe fn ellipse_end_with_shift(x0: i32, y0: i32, x1: i32, y1: i32) -> (i32, i32) {
    if (GetKeyState(VK_SHIFT as i32) as u16 & 0x8000) == 0 {
        return (x1, y1);
    }
    let dx = x1 - x0;
    let dy = y1 - y0;
    let side = dx.abs().max(dy.abs());
    (
        x0 + if dx >= 0 { side } else { -side },
        y0 + if dy >= 0 { side } else { -side },
    )
}

unsafe fn build_preview_annotation(st: &OverlayState) -> Option<Annotation> {
    if !st.dragging {
        return None;
    }
    match st.tool {
        AnnotTool::Select => None,
        AnnotTool::Arrow => Some(Annotation::Arrow {
            x0: st.start_x as f32,
            y0: st.start_y as f32,
            x1: st.cur_x as f32,
            y1: st.cur_y as f32,
            color: st.color,
            width: st.stroke_width,
        }),
        AnnotTool::Ellipse => {
            let (ex1, ey1) = ellipse_end_with_shift(st.start_x, st.start_y, st.cur_x, st.cur_y);
            Some(Annotation::Ellipse {
                x0: st.start_x as f32,
                y0: st.start_y as f32,
                x1: ex1 as f32,
                y1: ey1 as f32,
                color: st.color,
                width: st.stroke_width,
            })
        }
        AnnotTool::Freehand => {
            if st.freehand_pts.is_empty() {
                None
            } else {
                Some(Annotation::Freehand {
                    points: st.freehand_pts.clone(),
                    color: st.color,
                    width: st.stroke_width,
                })
            }
        }
        AnnotTool::Blur => Some(Annotation::Blur {
            x0: st.start_x as f32,
            y0: st.start_y as f32,
            x1: st.cur_x as f32,
            y1: st.cur_y as f32,
            block: 10,
        }),
    }
}

unsafe fn handle_toolbar_click(hwnd: HWND, st: &mut OverlayState, x: i32, y: i32) {
    for (r, act) in toolbar_buttons(st.toolbar_rect) {
        if pt_in_rect(&r, x, y) {
            match act {
                ToolbarAction::Tool(t) => st.tool = t,
                ToolbarAction::Color(c) => st.color = c,
                ToolbarAction::Width(w) => st.stroke_width = w,
                ToolbarAction::Undo => {
                    st.annotations.pop();
                }
                ToolbarAction::Clear => {
                    st.annotations.clear();
                }
                ToolbarAction::Cancel => {
                    st.result_rect = None;
                    DestroyWindow(hwnd);
                    return;
                }
            }
            InvalidateRect(hwnd, null(), 0);
            return;
        }
    }
}

unsafe fn draw_toolbar_bg(hdc: HDC, st: &OverlayState) {
    let r = st.toolbar_rect;
    let bg_pen = CreatePen(PS_SOLID, 1, 0x0024_2424);
    let bg_brush = CreateSolidBrush(0x000A_0A0A);
    let old_pen = SelectObject(hdc, bg_pen);
    let old_brush = SelectObject(hdc, bg_brush);
    RoundRect(hdc, r.left, r.top, r.right, r.bottom, 10, 10);
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    DeleteObject(bg_brush);
    DeleteObject(bg_pen);

    let buttons = toolbar_buttons(r);
    let div_brush = CreateSolidBrush(0x0024_2424);
    for sep_idx in [3usize, 7, 10] {
        let sx = buttons[sep_idx].0.right + 4;
        let sep = RECT {
            left: sx,
            top: r.top + 8,
            right: sx + 1,
            bottom: r.bottom - 8,
        };
        FillRect(hdc, &sep, div_brush);
    }
    DeleteObject(div_brush);

    for (idx, (br, act)) in buttons.iter().enumerate() {
        let selected = match act {
            ToolbarAction::Tool(t) => st.tool == *t,
            ToolbarAction::Width(w) => (st.stroke_width - *w).abs() < 0.1,
            _ => false,
        };
        let hovered = st.hover_btn == Some(idx);

        let fill_col = if selected {
            0x00F0_F0F0
        } else if hovered {
            0x0022_2222
        } else {
            0x0014_1414
        };
        let stroke_col = if selected { 0x00F0_F0F0 } else { 0x0024_2424 };
        let pen = CreatePen(PS_SOLID, 1, stroke_col);
        let brush = CreateSolidBrush(fill_col);
        let op = SelectObject(hdc, pen);
        let ob = SelectObject(hdc, brush);
        RoundRect(hdc, br.left, br.top, br.right, br.bottom, 7, 7);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(brush);
        DeleteObject(pen);
    }
}

fn draw_toolbar_icons(bgra: &mut [u8], buf_w: u32, buf_h: u32, st: &OverlayState) {
    let buttons = toolbar_buttons(st.toolbar_rect);
    for (br, act) in buttons {
        let cx = (br.left + br.right) as f32 * 0.5;
        let cy = (br.top + br.bottom) as f32 * 0.5;
        let selected = match act {
            ToolbarAction::Tool(t) => st.tool == t,
            ToolbarAction::Width(w) => (st.stroke_width - w).abs() < 0.1,
            _ => false,
        };
        let fg = if selected { [10, 10, 10] } else { [232, 232, 232] };

        match act {
            ToolbarAction::Tool(AnnotTool::Select) => {
                // Cropper corner brackets
                let d = 6.5;
                let a = 4.2;
                let r = 0.85;
                draw_segment_aa(bgra, buf_w, buf_h, cx - d, cy - d, cx - d + a, cy - d, fg, r);
                draw_segment_aa(bgra, buf_w, buf_h, cx - d, cy - d, cx - d, cy - d + a, fg, r);
                draw_segment_aa(bgra, buf_w, buf_h, cx + d, cy - d, cx + d - a, cy - d, fg, r);
                draw_segment_aa(bgra, buf_w, buf_h, cx + d, cy - d, cx + d, cy - d + a, fg, r);
                draw_segment_aa(bgra, buf_w, buf_h, cx - d, cy + d, cx - d + a, cy + d, fg, r);
                draw_segment_aa(bgra, buf_w, buf_h, cx - d, cy + d, cx - d, cy + d - a, fg, r);
                draw_segment_aa(bgra, buf_w, buf_h, cx + d, cy + d, cx + d - a, cy + d, fg, r);
                draw_segment_aa(bgra, buf_w, buf_h, cx + d, cy + d, cx + d, cy + d - a, fg, r);
            }
            ToolbarAction::Tool(AnnotTool::Arrow) => {
                draw_arrow_aa(bgra, buf_w, buf_h, cx - 6.0, cy + 6.0, cx + 6.0, cy - 6.0, fg, 1.9);
            }
            ToolbarAction::Tool(AnnotTool::Ellipse) => {
                draw_ellipse_aa(bgra, buf_w, buf_h, cx - 6.5, cy - 6.5, cx + 6.5, cy + 6.5, fg, 1.8);
            }
            ToolbarAction::Tool(AnnotTool::Freehand) => {
                let pts = [
                    (cx - 6.5, cy + 3.5),
                    (cx - 2.5, cy - 4.0),
                    (cx + 2.0, cy + 3.5),
                    (cx + 6.5, cy - 3.5),
                ];
                for w in pts.windows(2) {
                    draw_segment_aa(bgra, buf_w, buf_h, w[0].0, w[0].1, w[1].0, w[1].1, fg, 0.95);
                }
            }
            ToolbarAction::Tool(AnnotTool::Blur) => {
                let x0 = (cx - 6.0) as i32;
                let y0 = (cy - 6.0) as i32;
                for gy in 0..3 {
                    for gx in 0..3 {
                        let col = if (gx + gy) % 2 == 0 { fg } else { [100, 100, 110] };
                        for py in (y0 + gy * 4)..(y0 + gy * 4 + 4) {
                            for px in (x0 + gx * 4)..(x0 + gx * 4 + 4) {
                                if px >= 0 && py >= 0 && (px as u32) < buf_w && (py as u32) < buf_h
                                {
                                    let idx = ((py as u32 * buf_w + px as u32) * 4) as usize;
                                    bgra[idx] = col[2];
                                    bgra[idx + 1] = col[1];
                                    bgra[idx + 2] = col[0];
                                    bgra[idx + 3] = 255;
                                }
                            }
                        }
                    }
                }
            }
            ToolbarAction::Color(c) => {
                draw_filled_circle_aa(bgra, buf_w, buf_h, cx, cy, 6.2, c.rgb());
                if st.color == c {
                    draw_ellipse_aa(
                        bgra,
                        buf_w,
                        buf_h,
                        cx - 8.5,
                        cy - 8.5,
                        cx + 8.5,
                        cy + 8.5,
                        [240, 240, 240],
                        1.5,
                    );
                }
            }
            ToolbarAction::Width(w) => {
                let rad = if w < 3.0 {
                    2.0
                } else if w < 5.0 {
                    3.6
                } else {
                    5.4
                };
                draw_filled_circle_aa(bgra, buf_w, buf_h, cx, cy, rad, fg);
            }
            ToolbarAction::Undo => {
                // Curved-style undo arrow pointing left
                draw_segment_aa(bgra, buf_w, buf_h, cx + 5.0, cy + 4.5, cx + 5.0, cy - 1.5, fg, 0.9);
                draw_arrow_aa(bgra, buf_w, buf_h, cx + 5.0, cy - 1.5, cx - 6.0, cy - 1.5, fg, 1.8);
            }
            ToolbarAction::Clear => {
                // Prohibit / clear symbol
                draw_ellipse_aa(bgra, buf_w, buf_h, cx - 6.0, cy - 6.0, cx + 6.0, cy + 6.0, fg, 1.6);
                draw_segment_aa(bgra, buf_w, buf_h, cx - 4.0, cy + 4.0, cx + 4.0, cy - 4.0, fg, 0.85);
            }
            ToolbarAction::Cancel => {
                draw_segment_aa(bgra, buf_w, buf_h, cx - 4.8, cy - 4.8, cx + 4.8, cy + 4.8, fg, 0.95);
                draw_segment_aa(bgra, buf_w, buf_h, cx + 4.8, cy - 4.8, cx - 4.8, cy + 4.8, fg, 0.95);
            }
        }
    }
}

unsafe extern "system" fn overlay_wndproc(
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

    let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayState;
    if state_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *state_ptr;

    match msg {
        WM_CREATE => {
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_ERASEBKGND => 1,
        WM_SETCURSOR => {
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            let mut client_pt = pt;
            ScreenToClient(hwnd, &mut client_pt);
            let cur = if !st.dragging && pt_in_rect(&st.toolbar_rect, client_pt.x, client_pt.y) {
                st.cursor_arrow
            } else {
                st.cursor_cross
            };
            SetCursor(cur);
            1
        }
        WM_LBUTTONDOWN => {
            let x = (lparam as i16) as i32;
            let y = ((lparam >> 16) as i16) as i32;
            if pt_in_rect(&st.toolbar_rect, x, y) {
                handle_toolbar_click(hwnd, st, x, y);
                return 0;
            }
            st.dragging = true;
            st.start_x = x;
            st.start_y = y;
            st.cur_x = x;
            st.cur_y = y;
            if st.tool == AnnotTool::Freehand {
                st.freehand_pts.clear();
                st.freehand_pts.push((x as f32, y as f32));
            }
            SetCapture(hwnd);
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_MOUSEMOVE => {
            let x = (lparam as i16) as i32;
            let y = ((lparam >> 16) as i16) as i32;
            if st.dragging {
                st.cur_x = x;
                st.cur_y = y;
                if st.tool == AnnotTool::Freehand {
                    let push = st
                        .freehand_pts
                        .last()
                        .map(|(lx, ly)| {
                            let dx = x as f32 - *lx;
                            let dy = y as f32 - *ly;
                            dx * dx + dy * dy >= 4.0
                        })
                        .unwrap_or(true);
                    if push {
                        st.freehand_pts.push((x as f32, y as f32));
                    }
                }
                InvalidateRect(hwnd, null(), 0);
            } else {
                let next_hover = if pt_in_rect(&st.toolbar_rect, x, y) {
                    toolbar_buttons(st.toolbar_rect)
                        .iter()
                        .position(|(br, _)| pt_in_rect(br, x, y))
                } else {
                    None
                };
                if next_hover != st.hover_btn {
                    st.hover_btn = next_hover;
                    InvalidateRect(hwnd, &st.toolbar_rect, 0);
                }
            }
            0
        }
        WM_LBUTTONUP => {
            if st.dragging {
                st.dragging = false;
                ReleaseCapture();
                let x1 = (lparam as i16) as i32;
                let y1 = ((lparam >> 16) as i16) as i32;
                match st.tool {
                    AnnotTool::Select => {
                        let (x, y, w, h) =
                            normalized_rect(st.start_x, st.start_y, x1, y1, st.w, st.h);
                        if w >= 4 && h >= 4 {
                            st.result_rect = Some((x as u32, y as u32, w as u32, h as u32));
                        }
                        DestroyWindow(hwnd);
                    }
                    AnnotTool::Arrow => {
                        if (x1 - st.start_x).abs() >= 3 || (y1 - st.start_y).abs() >= 3 {
                            st.annotations.push(Annotation::Arrow {
                                x0: st.start_x as f32,
                                y0: st.start_y as f32,
                                x1: x1 as f32,
                                y1: y1 as f32,
                                color: st.color,
                                width: st.stroke_width,
                            });
                        }
                        InvalidateRect(hwnd, null(), 0);
                    }
                    AnnotTool::Ellipse => {
                        let (ex1, ey1) = ellipse_end_with_shift(st.start_x, st.start_y, x1, y1);
                        if (ex1 - st.start_x).abs() >= 3 && (ey1 - st.start_y).abs() >= 3 {
                            st.annotations.push(Annotation::Ellipse {
                                x0: st.start_x as f32,
                                y0: st.start_y as f32,
                                x1: ex1 as f32,
                                y1: ey1 as f32,
                                color: st.color,
                                width: st.stroke_width,
                            });
                        }
                        InvalidateRect(hwnd, null(), 0);
                    }
                    AnnotTool::Freehand => {
                        if !st.freehand_pts.is_empty() {
                            let points = std::mem::take(&mut st.freehand_pts);
                            st.annotations.push(Annotation::Freehand {
                                points,
                                color: st.color,
                                width: st.stroke_width,
                            });
                        }
                        InvalidateRect(hwnd, null(), 0);
                    }
                    AnnotTool::Blur => {
                        if (x1 - st.start_x).abs() >= 4 && (y1 - st.start_y).abs() >= 4 {
                            st.annotations.push(Annotation::Blur {
                                x0: st.start_x as f32,
                                y0: st.start_y as f32,
                                x1: x1 as f32,
                                y1: y1 as f32,
                                block: 10,
                            });
                        }
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
            }
            0
        }
        WM_RBUTTONDOWN | WM_CANCEL_OVERLAY => {
            cancel_overlay(hwnd, st);
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam as u16;
            let ctrl = (GetKeyState(VK_CONTROL as i32) as u16 & 0x8000) != 0;
            if vk == VK_ESCAPE {
                cancel_overlay(hwnd, st);
            } else if msg == WM_KEYDOWN && !st.dragging {
                match vk {
                    0x31 => {
                        st.tool = AnnotTool::Select;
                        InvalidateRect(hwnd, null(), 0);
                    }
                    0x32 => {
                        st.tool = AnnotTool::Arrow;
                        InvalidateRect(hwnd, null(), 0);
                    }
                    0x33 => {
                        st.tool = AnnotTool::Ellipse;
                        InvalidateRect(hwnd, null(), 0);
                    }
                    0x34 => {
                        st.tool = AnnotTool::Freehand;
                        InvalidateRect(hwnd, null(), 0);
                    }
                    0x35 => {
                        st.tool = AnnotTool::Blur;
                        InvalidateRect(hwnd, null(), 0);
                    }
                    0x5A if ctrl => {
                        st.annotations.pop();
                        InvalidateRect(hwnd, null(), 0);
                    }
                    _ => {}
                }
            }
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);

            if st.tool == AnnotTool::Select {
                BitBlt(st.back_dc, 0, 0, st.w, st.h, st.dim_dc, 0, 0, SRCCOPY);
                if st.dragging {
                    let (x, y, w, h) =
                        normalized_rect(st.start_x, st.start_y, st.cur_x, st.cur_y, st.w, st.h);
                    if w > 0 && h > 0 {
                        BitBlt(st.back_dc, x, y, w, h, st.bright_dc, x, y, SRCCOPY);
                    }
                }
            } else {
                BitBlt(st.back_dc, 0, 0, st.w, st.h, st.bright_dc, 0, 0, SRCCOPY);
            }

            // Flush batched GDI BitBlts before CPU rasterization into back_bits.
            GdiFlush();
            let back_slice =
                std::slice::from_raw_parts_mut(st.back_bits, (st.w as usize) * (st.h as usize) * 4);
            if !st.annotations.is_empty() {
                rasterize_annotations_into_bgra(
                    back_slice,
                    st.w as u32,
                    st.h as u32,
                    0,
                    0,
                    &st.annotations,
                );
            }
            if let Some(preview) = build_preview_annotation(st) {
                rasterize_annotations_into_bgra(
                    back_slice,
                    st.w as u32,
                    st.h as u32,
                    0,
                    0,
                    &[preview],
                );
            }

            if st.tool == AnnotTool::Select && st.dragging {
                let (x, y, w, h) =
                    normalized_rect(st.start_x, st.start_y, st.cur_x, st.cur_y, st.w, st.h);
                if w > 0 && h > 0 {
                    let old_pen = SelectObject(st.back_dc, st.border_pen);
                    let old_brush = SelectObject(st.back_dc, GetStockObject(HOLLOW_BRUSH));
                    windows_sys::Win32::Graphics::Gdi::Rectangle(
                        st.back_dc,
                        x,
                        y,
                        x + w,
                        y + h,
                    );
                    SelectObject(st.back_dc, old_brush);
                    SelectObject(st.back_dc, old_pen);

                    let label = format!(" {w} x {h} ");
                    let wide: Vec<u16> = label.encode_utf16().collect();
                    let badge_w = (wide.len() as i32) * 8 + 8;
                    let badge_h = 22;
                    let bx = x.min(st.w - badge_w);
                    let by = if y >= badge_h + 4 { y - badge_h - 4 } else { y + 4 };
                    let rect = RECT {
                        left: bx,
                        top: by,
                        right: bx + badge_w,
                        bottom: by + badge_h,
                    };
                    FillRect(st.back_dc, &rect, st.badge_brush);
                    let old_font = SelectObject(st.back_dc, st.badge_font);
                    SetBkMode(st.back_dc, TRANSPARENT as i32);
                    SetTextColor(st.back_dc, 0x00F0_F0F0 as COLORREF);
                    TextOutW(st.back_dc, bx + 4, by + 3, wide.as_ptr(), wide.len() as i32);
                    SelectObject(st.back_dc, old_font);
                }
            }

            draw_toolbar_bg(st.back_dc, st);
            GdiFlush();
            draw_toolbar_icons(back_slice, st.w as u32, st.h as u32, st);

            BitBlt(hdc, 0, 0, st.w, st.h, st.back_dc, 0, 0, SRCCOPY);
            EndPaint(hwnd, &ps);
            0
        }
        WM_HOTKEY => {
            if wparam as i32 == OVERLAY_ESC_HK_ID {
                cancel_overlay(hwnd, st);
            }
            0
        }
        WM_TIMER => {
            if wparam == OVERLAY_ESC_TIMER_ID
                && (GetAsyncKeyState(VK_ESCAPE as i32) as u16 & 0x8001) != 0
            {
                cancel_overlay(hwnd, st);
            }
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, OVERLAY_ESC_TIMER_ID);
            UnregisterHotKey(hwnd, OVERLAY_ESC_HK_ID);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn cancel_overlay(hwnd: HWND, st: &mut OverlayState) {
    st.dragging = false;
    ReleaseCapture();
    st.result_rect = None;
    DestroyWindow(hwnd);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_png_copy_uses_original_pixels_not_thumbnail() {
        let png = DecodedPng { width: 2, height: 2, dpi: None, channels: 4,
            bytes: vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 32, 64, 128, 128] };
        let bgra = png.into_bgra();
        assert_eq!((bgra.width, bgra.height), (2, 2));
        assert_eq!(bgra.bgra, [0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 128, 64, 32, 128]);
        let dib = build_cf_dib(&bgra);
        let header = std::mem::size_of::<BITMAPINFOHEADER>();
        assert_eq!(&dib[header..], &[255, 0, 0, 255, 128, 64, 32, 128, 0, 0, 255, 255, 0, 255, 0, 255]);
        assert_eq!(saved_png_pixels(7680, 4320), Some(33_177_600));
        assert_eq!(saved_png_pixels(16_384, 16_384), None);
        assert_eq!(saved_png_pixels(0, 128), None);
        // No real clipboard access in this test.
    }

    #[test]
    fn crop_dib_and_png_roundtrip_match_pixels() {
        // 2x2 top-down BGRA: (0,0)=Red, (1,0)=Green, (0,1)=Blue, (1,1)=White
        let img = ImageBgra {
            width: 2,
            height: 2,
            bgra: vec![
                0, 0, 255, 255,   0, 255, 0, 255,
                255, 0, 0, 255,   255, 255, 255, 255,
            ],
        };
        let cropped = img.crop(1, 0, 1, 2).unwrap();
        assert_eq!(cropped.width, 1);
        assert_eq!(cropped.height, 2);
        // Bottom-up DIB must put row 1 (White) before row 0 (Green).
        let dib = build_cf_dib(&cropped);
        let hdr_len = std::mem::size_of::<BITMAPINFOHEADER>();
        assert_eq!(&dib[hdr_len..hdr_len + 4], &[255, 255, 255, 255]);
        assert_eq!(&dib[hdr_len + 4..hdr_len + 8], &[0, 255, 0, 255]);

        let png_data = encode_png_rgb(&cropped).unwrap();
        assert_eq!(&png_data[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn dxgi_pixel_format_conversions_cover_sdr_10bit_and_hdr() {
        // R8G8B8A8 -> BGRA8
        let rgba8 = [200u8, 100, 50, 128];
        let out = convert_surface_rect_to_bgra(&rgba8, 4, 1, 0, 0, 1, 1, PixelLayout::Rgba8, 1.0)
            .unwrap();
        assert_eq!(out, vec![50, 100, 200, 255]);

        // R10G10B10A2 (SDR): R=1023, G=512, B=0
        let px10: u32 = 1023 | (512 << 10) | (0 << 20) | (3 << 30);
        let out10 = convert_surface_rect_to_bgra(
            &px10.to_le_bytes(),
            4,
            1,
            0,
            0,
            1,
            1,
            PixelLayout::Rgb10A2,
            1.0,
        )
        .unwrap();
        assert_eq!(out10, vec![0, 128, 255, 255]);

        // R16G16B16A16_FLOAT: R=1.0 (0x3C00), G=0.0 (0x0000), B=2.0 HDR (0x4000 -> soft highlight rolloff, not blown-out 255 clip on HDR scale=2.0)
        let mut hdr = Vec::new();
        for h in [0x3C00u16, 0x0000u16, 0x4000u16, 0x3C00u16] {
            hdr.extend_from_slice(&h.to_le_bytes());
        }
        let out_hdr_sdr =
            convert_surface_rect_to_bgra(&hdr, 8, 1, 0, 0, 1, 1, PixelLayout::Rgba16F, 1.0)
                .unwrap();
        assert_eq!(out_hdr_sdr[1], 0);
        assert_eq!(out_hdr_sdr[2], 255);
        assert!(out_hdr_sdr[0] >= 245);

        let out_hdr_scaled =
            convert_surface_rect_to_bgra(&hdr, 8, 1, 0, 0, 1, 1, PixelLayout::Rgba16F, 2.0)
                .unwrap();
        // With SDR white at 2.0 (160 nits), B=2.0 maps to exact SDR white (255), R=1.0 maps to mid-high gray (~188)
        assert_eq!(out_hdr_scaled[0], 255);
        assert!(out_hdr_scaled[2] > 160 && out_hdr_scaled[2] < 220);

        // Negative / NaN f16 clamp safely to 0 without panic
        assert_eq!(scrgb_linear_to_srgb_u8(f16_to_f32(0xBC00), 1.0), 0); // -1.0
        assert_eq!(scrgb_linear_to_srgb_u8(f16_to_f32(0x7E00), 1.0), 0); // NaN
    }

    #[test]
    fn window_bounds_clipping_rejects_empty_and_clips_overhang() {
        assert_eq!(
            clip_window_bounds((-7, -7, 1927, 1087), (0, 0, 1920, 1080)),
            Some((0, 0, 1920, 1080))
        );
        assert_eq!(clip_window_bounds((2000, 0, 2500, 500), (0, 0, 1920, 1080)), None);
        assert_eq!(clip_window_bounds((100, 100, 100, 200), (0, 0, 1920, 1080)), None);
    }

    #[test]
    fn live_capture_virtual_desktop_returns_valid_non_empty_frame() {
        let (vx, vy, vw, vh) = virtual_desktop_rect();
        assert!(vw > 0 && vh > 0, "expected non-empty virtual desktop");
        let ctx = ShotContext {
            hotkey: "test".to_string(),
            mechanism: "unit_test",
            replay_running: false,
            lang: Lang::En,
        };
        let img = capture_rect(vx, vy, vw, vh, &ctx).expect("virtual desktop capture");
        assert_eq!(img.width, vw as u32);
        assert_eq!(img.height, vh as u32);
        assert_eq!(img.bgra.len(), (vw as usize) * (vh as usize) * 4);
        assert!(
            img.bgra.chunks_exact(4).any(|p| p[0] != 0 || p[1] != 0 || p[2] != 0),
            "captured frame should not be completely black"
        );
    }
}
