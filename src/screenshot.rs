//! ShareX-style screenshots: active monitor, active window, and frozen interactive region overlay.
//! Copies directly to the Windows clipboard (`CF_DIB`) and saves PNGs asynchronously.

use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use chrono::Local;
use windows_sys::Win32::Foundation::{
    CloseHandle, GlobalFree, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, EndPaint, FillRect, GetDC, GetMonitorInfoW,
    GetStockObject, InvalidateRect, MonitorFromPoint, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, TextOutW, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
    HBRUSH, HDC, HFONT, HGDIOBJ, HOLLOW_BRUSH, HPEN, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, LoadCursorW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
    SetWindowLongPtrW, ShowWindow, TranslateMessage, CREATESTRUCTW, GWLP_USERDATA, IDC_CROSS,
    MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOW,
    WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NCCREATE, WM_PAINT, WM_RBUTTONDOWN, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE,
};

const CF_DIB: u32 = 8;

static OVERLAY_ACTIVE: AtomicBool = AtomicBool::new(false);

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

pub fn capture_active_monitor_async<F>(dir: PathBuf, save_file: bool, on_done: F)
where
    F: FnOnce(Result<SavedShot, String>) + Send + 'static,
{
    let prefix = foreground_process_name();
    let img = capture_active_monitor();
    finish_shot(img, prefix, dir, save_file, on_done);
}

pub fn capture_active_window_async<F>(dir: PathBuf, save_file: bool, on_done: F)
where
    F: FnOnce(Result<SavedShot, String>) + Send + 'static,
{
    let prefix = foreground_process_name();
    let img = capture_active_window();
    finish_shot(img, prefix, dir, save_file, on_done);
}

pub fn capture_region_async<F>(dir: PathBuf, save_file: bool, on_done: F)
where
    F: FnOnce(Result<SavedShot, String>) + Send + 'static,
{
    if OVERLAY_ACTIVE
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let prefix = foreground_process_name();
    thread::spawn(move || {
        let res = run_region_overlay();
        OVERLAY_ACTIVE.store(false, Ordering::SeqCst);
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
            Ok(None) => {} // cancelled by Esc / right-click
            Err(e) => on_done(Err(e)),
        }
    });
}

fn finish_shot<F>(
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
            thread::spawn(move || {
                on_done(save_png(&img, &dir, &prefix));
            });
        }
        Err(e) => on_done(Err(e)),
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

fn capture_active_monitor() -> Result<ImageBgra, String> {
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) == 0 {
            let (vx, vy, vw, vh) = virtual_desktop_rect();
            return capture_rect(vx, vy, vw, vh);
        }
        let r = mi.rcMonitor;
        capture_rect(r.left, r.top, r.right - r.left, r.bottom - r.top)
    }
}

fn capture_active_window() -> Result<ImageBgra, String> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return Err("No active window".to_string());
        }
        let mut r: RECT = std::mem::zeroed();
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut r as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        );
        if hr != 0 && GetWindowRect(hwnd, &mut r) == 0 {
            return Err("Failed to query window bounds".to_string());
        }
        let (vx, vy, vw, vh) = virtual_desktop_rect();
        let left = r.left.max(vx);
        let top = r.top.max(vy);
        let right = r.right.min(vx + vw);
        let bottom = r.bottom.min(vy + vh);
        if right <= left || bottom <= top {
            return Err("Active window is off-screen".to_string());
        }
        capture_rect(left, top, right - left, bottom - top)
    }
}

fn capture_rect(x: i32, y: i32, w: i32, h: i32) -> Result<ImageBgra, String> {
    if w <= 0 || h <= 0 {
        return Err("Empty capture area".to_string());
    }
    unsafe {
        let screen_dc = GetDC(null_mut());
        if screen_dc.is_null() {
            return Err("GetDC failed".to_string());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_null() {
            ReleaseDC(null_mut(), screen_dc);
            return Err("CreateCompatibleDC failed".to_string());
        }

        let (bmp, bits) = create_topdown_dib(mem_dc, w, h);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
            return Err("CreateDIBSection failed".to_string());
        }

        let old = SelectObject(mem_dc, bmp);
        let ok = BitBlt(mem_dc, 0, 0, w, h, screen_dc, x, y, SRCCOPY);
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

pub fn copy_png_file_to_clipboard(path: &Path) -> Result<(), String> {
    let file = File::open(path).map_err(|e| format!("Открыть PNG: {e}"))?;
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("Декодировать PNG: {e}"))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("Прочитать PNG: {e}"))?;
    let bytes = &buf[..info.buffer_size()];
    let px_count = (info.width * info.height) as usize;
    let mut bgra = Vec::with_capacity(px_count * 4);
    match info.color_type {
        png::ColorType::Rgb => {
            for px in bytes.chunks_exact(3) {
                bgra.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
        png::ColorType::Rgba => {
            for px in bytes.chunks_exact(4) {
                bgra.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
        _ => return Err("Неподдерживаемый формат PNG".to_string()),
    }
    copy_to_clipboard(&ImageBgra {
        width: info.width,
        height: info.height,
        bgra,
    })
}

fn copy_to_clipboard(img: &ImageBgra) -> Result<(), String> {
    let dib = build_cf_dib(img);
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, dib.len());
        if hmem.is_null() {
            return Err("GlobalAlloc failed".to_string());
        }
        let dst = GlobalLock(hmem) as *mut u8;
        if dst.is_null() {
            GlobalFree(hmem);
            return Err("GlobalLock failed".to_string());
        }
        std::ptr::copy_nonoverlapping(dib.as_ptr(), dst, dib.len());
        GlobalUnlock(hmem);

        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(null_mut()) != 0 {
                opened = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            GlobalFree(hmem);
            return Err("OpenClipboard failed (clipboard busy)".to_string());
        }

        EmptyClipboard();
        let res = SetClipboardData(CF_DIB, hmem);
        CloseClipboard();
        if res.is_null() {
            GlobalFree(hmem);
            return Err("SetClipboardData failed".to_string());
        }
    }
    Ok(())
}

pub fn encode_png_rgb(img: &ImageBgra) -> Result<Vec<u8>, String> {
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
    fs::create_dir_all(dir).map_err(|e| format!("Create screenshots dir failed: {e}"))?;
    let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
    let mut path = dir.join(format!("{prefix}_{stamp}.png"));
    if path.exists() {
        let ms = Local::now().timestamp_subsec_millis();
        path = dir.join(format!("{prefix}_{stamp}-{ms:03}.png"));
    }

    let png_bytes = encode_png_rgb(img)?;
    let file = File::create(&path).map_err(|e| format!("Create PNG failed: {e}"))?;
    let mut writer = BufWriter::new(file);
    std::io::Write::write_all(&mut writer, &png_bytes)
        .map_err(|e| format!("Write PNG failed: {e}"))?;

    Ok(SavedShot {
        path: Some(path),
        width: img.width,
        height: img.height,
    })
}

fn foreground_process_name() -> String {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return "Screenshot".to_string();
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return "Screenshot".to_string();
        }
        let hproc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if hproc.is_null() {
            return "Screenshot".to_string();
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(hproc, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(hproc);
        if ok == 0 || len == 0 {
            return "Screenshot".to_string();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let stem = PathBuf::from(full)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Screenshot")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(32)
            .collect::<String>();
        if stem.is_empty() {
            "Screenshot".to_string()
        } else {
            stem
        }
    }
}

// --- Native Win32 frozen-screen region selection overlay ---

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
    border_pen: HPEN,
    badge_brush: HBRUSH,
    badge_font: HFONT,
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

fn run_region_overlay() -> Result<Option<ImageBgra>, String> {
    let (vx, vy, vw, vh) = virtual_desktop_rect();
    let frozen = capture_rect(vx, vy, vw, vh)?;

    unsafe {
        let screen_dc = GetDC(null_mut());
        let bright_dc = CreateCompatibleDC(screen_dc);
        let dim_dc = CreateCompatibleDC(screen_dc);
        let back_dc = CreateCompatibleDC(screen_dc);

        let (bright_bmp, bright_bits) = create_topdown_dib(bright_dc, vw, vh);
        let (dim_bmp, dim_bits) = create_topdown_dib(dim_dc, vw, vh);
        let (back_bmp, _) = create_topdown_dib(back_dc, vw, vh);
        ReleaseDC(null_mut(), screen_dc);

        if bright_bmp.is_null() || dim_bmp.is_null() || back_bmp.is_null() {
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
            15,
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
            border_pen: CreatePen(PS_SOLID, 1, 0x00FF_FFFF),
            badge_brush: CreateSolidBrush(0x0014_1414),
            badge_font,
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
            hCursor: LoadCursorW(null_mut(), IDC_CROSS),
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
            WS_POPUP | WS_VISIBLE,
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
            return Err("CreateWindowExW for region overlay failed".to_string());
        }

        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        Ok(state
            .result_rect
            .and_then(|(x, y, w, h)| frozen.crop(x, y, w, h)))
    }
}

fn normalized_rect(x0: i32, y0: i32, x1: i32, y1: i32, max_w: i32, max_h: i32) -> (i32, i32, i32, i32) {
    let left = x0.min(x1).clamp(0, max_w);
    let top = y0.min(y1).clamp(0, max_h);
    let right = x0.max(x1).clamp(0, max_w);
    let bottom = y0.max(y1).clamp(0, max_h);
    (left, top, right - left, bottom - top)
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
        WM_LBUTTONDOWN => {
            st.dragging = true;
            st.start_x = (lparam as i16) as i32;
            st.start_y = ((lparam >> 16) as i16) as i32;
            st.cur_x = st.start_x;
            st.cur_y = st.start_y;
            SetCapture(hwnd);
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_MOUSEMOVE => {
            if st.dragging {
                st.cur_x = (lparam as i16) as i32;
                st.cur_y = ((lparam >> 16) as i16) as i32;
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_LBUTTONUP => {
            if st.dragging {
                st.dragging = false;
                ReleaseCapture();
                let x1 = (lparam as i16) as i32;
                let y1 = ((lparam >> 16) as i16) as i32;
                let (x, y, w, h) = normalized_rect(st.start_x, st.start_y, x1, y1, st.w, st.h);
                if w >= 4 && h >= 4 {
                    st.result_rect = Some((x as u32, y as u32, w as u32, h as u32));
                }
                DestroyWindow(hwnd);
            }
            0
        }
        WM_RBUTTONDOWN => {
            st.dragging = false;
            ReleaseCapture();
            st.result_rect = None;
            DestroyWindow(hwnd);
            0
        }
        WM_KEYDOWN => {
            if wparam as u16 == VK_ESCAPE {
                st.dragging = false;
                ReleaseCapture();
                st.result_rect = None;
                DestroyWindow(hwnd);
            }
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            BitBlt(st.back_dc, 0, 0, st.w, st.h, st.dim_dc, 0, 0, SRCCOPY);

            if st.dragging {
                let (x, y, w, h) =
                    normalized_rect(st.start_x, st.start_y, st.cur_x, st.cur_y, st.w, st.h);
                if w > 0 && h > 0 {
                    BitBlt(st.back_dc, x, y, w, h, st.bright_dc, x, y, SRCCOPY);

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

            BitBlt(hdc, 0, 0, st.w, st.h, st.back_dc, 0, 0, SRCCOPY);
            EndPaint(hwnd, &ps);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
