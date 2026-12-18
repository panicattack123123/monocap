//! Non-activating Win32 OSD toast (`mono` style) shown top-center on the active monitor.

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateRoundRectRgn,
    DeleteDC, DeleteObject, EndPaint, GdiFlush, GetDC, GetMonitorInfoW, InvalidateRect,
    MonitorFromPoint, MonitorFromWindow, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
    SetWindowRgn, TextOutW, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY,
    DIB_RGB_COLORS, HBITMAP, HDC, HFONT, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    PAINTSTRUCT, SRCCOPY, TRANSPARENT,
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

use crate::annotate::{draw_ellipse_aa, draw_filled_circle_aa};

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
    mem_dc: HDC,
    bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    bits: *mut u8,
    visible: bool,
}

impl Drop for OsdState {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old_bmp);
            DeleteObject(self.bmp);
            DeleteDC(self.mem_dc);
            if !self.font.is_null() {
                DeleteObject(self.font);
            }
        }
    }
}

unsafe fn create_toast_dib(dc: HDC) -> (HBITMAP, *mut u8) {
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = TOAST_W;
    bmi.bmiHeader.biHeight = -TOAST_H;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;
    let mut bits = null_mut();
    let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    (bmp, bits as *mut u8)
}

fn render_aa_toast_bg_and_logo(bgra: &mut [u8]) {
    let w = TOAST_W as f32;
    let h = TOAST_H as f32;
    let hw = w * 0.5 - 0.5;
    let hh = h * 0.5 - 0.5;
    let r = 8.5_f32;
    let cx = w * 0.5;
    let cy = h * 0.5;

    for y in 0..TOAST_H {
        let py = y as f32 + 0.5;
        let dy = (py - cy).abs() - (hh - r);
        for x in 0..TOAST_W {
            let px = x as f32 + 0.5;
            let dx = (px - cx).abs() - (hw - r);
            let ox = dx.max(0.0);
            let oy = dy.max(0.0);
            let sdf = (ox * ox + oy * oy).sqrt() + dx.max(dy).min(0.0) - r;

            // Smooth border (#242424 = 36) over dark canvas (#0A0A0A = 10)
            let border_cov = (1.0 - (sdf + 0.2).abs()).clamp(0.0, 1.0);
            let v = (10.0 * (1.0 - border_cov) + 38.0 * border_cov).round() as u8;
            let idx = ((y * TOAST_W + x) * 4) as usize;
            bgra[idx] = v;
            bgra[idx + 1] = v;
            bgra[idx + 2] = v;
            bgra[idx + 3] = 255;
        }
    }

    // Anti-aliased monocap ring + center dot logo
    let uw = TOAST_W as u32;
    let uh = TOAST_H as u32;
    let fg = [240, 240, 240];
    draw_ellipse_aa(bgra, uw, uh, 15.5, 11.5, 30.5, 26.5, fg, 2.0);
    draw_filled_circle_aa(bgra, uw, uh, 23.0, 19.0, 3.0, fg);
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

    let screen_dc = GetDC(null_mut());
    let mem_dc = CreateCompatibleDC(screen_dc);
    let (bmp, bits) = create_toast_dib(screen_dc);
    ReleaseDC(null_mut(), screen_dc);
    if mem_dc.is_null() || bmp.is_null() || bits.is_null() {
        return;
    }
    let old_bmp = SelectObject(mem_dc, bmp);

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
        CLEARTYPE_QUALITY as u32,
        0,
        font_name.as_ptr(),
    );

    let state = Box::new(OsdState {
        font,
        mem_dc,
        bmp,
        old_bmp,
        bits,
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

            GdiFlush();
            let bgra = std::slice::from_raw_parts_mut(st.bits, (TOAST_W * TOAST_H * 4) as usize);
            render_aa_toast_bg_and_logo(bgra);

            let label = OSD_SHARED
                .get()
                .and_then(|m| m.lock().ok().map(|g| g.text.clone()))
                .unwrap_or_default();
            let wide: Vec<u16> = label.encode_utf16().collect();
            let old_font = SelectObject(st.mem_dc, st.font);
            SetBkMode(st.mem_dc, TRANSPARENT as i32);
            SetTextColor(st.mem_dc, 0x00F0_F0F0 as COLORREF);
            TextOutW(st.mem_dc, 40, 10, wide.as_ptr(), wide.len() as i32);
            SelectObject(st.mem_dc, old_font);

            BitBlt(hdc, 0, 0, TOAST_W, TOAST_H, st.mem_dc, 0, 0, SRCCOPY);
            EndPaint(hwnd, &ps);
            0
        }
        WM_DESTROY => 0,
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
