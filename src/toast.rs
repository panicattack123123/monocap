//! Non-activating Win32 OSD toast (`mono` style) with per-pixel alpha (`UpdateLayeredWindow`)
//! and smooth 120 Hz slide+fade animation, shown top-center on the active monitor.

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, GdiFlush, GetDC,
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, TextOutW, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    BLENDFUNCTION, CLEARTYPE_QUALITY, DIB_RGB_COLORS, HBITMAP, HDC, HFONT, HGDIOBJ, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostMessageW, RegisterClassW, SetTimer, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TranslateMessage, UpdateLayeredWindow, CREATESTRUCTW,
    GWLP_USERDATA, HWND_TOPMOST, MA_NOACTIVATE, MSG, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE,
    SW_SHOWNOACTIVATE, ULW_ALPHA, WM_APP, WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_MOUSEACTIVATE,
    WM_NCCREATE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::annotate::draw_filled_circle_aa;

const TOAST_W: i32 = 224;
const TOAST_H: i32 = 38;
const IN_MS: u64 = 150;
const HOLD_MS: u64 = 1500;
const OUT_MS: u64 = 180;
const TIMER_ID: usize = 1;
const TIMER_INTERVAL_MS: u32 = 8;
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
    text_dc: HDC,
    text_bmp: HBITMAP,
    old_text_bmp: HGDIOBJ,
    text_bits: *mut u8,
    target_x: i32,
    target_y: i32,
    visible: bool,
    hold_rendered: bool,
}

impl Drop for OsdState {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old_bmp);
            DeleteObject(self.bmp);
            DeleteDC(self.mem_dc);

            SelectObject(self.text_dc, self.old_text_bmp);
            DeleteObject(self.text_bmp);
            DeleteDC(self.text_dc);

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

unsafe fn render_osd_frame(st: &mut OsdState, label: &str) {
    let len = (TOAST_W * TOAST_H * 4) as usize;
    let bgra = std::slice::from_raw_parts_mut(st.bits, len);
    let text_buf = std::slice::from_raw_parts_mut(st.text_bits, len);

    // 1. Render per-pixel premultiplied rounded-rect SDF matching Neutral Studio Dark / Light
    let th = mono_core::theme::ThemeConfig::load().tokens();
    let (bg_r, bg_g, bg_b) = (th.surface.r() as f32, th.surface.g() as f32, th.surface.b() as f32);
    let (bd_r, bd_g, bd_b) = (th.border.r() as f32, th.border.g() as f32, th.border.b() as f32);
    let w = TOAST_W as f32;
    let h = TOAST_H as f32;
    let hw = w * 0.5 - 0.5;
    let hh = h * 0.5 - 0.5;
    let r = th.radius_card;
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

            let shape_cov = (0.5 - sdf).clamp(0.0, 1.0);
            let idx = ((y * TOAST_W + x) * 4) as usize;
            if shape_cov <= 0.002 {
                bgra[idx] = 0;
                bgra[idx + 1] = 0;
                bgra[idx + 2] = 0;
                bgra[idx + 3] = 0;
                continue;
            }
            let border_cov = (1.0 - (sdf + 0.35).abs()).clamp(0.0, 1.0);
            let cr = bg_r * (1.0 - border_cov) + bd_r * border_cov;
            let cg = bg_g * (1.0 - border_cov) + bd_g * border_cov;
            let cb = bg_b * (1.0 - border_cov) + bd_b * border_cov;
            let a = (shape_cov * 255.0).round() as u8;
            bgra[idx] = (cb * shape_cov).round() as u8;
            bgra[idx + 1] = (cg * shape_cov).round() as u8;
            bgra[idx + 2] = (cr * shape_cov).round() as u8;
            bgra[idx + 3] = a;
        }
    }

    // 2. Semantic `ok` status indicator dot
    let uw = TOAST_W as u32;
    let uh = TOAST_H as u32;
    let ok_rgb = [th.ok.r(), th.ok.g(), th.ok.b()];
    draw_filled_circle_aa(bgra, uw, uh, 22.0, 19.0, 4.5, ok_rgb);

    // 3. Render text into scratch DIB and alpha-composite onto premultiplied bgra
    text_buf.fill(0);
    let wide: Vec<u16> = label.encode_utf16().collect();
    let old_font = SelectObject(st.text_dc, st.font);
    SetBkMode(st.text_dc, TRANSPARENT as i32);
    SetTextColor(st.text_dc, 0x00FF_FFFF as COLORREF);
    TextOutW(st.text_dc, 38, 10, wide.as_ptr(), wide.len() as i32);
    SelectObject(st.text_dc, old_font);
    GdiFlush();

    let (fg_b, fg_g, fg_r) = (th.text.b() as f32, th.text.g() as f32, th.text.r() as f32);
    for i in (0..len).step_by(4) {
        let cov = text_buf[i + 1];
        if cov > 0 {
            let ta = cov as f32 / 255.0;
            let inv = 1.0 - ta;
            bgra[i] = (bgra[i] as f32 * inv + fg_b * ta + 0.5).min(255.0) as u8;
            bgra[i + 1] = (bgra[i + 1] as f32 * inv + fg_g * ta + 0.5).min(255.0) as u8;
            bgra[i + 2] = (bgra[i + 2] as f32 * inv + fg_r * ta + 0.5).min(255.0) as u8;
            bgra[i + 3] = 255;
        }
    }
}

unsafe fn active_monitor_target() -> (i32, i32) {
    let fg = GetForegroundWindow();
    let hmon = if !fg.is_null() {
        MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
    } else {
        MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST)
    };
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(hmon, &mut mi) != 0 {
        let r = mi.rcMonitor;
        (r.left + (r.right - r.left - TOAST_W) / 2, r.top + 20)
    } else {
        (40, 20)
    }
}

unsafe fn apply_layered(hwnd: HWND, st: &OsdState, y: i32, alpha: u8) {
    let mut pt_dst = POINT { x: st.target_x, y };
    let mut sz = SIZE {
        cx: TOAST_W,
        cy: TOAST_H,
    };
    let mut pt_src = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    UpdateLayeredWindow(
        hwnd,
        null_mut(),
        &mut pt_dst,
        &mut sz,
        st.mem_dc,
        &mut pt_src,
        0,
        &blend,
        ULW_ALPHA,
    );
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
    let text_dc = CreateCompatibleDC(screen_dc);
    let (bmp, bits) = create_toast_dib(screen_dc);
    let (text_bmp, text_bits) = create_toast_dib(screen_dc);
    ReleaseDC(null_mut(), screen_dc);

    if mem_dc.is_null()
        || text_dc.is_null()
        || bmp.is_null()
        || text_bmp.is_null()
        || bits.is_null()
        || text_bits.is_null()
    {
        if !bmp.is_null() {
            DeleteObject(bmp);
        }
        if !text_bmp.is_null() {
            DeleteObject(text_bmp);
        }
        if !mem_dc.is_null() {
            DeleteDC(mem_dc);
        }
        if !text_dc.is_null() {
            DeleteDC(text_dc);
        }
        return;
    }
    let old_bmp = SelectObject(mem_dc, bmp);
    let old_text_bmp = SelectObject(text_dc, text_bmp);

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
        text_dc,
        text_bmp,
        old_text_bmp,
        text_bits,
        target_x: 0,
        target_y: 20,
        visible: false,
        hold_rendered: false,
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
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        WM_SHOW_OSD => {
            let was_visible = st.visible;
            st.hold_rendered = false;
            let (tx, ty) = active_monitor_target();
            st.target_x = tx;
            st.target_y = ty;

            let label = OSD_SHARED
                .get()
                .and_then(|m| {
                    m.lock().ok().map(|mut g| {
                        if was_visible {
                            g.shown_at = Instant::now() - Duration::from_millis(IN_MS);
                        }
                        g.text.clone()
                    })
                })
                .unwrap_or_default();

            render_osd_frame(st, &label);
            let show_y = if was_visible {
                apply_layered(hwnd, st, st.target_y, 255);
                st.hold_rendered = true;
                st.target_y
            } else {
                apply_layered(hwnd, st, st.target_y - 14, 0);
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                st.target_y - 14
            };
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                st.target_x,
                show_y,
                TOAST_W,
                TOAST_H,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            st.visible = true;
            let first_tick = if was_visible { HOLD_MS as u32 } else { TIMER_INTERVAL_MS };
            SetTimer(hwnd, TIMER_ID, first_tick, None);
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

            if ms < IN_MS {
                let p = ms as f32 / IN_MS as f32;
                let ease_out = 1.0 - (1.0 - p).powi(3);
                let y = st.target_y - ((1.0 - ease_out) * 14.0).round() as i32;
                let alpha = (255.0 * ease_out).round() as u8;
                apply_layered(hwnd, st, y, alpha);
            } else if ms < IN_MS + HOLD_MS {
                if !st.hold_rendered {
                    apply_layered(hwnd, st, st.target_y, 255);
                    st.hold_rendered = true;
                }
                // Sleep cleanly until fade-out begins instead of redrawing 120Hz while static.
                let rem = (IN_MS + HOLD_MS - ms).max(16) as u32;
                SetTimer(hwnd, TIMER_ID, rem, None);
            } else {
                if st.hold_rendered {
                    st.hold_rendered = false;
                    SetTimer(hwnd, TIMER_ID, TIMER_INTERVAL_MS, None);
                }
                let out_ms = ms - IN_MS - HOLD_MS;
                if out_ms >= OUT_MS {
                    KillTimer(hwnd, TIMER_ID);
                    ShowWindow(hwnd, SW_HIDE);
                    st.visible = false;
                } else {
                    let p = out_ms as f32 / OUT_MS as f32;
                    let ease_in = p * p;
                    let y = st.target_y - (ease_in * 9.0).round() as i32;
                    let alpha = (255.0 * (1.0 - ease_in)).round() as u8;
                    apply_layered(hwnd, st, y, alpha);
                }
            }
            0
        }
        WM_DESTROY => 0,
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
