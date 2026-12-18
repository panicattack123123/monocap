//! Non-activating Win32 OSD toast (`mono` style) shown top-center on the active monitor.

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush, DeleteObject,
    Ellipse, EndPaint, GetMonitorInfoW, InvalidateRect, MonitorFromPoint, MonitorFromWindow,
    RoundRect, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, TextOutW, HFONT,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostMessageW, RegisterClassW, SetLayeredWindowAttributes,
    SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, CREATESTRUCTW,
    GWLP_USERDATA, HWND_TOPMOST, LWA_ALPHA, MSG, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_APP, WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_NCCREATE, WM_PAINT,
    WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const TOAST_W: i32 = 224;
const TOAST_H: i32 = 38;
const HOLD_MS: u64 = 1850;
const FADE_MS: u64 = 250;
const TIMER_ID: usize = 1;
const WM_SHOW_OSD: u32 = WM_APP + 10;

struct OsdShared {
    text: String,
    shown_at: Instant,
}

static OSD_HWND: AtomicIsize = AtomicIsize::new(0);
static OSD_SHARED: OnceLock<Mutex<OsdShared>> = OnceLock::new();

pub fn show_replay_saved(text: &str) {
    let lock = OSD_SHARED.get_or_init(|| {
        Mutex::new(OsdShared {
            text: String::new(),
            shown_at: Instant::now(),
        })
    });
    if let Ok(mut g) = lock.lock() {
        g.text = text.to_string();
        g.shown_at = Instant::now();
    }

    let existing = OSD_HWND.load(Ordering::Acquire);
    if existing != 0 {
        unsafe {
            PostMessageW(existing as HWND, WM_SHOW_OSD, 0, 0);
        }
        return;
    }

    thread::spawn(|| unsafe { run_osd_window() });
}

struct OsdState {
    font: HFONT,
    visible: bool,
}

impl Drop for OsdState {
    fn drop(&mut self) {
        unsafe {
            if !self.font.is_null() {
                DeleteObject(self.font);
            }
        }
    }
}

unsafe fn run_osd_window() {
    let hinst: HINSTANCE = GetModuleHandleW(null());
    let cls_name: Vec<u16> = "monocap_osd_toast\0".encode_utf16().collect();
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(osd_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: cls_name.as_ptr(),
    };
    RegisterClassW(&wc);

    let font_name: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
    let font = CreateFontW(
        16,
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

    let state = Box::new(OsdState {
        font,
        visible: false,
    });
    let state_ptr: *mut OsdState = Box::into_raw(state);

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED,
        cls_name.as_ptr(),
        cls_name.as_ptr(),
        WS_POPUP,
        0,
        0,
        TOAST_W,
        TOAST_H,
        null_mut(),
        null_mut(),
        hinst,
        state_ptr as *const _,
    );
    if hwnd.is_null() {
        drop(Box::from_raw(state_ptr));
        return;
    }

    let rgn = CreateRoundRectRgn(0, 0, TOAST_W + 1, TOAST_H + 1, 10, 10);
    SetWindowRgn(hwnd, rgn, 1);
    OSD_HWND.store(hwnd as isize, Ordering::Release);
    PostMessageW(hwnd, WM_SHOW_OSD, 0, 0);

    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    OSD_HWND.store(0, Ordering::Release);
    drop(Box::from_raw(state_ptr));
}

unsafe fn position_on_active_monitor(hwnd: HWND) {
    let fg = GetForegroundWindow();
    let hmon = if !fg.is_null() {
        MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
    } else {
        MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST)
    };
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let (x, y) = if GetMonitorInfoW(hmon, &mut mi) != 0 {
        let r = mi.rcMonitor;
        (r.left + (r.right - r.left - TOAST_W) / 2, r.top + 20)
    } else {
        (40, 20)
    };
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        x,
        y,
        TOAST_W,
        TOAST_H,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
}

unsafe extern "system" fn osd_wndproc(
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

    let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OsdState;
    if state_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *state_ptr;

    match msg {
        WM_CREATE => 0,
        WM_ERASEBKGND => 1,
        WM_SHOW_OSD => {
            position_on_active_monitor(hwnd);
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            st.visible = true;
            InvalidateRect(hwnd, null(), 0);
            SetTimer(hwnd, TIMER_ID, 16, None);
            0
        }
        WM_TIMER => {
            if !st.visible {
                KillTimer(hwnd, TIMER_ID);
                return 0;
            }
            let elapsed = OSD_SHARED
                .get()
                .and_then(|m| m.lock().ok().map(|g| g.shown_at.elapsed()))
                .unwrap_or_else(|| Duration::from_secs(10));
            let ms = elapsed.as_millis() as u64;
            if ms < HOLD_MS {
                return 0;
            }
            let fade_elapsed = ms - HOLD_MS;
            if fade_elapsed >= FADE_MS {
                KillTimer(hwnd, TIMER_ID);
                ShowWindow(hwnd, SW_HIDE);
                st.visible = false;
            } else {
                let alpha = (255.0 * (1.0 - (fade_elapsed as f32 / FADE_MS as f32))).round() as u8;
                SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
            }
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);

            let bg_pen = CreatePen(PS_SOLID, 1, 0x0024_2424);
            let bg_brush = CreateSolidBrush(0x000A_0A0A);
            let op = SelectObject(hdc, bg_pen);
            let ob = SelectObject(hdc, bg_brush);
            RoundRect(hdc, 0, 0, TOAST_W, TOAST_H, 10, 10);
            SelectObject(hdc, ob);
            SelectObject(hdc, op);
            DeleteObject(bg_brush);
            DeleteObject(bg_pen);

            // monocap ring + center dot logo on the left
            let ring_pen = CreatePen(PS_SOLID, 2, 0x00F0_F0F0);
            let ring_brush = CreateSolidBrush(0x000A_0A0A);
            let op2 = SelectObject(hdc, ring_pen);
            let ob2 = SelectObject(hdc, ring_brush);
            Ellipse(hdc, 15, 11, 31, 27);
            SelectObject(hdc, ob2);
            SelectObject(hdc, op2);
            DeleteObject(ring_brush);
            DeleteObject(ring_pen);

            let dot_pen = CreatePen(PS_SOLID, 1, 0x00F0_F0F0);
            let dot_brush = CreateSolidBrush(0x00F0_F0F0);
            let op3 = SelectObject(hdc, dot_pen);
            let ob3 = SelectObject(hdc, dot_brush);
            Ellipse(hdc, 20, 16, 26, 22);
            SelectObject(hdc, ob3);
            SelectObject(hdc, op3);
            DeleteObject(dot_brush);
            DeleteObject(dot_pen);

            let label = OSD_SHARED
                .get()
                .and_then(|m| m.lock().ok().map(|g| g.text.clone()))
                .unwrap_or_default();
            let wide: Vec<u16> = label.encode_utf16().collect();
            let old_font = SelectObject(hdc, st.font);
            SetBkMode(hdc, TRANSPARENT as i32);
            SetTextColor(hdc, 0x00F0_F0F0 as COLORREF);
            let mut text_rect = RECT {
                left: 40,
                top: 10,
                right: TOAST_W - 12,
                bottom: TOAST_H - 8,
            };
            TextOutW(
                hdc,
                text_rect.left,
                text_rect.top,
                wide.as_ptr(),
                wide.len() as i32,
            );
            let _ = &mut text_rect;
            SelectObject(hdc, old_font);

            EndPaint(hwnd, &ps);
            0
        }
        WM_DESTROY => 0,
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
