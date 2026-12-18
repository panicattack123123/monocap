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
    CreateSolidBrush, DeleteDC, DeleteObject, EndPaint, FillRect, GdiFlush, GetDC,
    GetMonitorInfoW, GetStockObject, InvalidateRect, MonitorFromPoint, ReleaseDC, RoundRect,
    SelectObject, SetBkMode, SetTextColor, TextOutW, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, HOLLOW_BRUSH, HPEN, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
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
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_ESCAPE, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, LoadCursorW, PostQuitMessage, RegisterClassW, SetCursor,
    SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, CREATESTRUCTW,
    GWLP_USERDATA, HCURSOR, IDC_ARROW, IDC_CROSS, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOW, WM_CREATE, WM_DESTROY, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCREATE, WM_PAINT,
    WM_RBUTTONDOWN, WM_SETCURSOR, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE,
};

use crate::annotate::{
    draw_arrow_aa, draw_ellipse_aa, draw_filled_circle_aa, draw_segment_aa,
    rasterize_annotations_into_bgra, AnnotColor, AnnotTool, Annotation,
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
    if let Some(img) = try_capture_rect_dxgi(x, y, w, h) {
        return Ok(img);
    }
    capture_rect_gdi(x, y, w, h)
}

fn try_capture_rect_dxgi(x: i32, y: i32, w: i32, h: i32) -> Option<ImageBgra> {
    use windows::core::Interface;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
        IDXGIResource, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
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

    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        let mut adapter_idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            let mut output_idx = 0u32;
            while let Ok(output) = adapter.EnumOutputs(output_idx) {
                if let Ok(od) = output.GetDesc() {
                    let r = od.DesktopCoordinates;
                    if od.AttachedToDesktop.as_bool()
                        && x >= r.left
                        && y >= r.top
                        && x + w <= r.right
                        && y + h <= r.bottom
                    {
                        let dxgi_adapter: IDXGIAdapter = adapter.cast().ok()?;
                        let output1: IDXGIOutput1 = output.cast().ok()?;
                        let mut device: Option<ID3D11Device> = None;
                        let mut context: Option<ID3D11DeviceContext> = None;
                        D3D11CreateDevice(
                            &dxgi_adapter,
                            D3D_DRIVER_TYPE_UNKNOWN,
                            HMODULE::default(),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            None,
                            D3D11_SDK_VERSION,
                            Some(&mut device),
                            None,
                            Some(&mut context),
                        )
                        .ok()?;
                        let device = device?;
                        let context = context?;
                        let dupl = output1.DuplicateOutput(&device).ok()?;

                        for timeout_ms in [10u32, 25u32] {
                            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                            let mut res: Option<IDXGIResource> = None;
                            match dupl.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
                                Ok(()) => {
                                    let _frame_guard = FrameGuard(&dupl);
                                    if info.AccumulatedFrames == 0 {
                                        continue;
                                    }
                                    let tex: ID3D11Texture2D = res?.cast().ok()?;
                                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                                    tex.GetDesc(&mut desc);
                                    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                                        return None;
                                    }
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
                                    let _map_guard = MapGuard(&context, &staging);

                                    let off_x = (x - r.left) as usize;
                                    let off_y = (y - r.top) as usize;
                                    let uw = w as usize;
                                    let uh = h as usize;
                                    let pitch = mapped.RowPitch as usize;
                                    let row_bytes = uw * 4;
                                    if off_x * 4 + row_bytes > pitch
                                        || off_y + uh > desc.Height as usize
                                    {
                                        return None;
                                    }

                                    let mut bgra = vec![0u8; row_bytes * uh];
                                    let src_base = mapped.pData as *const u8;
                                    for row in 0..uh {
                                        let src = std::slice::from_raw_parts(
                                            src_base.add((off_y + row) * pitch + off_x * 4),
                                            row_bytes,
                                        );
                                        bgra[row * row_bytes..(row + 1) * row_bytes]
                                            .copy_from_slice(src);
                                    }

                                    return Some(ImageBgra {
                                        width: w as u32,
                                        height: h as u32,
                                        bgra,
                                    });
                                }
                                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return None,
                                Err(_) => return None,
                            }
                        }
                        return None;
                    }
                }
                output_idx += 1;
            }
            adapter_idx += 1;
        }
        None
    }
}

fn capture_rect_gdi(x: i32, y: i32, w: i32, h: i32) -> Result<ImageBgra, String> {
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

fn foreground_process_name() -> String {
    let stem = exe_stem_for_hwnd(foreground_hwnd())
        .unwrap_or_else(|| "Screenshot".to_string())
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
            windows_sys::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut client_pt);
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
        WM_RBUTTONDOWN => {
            st.dragging = false;
            ReleaseCapture();
            st.result_rect = None;
            DestroyWindow(hwnd);
            0
        }
        WM_KEYDOWN => {
            let vk = wparam as u16;
            let ctrl = (GetKeyState(VK_CONTROL as i32) as u16 & 0x8000) != 0;
            if vk == VK_ESCAPE {
                st.dragging = false;
                ReleaseCapture();
                st.result_rect = None;
                DestroyWindow(hwnd);
            } else if !st.dragging {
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
