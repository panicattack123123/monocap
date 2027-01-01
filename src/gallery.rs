//! Saved media browser: bounded background decoding of saved files only.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, atomic::{AtomicU64, Ordering}, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use chrono::{DateTime, Local};
use eframe::egui::{self, Align, ColorImage, Frame, Layout, RichText, Sense, TextureHandle, TextureOptions, Vec2};
use mono_core::theme::{active_tokens, init_suite_theme, font_mono_medium, ThemeConfig};
use mono_core::widgets::{mini_tag, mono_card};
use crate::tray::RecentItem;
use crate::ui::{draw_cap_header, draw_overview_controls, HeaderAction, OverviewAction, Tab, secondary_btn};
use crate::i18n::Lang;
const W: usize = 256;
const H: usize = 144;
const FRAME_BYTES: usize = W * H * 4;
const MAX_CLIPS: usize = 300;
const PRESS_RELEASE: &str = "https://github.com/panicattack123123/monopress/releases/latest";
const CACHE_LIMIT: usize = 40;
const QUEUE_LIMIT: usize = 8;
const SCAN_INTERVAL: Duration = Duration::from_secs(3);
const PROCESS_LIMIT: Duration = Duration::from_secs(7);
const COMPACT_ROW_HEIGHT: f32 = 68.5;
// The outer Overview scroll area can grow on small windows. Its clip rect
// is the actual viewport, whereas available_height() may be unbounded.
fn history_viewport_height(viewport: f32, page_top: f32, list_top: f32, reserve: f32) -> f32 {
    let remaining = viewport - (list_top - page_top).max(0.0) - reserve;
    if remaining.is_finite() { remaining.max(2.0 * COMPACT_ROW_HEIGHT) }
    else { 4.0 * COMPACT_ROW_HEIGHT }
}
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct ClipKey { path: PathBuf, size: u64, modified: Option<SystemTime> }
impl ClipKey {
    fn from_path(path: PathBuf) -> Option<Self> {
        let metadata = fs::symlink_metadata(&path).ok()?;
        if !metadata.file_type().is_file() { return None; }
        Some(Self { path, size: metadata.len(), modified: metadata.modified().ok() })
    }
    fn name(&self) -> String { self.path.file_name().unwrap_or_default().to_string_lossy().into_owned() }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MediaKind { Video, Image }
impl ClipKey {
    fn kind(&self) -> MediaKind {
        if saved_png(&self.path) { MediaKind::Image } else { MediaKind::Video }
    }
    fn tag(&self) -> &'static str { match self.kind() { MediaKind::Video => "MP4", MediaKind::Image => "PNG" } }
}
fn saved_png(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    name.ends_with(".png") && !name.starts_with('.') && !name.ends_with(".tmp.png")
}
fn saved_mp4(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    name.ends_with(".mp4") && !name.starts_with('.') && !name.ends_with(".tmp.mp4")
}
fn scan(dir: &Path, cancelled: impl Fn() -> bool) -> io::Result<(Vec<ClipKey>, usize)> {
    let files = match fs::read_dir(dir) {
        Ok(files) => files,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(e) => return Err(e),
    };
    let mut latest = Vec::new();
    let mut total = 0usize;
    for entry in files {
        if cancelled() { return Err(io::Error::new(io::ErrorKind::Interrupted, "gallery closed")); }
        let Ok(entry) = entry else { continue; };
        let path = entry.path();
        if !saved_mp4(&path) { continue; }
        let Some(key) = ClipKey::from_path(path) else { continue; };
        total += 1;
        latest.push(key);
        if latest.len() >= MAX_CLIPS * 2 {
            sort_clips(&mut latest); latest.truncate(MAX_CLIPS);
        }
    }
    sort_clips(&mut latest); latest.truncate(MAX_CLIPS);
    Ok((latest, total))
}
fn session_clips(paths: Vec<PathBuf>, cancelled: impl Fn() -> bool) -> Vec<ClipKey> {
    let mut seen = HashSet::new();
    paths.into_iter().take(32).take_while(|_| !cancelled())
        .filter(|path| (saved_mp4(path) || saved_png(path)) && seen.insert(path.clone()))
        .filter_map(ClipKey::from_path).collect()
}
fn sort_clips(clips: &mut [ClipKey]) {
    clips.sort_unstable_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.path.cmp(&b.path)));
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewError { MissingTool, Unreadable, Timeout }
#[derive(Clone, Copy)]
struct ImageInfo { width: u32, height: u32, dpi: Option<(u32, u32)> }
struct Preview { duration: Option<f64>, image: Option<ImageInfo>, rgba: Option<Vec<u8>>, error: Option<PreviewError> }

fn failed_preview(error: PreviewError) -> Preview {
    Preview { duration: None, image: None, rgba: None, error: Some(error) }
}
fn png_thumbnail(decoded: &crate::screenshot::DecodedPng) -> Vec<u8> {
    let (width, height) = (decoded.width as usize, decoded.height as usize);
    let scale = (W as f64 / width as f64).min(H as f64 / height as f64);
    let tw = ((width as f64 * scale).round() as usize).clamp(1, W);
    let th = ((height as f64 * scale).round() as usize).clamp(1, H);
    let (left, top) = ((W - tw) / 2, (H - th) / 2);
    // Four bounded samples per destination pixel; transparent letterboxing
    // preserves the aspect ratio of screenshots from portrait/ultrawide displays.
    let mut rgba = vec![0; FRAME_BYTES];
    for y in 0..th {
        for x in 0..tw {
            let mut premul = [0u32; 3];
            let mut alpha = 0u32;
            for dy in [1, 3] {
                for dx in [1, 3] {
                    let sx = ((4 * x + dx) * width / (4 * tw)).min(width - 1);
                    let sy = ((4 * y + dy) * height / (4 * th)).min(height - 1);
                    let [r, g, b, a] = decoded.rgba_at(sx, sy);
                    let a = a as u32;
                    alpha += a;
                    for (dst, v) in premul.iter_mut().zip([r, g, b]) { *dst += v as u32 * a; }
                }
            }
            let at = ((top + y) * W + left + x) * 4;
            if alpha > 0 {
                for c in 0..3 { rgba[at + c] = (premul[c] / alpha) as u8; }
                rgba[at + 3] = (alpha / 4) as u8;
            }
        }
    }
    rgba
}
fn preview_png(key: &ClipKey, cancelled: impl Fn() -> bool) -> Preview {
    if cancelled() || key.size == 0 || ClipKey::from_path(key.path.clone()).as_ref() != Some(key) {
        return failed_preview(PreviewError::Unreadable);
    }
    let Ok(decoded) = crate::screenshot::decode_saved_png(&key.path, &cancelled) else { return failed_preview(PreviewError::Unreadable); };
    if cancelled() || ClipKey::from_path(key.path.clone()).as_ref() != Some(key) {
        return failed_preview(PreviewError::Unreadable);
    }
    let image = ImageInfo { width: decoded.width, height: decoded.height, dpi: decoded.dpi };
    Preview { duration: None, image: Some(image), rgba: Some(png_thumbnail(&decoded)), error: None }
}

fn read_capped(mut reader: impl Read, cap: usize) -> Vec<u8> {
    let mut dst = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => dst.extend_from_slice(&buf[..cap.saturating_sub(dst.len()).min(n)]),
        }
    }
    dst
}
fn duration_from_log(log: &[u8]) -> Option<f64> {
    let text = String::from_utf8_lossy(log);
    let time = text.lines().find_map(|line| line.trim_start().strip_prefix("Duration: "))?;
    let time = time.split(',').next()?.trim();
    let mut parts = time.split(':');
    let hrs: f64 = parts.next()?.parse().ok()?;
    let mins: f64 = parts.next()?.parse().ok()?;
    let secs: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hrs < 0.0 || !(0.0..60.0).contains(&mins) || !(0.0..60.0).contains(&secs) { return None; }
    let duration = hrs * 3600.0 + mins * 60.0 + secs;
    (duration.is_finite() && duration > 0.0).then_some(duration)
}
fn preview(ffmpeg: Option<&Path>, clip: &ClipKey, cancelled: impl Fn() -> bool) -> Preview {
    let failure = failed_preview;
    if clip.size == 0 || ClipKey::from_path(clip.path.clone()).as_ref() != Some(clip) { return failure(PreviewError::Unreadable); }
    let Some(exe) = ffmpeg else { return failure(PreviewError::MissingTool); };
    if cancelled() { return failure(PreviewError::Unreadable); }
    // Local MP4 only, no shell or hardware decoder competition with capture.
    let filter = format!("scale={W}:{H}:force_original_aspect_ratio=decrease,pad={W}:{H}:(ow-iw)/2:(oh-ih)/2");
    let child = Command::new(exe)
        .args(["-hide_banner", "-nostdin", "-nostats", "-loglevel", "info", "-protocol_whitelist", "file,pipe", "-threads", "1", "-f", "mov", "-i"])
        .arg(&clip.path)
        .args(["-map", "0:v:0", "-an", "-sn", "-dn", "-frames:v", "1", "-filter_threads", "1", "-vf"]).arg(filter)
        .args(["-pix_fmt", "rgba", "-threads", "1", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS).spawn();
    let Ok(mut child) = child else { return failure(PreviewError::MissingTool); };
    // Same kill-on-close Win32 job used by replay, so even process exit
    // tears down an in-flight thumbnail decoder.
    let job = crate::replay::ProcessJob::new();
    if let Some(job) = &job { job.assign(&child); }
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out = thread::spawn(move || read_capped(stdout, FRAME_BYTES + 1));
    let err = thread::spawn(move || read_capped(stderr, 32 * 1024));
    let deadline = Instant::now() + PROCESS_LIMIT;
    let (ok, timed_out) = loop {
        if cancelled() || Instant::now() >= deadline {
            let _ = child.kill(); let _ = child.wait(); break (false, true);
        }
        match child.try_wait() {
            Ok(Some(status)) => break (status.success(), false),
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(_) => { let _ = child.kill(); let _ = child.wait(); break (false, false); }
        }
    };
    let rgba = out.join().unwrap_or_default();
    let log = err.join().unwrap_or_default();
    if ClipKey::from_path(clip.path.clone()).as_ref() != Some(clip) { return failure(PreviewError::Unreadable); }
    let duration = duration_from_log(&log);
    let decoded = ok && rgba.len() == FRAME_BYTES;
    Preview { duration, image: None, rgba: decoded.then_some(rgba), error: if decoded { None } else if timed_out { Some(PreviewError::Timeout) } else { Some(PreviewError::Unreadable) } }
}

enum Work { Scan(u64, PathBuf), Recent(u64, Vec<PathBuf>), Preview(u64, ClipKey), CopyPng(u64, ClipKey) }
enum Event { Scanned(u64, io::Result<(Vec<ClipKey>, usize)>), Previewed(u64, ClipKey, Preview), CopiedPng(u64, Result<(), String>) }
struct Worker { tx: mpsc::SyncSender<Work>, rx: mpsc::Receiver<Event>, generation: Arc<AtomicU64> }
impl Worker {
    fn new(ctx: egui::Context) -> Self {
        let (tx, commands) = mpsc::sync_channel(QUEUE_LIMIT);
        let (events, rx) = mpsc::channel();
        let generation = Arc::new(AtomicU64::new(0));
        let current = generation.clone();
        thread::spawn(move || while let Ok(command) = commands.recv() {
            let rev = match &command { Work::Scan(rev, _) | Work::Recent(rev, _) | Work::Preview(rev, _) | Work::CopyPng(rev, _) => *rev };
            let stale = || current.load(Ordering::Acquire) != rev;
            if stale() { continue; }
            let event = match command {
                Work::Scan(_, dir) => Event::Scanned(rev, scan(&dir, stale)),
                Work::Recent(_, paths) => {
                    let clips = session_clips(paths, stale);
                    let count = clips.len();
                    Event::Scanned(rev, Ok((clips, count)))
                }
                Work::Preview(_, key) => {
                    let result = match key.kind() {
                        MediaKind::Image => preview_png(&key, stale),
                        MediaKind::Video => {
                            let ffmpeg = crate::replay::find_ffmpeg();
                            preview(ffmpeg.as_deref(), &key, stale)
                        }
                    };
                    Event::Previewed(rev, key, result)
                }
                Work::CopyPng(_, key) => {
                    let result = (|| {
                        if key.kind() != MediaKind::Image || ClipKey::from_path(key.path.clone()).as_ref() != Some(&key) { return Err("File removed or changed".into()); }
                        let decoded = crate::screenshot::decode_saved_png(&key.path, stale)?;
                        crate::screenshot::copy_decoded_png_to_clipboard(decoded, || stale() || ClipKey::from_path(key.path.clone()).as_ref() != Some(&key))
                    })();
                    Event::CopiedPng(rev, result)
                }
            };
            if !stale() && events.send(event).is_ok() { ctx.request_repaint(); }
        });
        Self { tx, rx, generation }
    }
}

struct Cached { texture: Option<TextureHandle>, duration: Option<f64>, image: Option<ImageInfo>, error: Option<PreviewError>, touched: u64 }
pub struct ClipGallery {
    worker: Option<Worker>, revision: u64, active: bool, dir: PathBuf,
    clips: Vec<ClipKey>, total: usize, selected: Option<PathBuf>,
    all_clips: bool, recent_paths: Vec<PathBuf>, selection_initialized: bool,
    cache: HashMap<ClipKey, Cached>, pending: HashSet<ClipKey>,
    scanning: bool, scan_error: bool, next_scan: Instant, touch: u64,
    status: Option<(String, Instant)>, press_missing: bool, png_copy_pending: bool, demo_root: Option<PathBuf>,
}
impl Default for ClipGallery {
    fn default() -> Self {
        Self { worker: None, revision: 0, active: false, dir: PathBuf::new(),
            clips: Vec::new(), total: 0, selected: None,
            all_clips: false, recent_paths: Vec::new(), selection_initialized: false,
            cache: HashMap::new(),
            pending: HashSet::new(), scanning: false, scan_error: false, next_scan: Instant::now(),
            touch: 0, status: None, press_missing: false, png_copy_pending: false, demo_root: None }
    }
}
impl Drop for ClipGallery { fn drop(&mut self) { self.suspend(); } }
impl ClipGallery {
    pub fn suspend(&mut self) {
        if !self.active { return; }
        self.active = false;
        self.invalidate();
    }
    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        if let Some(worker) = &self.worker { worker.generation.store(self.revision, Ordering::Release); }
        self.pending.clear(); self.png_copy_pending = false; self.scanning = false; self.next_scan = Instant::now();
    }
    fn activate(&mut self, ctx: &egui::Context, dir: &Path, recent: &[PathBuf]) {
        if self.worker.is_none() { self.worker = Some(Worker::new(ctx.clone())); }
        if self.dir != dir {
            self.dir = dir.to_path_buf(); self.clips.clear(); self.total = 0;
            self.selected = None; self.selection_initialized = false; self.cache.clear(); self.scan_error = false;
            self.invalidate();
        }
        if self.recent_paths != recent {
            self.recent_paths = recent.to_vec();
            if !self.all_clips { self.invalidate(); }
        }
        if !self.active { self.active = true; self.next_scan = Instant::now(); }
    }
    fn poll(&mut self, ctx: &egui::Context, l: Lang) {
        let Some(worker) = &self.worker else { return; };
        for event in worker.rx.try_iter() {
            match event {
                Event::Scanned(rev, result) if rev == self.revision => {
                    self.scanning = false; self.next_scan = Instant::now() + SCAN_INTERVAL;
                    match result {
                        Ok((clips, total)) => {
                            self.scan_error = false; self.total = total; self.clips = clips;
                            let keys: HashSet<_> = self.clips.iter().cloned().collect();
                            self.cache.retain(|key, _| keys.contains(key));
                            if self.selected.as_ref().is_some_and(|path| !self.clips.iter().any(|key| &key.path == path)) {
                                self.selected = None;
                                self.selection_initialized = false;
                            }
                            if !self.selection_initialized && !self.clips.is_empty() {
                                self.selected = self.clips.first().map(|key| key.path.clone());
                                self.selection_initialized = true;
                            }
                        }
                        Err(_) => self.scan_error = true,
                    }
                }
                Event::Previewed(rev, key, result) if rev == self.revision => {
                    self.pending.remove(&key);
                    if !self.clips.contains(&key) { continue; }
                    self.touch += 1;
                    let texture = result.rgba.map(|pixels| ctx.load_texture(
                        format!("clip-preview-{}", self.touch), ColorImage::from_rgba_unmultiplied([W, H], &pixels), TextureOptions::LINEAR));
                    self.cache.insert(key, Cached { texture, duration: result.duration, image: result.image, error: result.error, touched: self.touch });
                    while self.cache.len() > CACHE_LIMIT {
                        let victim = self.cache.iter().filter(|(k, _)| Some(&k.path) != self.selected.as_ref())
                            .min_by_key(|(_, value)| value.touched).map(|(key, _)| key.clone());
                        if let Some(victim) = victim { self.cache.remove(&victim); } else { break; }
                    }
                }
                Event::CopiedPng(rev, result) if rev == self.revision => {
                    self.png_copy_pending = false;
                    self.status = Some((match result {
                        Ok(()) => l.pick("Изображение скопировано", "Image copied").into(),
                        Err(error) => format!("{}: {error}", l.pick("Не удалось скопировать PNG", "Could not copy PNG")),
                    }, Instant::now()));
                }
                _ => {}
            }
        }
        if !self.scanning && Instant::now() >= self.next_scan {
            let work = if self.all_clips { Work::Scan(self.revision, self.dir.clone()) }
                else { Work::Recent(self.revision, self.recent_paths.clone()) };
            if worker.tx.try_send(work).is_ok() { self.scanning = true; }
        }
        if self.scanning || self.png_copy_pending || !self.pending.is_empty() || Instant::now() >= self.next_scan {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else { ctx.request_repaint_after(self.next_scan.saturating_duration_since(Instant::now())); }
    }
    fn request_preview(&mut self, key: &ClipKey) {
        if let Some(cached) = self.cache.get_mut(key) { self.touch += 1; cached.touched = self.touch; return; }
        if self.pending.contains(key) || self.pending.len() >= QUEUE_LIMIT { return; }
        if let Some(worker) = &self.worker {
            if worker.tx.try_send(Work::Preview(self.revision, key.clone())).is_ok() { self.pending.insert(key.clone()); }
        }
    }
    fn thumbnail(&self, ui: &mut egui::Ui, key: &ClipKey, size: Vec2, l: Lang) -> egui::Response {
        let th = active_tokens(ui.ctx());
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        ui.painter().rect_filled(rect, 5.0, th.surface);
        if let Some(texture) = self.cache.get(key).and_then(|c| c.texture.as_ref()) {
            ui.painter().image(texture.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
        } else {
            let text = match self.cache.get(key).and_then(|c| c.error) {
                Some(PreviewError::MissingTool) => "FFmpeg",
                Some(PreviewError::Unreadable) => l.pick("Нет превью", "No preview"),
                Some(PreviewError::Timeout) => l.pick("Таймаут", "Timeout"),
                None => "…",
            };
            ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(11.0), th.muted);
        }
        response
    }
    fn summary(&self, key: &ClipKey) -> String {
        let detail = match key.kind() {
            MediaKind::Video => self.cache.get(key).and_then(|c| c.duration).map(format_duration).unwrap_or_else(|| "--:--".into()),
            MediaKind::Image => self.cache.get(key).and_then(|c| c.image).map(|i| format!("{}×{}", i.width, i.height)).unwrap_or_else(|| "—×—".into()),
        };
        format!("{} · {}", detail, format_size(key.size))
    }
    fn note(&mut self, message: impl Into<String>) { self.status = Some((message.into(), Instant::now())); }
    fn action(&mut self, key: &ClipKey, action: ClipAction, l: Lang) {
        if ClipKey::from_path(key.path.clone()).as_ref() != Some(key) {
            self.note(l.pick("Файл удалён или изменился. Обновляю список.", "File removed or changed. Refreshing."));
            self.invalidate(); return;
        }
        if key.kind() == MediaKind::Image {
            if action == ClipAction::Compress { return; }
            if action == ClipAction::Copy {
                if self.png_copy_pending { return; }
                // Clipboard writes happen only as an explicit action, with full
                // image decoding on the same bounded background worker.
                if self.worker.as_ref().is_some_and(|worker| worker.tx.try_send(Work::CopyPng(self.revision, key.clone())).is_ok()) {
                    self.png_copy_pending = true;
                    self.note(l.pick("Копирую изображение…", "Copying image…"));
                } else { self.note(l.pick("Загрузка превью. Повтори копирование.", "Loading previews. Retry copying.")); }
                return;
            }
        }
        let result = match action {
            ClipAction::Open => shell_open(key.path.as_os_str()).map(|_| if key.kind() == MediaKind::Image {
                l.pick("Открываю изображение", "Opening image")
            } else { l.pick("Открываю видео", "Opening video") }),
            ClipAction::Copy => copy_clip(&key.path).map(|_| l.pick("Файл скопирован", "File copied")),
            ClipAction::Compress => send_to_press(&key.path, self.demo_root.as_deref())
                .map(|_| l.pick("Открываю MonoPress с выбранным клипом", "Opening MonoPress with selected clip")),
        };
        match result {
            Ok(msg) => {
                if action == ClipAction::Compress { self.press_missing = false; }
                self.note(msg);
            }
            Err(error) => {
                if action == ClipAction::Compress && error.kind() == io::ErrorKind::NotFound {
                    self.press_missing = true;
                    self.note(l.pick("MonoPress не найден. Можно скачать отдельно.", "MonoPress not found. Download it separately."));
                } else { self.note(format!("{}: {}", l.pick("Не удалось выполнить", "Action failed"), error)); }
            }
        }
    }
    fn set_all(&mut self, all: bool) {
        if self.all_clips != all {
            self.all_clips = all;
            self.clips.clear();
            self.total = 0;
            self.selection_initialized = false;
            self.selected = None;
            self.invalidate();
        }
    }

    fn preview_error_label(&self, ui: &mut egui::Ui, key: &ClipKey, l: Lang) {
        let th = active_tokens(ui.ctx());
        if let Some(error) = self.cache.get(key).and_then(|v| v.error) {
            let detail = match error {
                PreviewError::MissingTool => l.pick("FFmpeg не найден. Установи его в Overview.", "FFmpeg not found. Install it from Overview."),
                PreviewError::Unreadable if key.kind() == MediaKind::Image => l.pick("PNG не прочитан (формат или лимит 40 Мп / 128 МБ).", "PNG unreadable (format or 40 MP / 128 MiB limit)."),
                PreviewError::Unreadable => l.pick("Не удалось извлечь кадр из видео.", "Video frame could not be decoded."),
                PreviewError::Timeout => l.pick("Таймаут кадра. Нажми «Обновить».", "Frame timed out. Refresh to retry."),
            };
            ui.label(RichText::new(detail).color(th.warn).size(11.0));
        }
    }

    // Large selected media preview is inside the existing session history card,
    // with the same typography, radius, and buttons as the Overview controls.
    fn selected_row(&mut self, ui: &mut egui::Ui, key: &ClipKey, l: Lang) {
        let th = active_tokens(ui.ctx());
        let shown = Frame::none().fill(th.elevated)
            .stroke(egui::Stroke::new(1.0_f32, th.border_strong))
            .rounding(th.radius_card).inner_margin(8.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let mut collapse = false;
                ui.horizontal_top(|ui| {
                    let width = (ui.available_width() * 0.41).clamp(124.0, 192.0);
                    let response = self.thumbnail(ui, key, Vec2::new(width, width * 9.0 / 16.0), l)
                        .on_hover_text(l.pick("Два клика — открыть файл", "Double-click to open file"));
                    if response.double_clicked() { self.action(key, ClipAction::Open, l); }
                    else if response.clicked() { collapse = true; }
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            mini_tag(ui, key.tag());
                            ui.add(egui::Label::new(RichText::new(key.name()).font(font_mono_medium(12.5)).color(th.text)).truncate())
                                .on_hover_text(key.name());
                        });
                        let summary = ui.label(RichText::new(self.summary(key)).size(12.0).monospace().color(th.text));
                        if let Some((x, y)) = self.cache.get(key).and_then(|c| c.image).and_then(|i| i.dpi) {
                            summary.on_hover_text(format!("{x}×{y} DPI"));
                        }
                        ui.label(RichText::new(format_date(key)).size(10.5).monospace().color(th.muted));
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            let h = 24.0;
                            if ui.add(secondary_btn(ui.ctx(), l.pick("Открыть", "Open"), h)).clicked() { self.action(key, ClipAction::Open, l); }
                            if ui.add_enabled(!self.png_copy_pending || key.kind() == MediaKind::Video, secondary_btn(ui.ctx(), l.pick("Копировать", "Copy"), h))
                                .on_hover_text(if key.kind() == MediaKind::Image { l.pick("Копировать изображение", "Copy image") } else { l.pick("Копировать файл", "Copy file") })
                                .clicked() { self.action(key, ClipAction::Copy, l); }
                            if key.kind() == MediaKind::Video {
                                if self.press_missing {
                                    if ui.add(secondary_btn(ui.ctx(), l.pick("Скачать", "Download"), h))
                                        .on_hover_text(l.pick("Скачать MonoPress с GitHub", "Download MonoPress from GitHub")).clicked() {
                                        if let Err(e) = shell_open(std::ffi::OsStr::new(PRESS_RELEASE)) { self.note(e.to_string()); }
                                    }
                                } else if ui.add(secondary_btn(ui.ctx(), l.pick("Сжать", "Compress"), h))
                                    .on_hover_text(l.pick("Сжать в MonoPress", "Compress in MonoPress")).clicked() {
                                    self.action(key, ClipAction::Compress, l);
                                }
                            }
                            if ui.add(secondary_btn(ui.ctx(), "×", h)).on_hover_text(l.pick("Свернуть превью", "Collapse preview")).clicked() { collapse = true; }
                        });
                    });
                });
                self.preview_error_label(ui, key, l);
                if collapse { self.selected = None; }
            }).response;
        if ui.is_rect_visible(shown.rect) { self.request_preview(key); }
    }

    fn compact_row(&mut self, ui: &mut egui::Ui, key: &ClipKey, l: Lang) {
        let th = active_tokens(ui.ctx());
        let mut clicked = false;
        let mut play = false;
        let response = Frame::none().fill(if self.selected.as_ref() == Some(&key.path) { th.elevated } else { th.surface })
            .rounding(th.radius_control).inner_margin(5.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let thumb = self.thumbnail(ui, key, Vec2::new(104.0, 58.5), l);
                    clicked |= thumb.clicked(); play |= thumb.double_clicked();
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            mini_tag(ui, key.tag());
                            let response = ui.add(egui::Label::new(RichText::new(key.name()).font(font_mono_medium(12.0)).color(th.text)).truncate().sense(Sense::click()))
                                .on_hover_text(key.name());
                            clicked |= response.clicked(); play |= response.double_clicked();
                        });
                        ui.label(RichText::new(self.summary(key)).size(11.5).monospace().color(th.text));
                        ui.label(RichText::new(format_date(key)).size(10.5).monospace().color(th.muted));
                    });
                });
            }).response;
        if ui.is_rect_visible(response.rect) { self.request_preview(key); }
        let hit = response.interact(Sense::click());
        if clicked || hit.clicked() || play || hit.double_clicked() {
            self.selected = Some(key.path.clone());
            ui.ctx().request_repaint();
        }
        if play || hit.double_clicked() { self.action(key, ClipAction::Open, l); }
    }

    // Clipboard-only captures have no saved file to decode. Keep their original
    // history entry and details, but never offer an action on a missing file.
    fn plain_recent(&self, ui: &mut egui::Ui, item: &RecentItem, l: Lang) {
        let th = active_tokens(ui.ctx());
        ui.horizontal(|ui| {
            mini_tag(ui, if item.is_clip { "MP4" } else { "PNG" });
            let label_width = (ui.available_width() - 150.0).max(90.0);
            let name = ui.add_sized([label_width, 21.0], egui::Label::new(
                RichText::new(&item.label).font(font_mono_medium(11.5)).color(th.text)).truncate().halign(Align::Min));
            if item.path.is_some() {
                name.on_hover_text(if self.scanning { l.pick("Загрузка…", "Loading…") } else { l.pick("Файл не найден", "File not found") });
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(format!("{} · {}", item.detail, item.time)).size(10.5).monospace().color(th.muted));
            });
        });
    }

    pub fn show_recent(&mut self, ui: &mut egui::Ui, dir: &Path, recent: &[RecentItem], l: Lang) {
        let paths: Vec<_> = recent.iter().filter_map(|item| item.path.clone()).collect();
        // Initial Overview only examines saved paths which actually appeared in
        // this session; historical directory scan begins when All clips is chosen.
        if self.all_clips || !paths.is_empty() {
            self.activate(ui.ctx(), dir, &paths);
            self.poll(ui.ctx(), l);
        } else {
            self.suspend();
            self.recent_paths.clear();
            self.clips.clear();
            self.selected = None;
            self.selection_initialized = false;
        }
        let th = active_tokens(ui.ctx());
        // Measure from the Overview content origin, not current screen Y.
        // Both page_top and list_top move together when the outer page scrolls.
        let viewport_height = ui.clip_rect().height();
        let page_top = ui.min_rect().top();
        let reserve = 14.0 + if self.scan_error || self.press_missing ||
            self.status.as_ref().is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(8)) { 30.0 } else { 0.0 };
        mono_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(if self.all_clips { l.pick("ВСЕ КЛИПЫ", "ALL CLIPS") }
                    else { l.pick("ПОСЛЕДНИЕ ЗА СЕССИЮ", "RECENT THIS SESSION") }).size(10.5).monospace().color(th.muted));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(secondary_btn(ui.ctx(), if self.all_clips { l.pick("За сессию", "This session") } else { l.pick("Все клипы", "All clips") }, 22.0)).clicked() {
                        self.set_all(!self.all_clips);
                        ui.ctx().request_repaint();
                    }
                    if ui.add(secondary_btn(ui.ctx(), l.pick("Обновить", "Refresh"), 22.0)).clicked() {
                        self.cache.clear(); self.press_missing = false; self.invalidate(); ui.ctx().request_repaint();
                    }
                });
            });
            ui.add_space(6.0);
            if self.all_clips {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{} MP4", self.total)).size(10.5).monospace().color(th.muted));
                    if self.total > MAX_CLIPS {
                        ui.label(RichText::new(format!("{} {MAX_CLIPS}", l.pick("Последние", "Latest"))).size(10.5).color(th.muted));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(secondary_btn(ui.ctx(), l.pick("Папка", "Folder"), 22.0)).clicked() {
                            if let Err(e) = shell_open(dir.as_os_str()) { self.note(e.to_string()); }
                        }
                    });
                });
                if let Some(key) = self.clips.iter().find(|k| self.selected.as_ref() == Some(&k.path)).cloned() {
                    self.selected_row(ui, &key, l);
                    ui.add_space(6.0);
                }
                let list_height = history_viewport_height(viewport_height, page_top, ui.next_widget_position().y, reserve);
                egui::ScrollArea::vertical().id_salt("all-saved-clips").max_height(list_height).auto_shrink([false, true])
                    .show_rows(ui, COMPACT_ROW_HEIGHT, self.clips.len(), |ui, rows| {
                        for i in rows {
                            let key = self.clips[i].clone();
                            self.compact_row(ui, &key, l);
                        }
                    });
                if self.clips.is_empty() && !self.scanning {
                    ui.label(RichText::new(l.pick("Нет сохранённых клипов", "No saved clips")).color(th.muted).size(12.0));
                }
            } else if recent.is_empty() {
                ui.label(RichText::new(l.pick("Пока пусто — нажми хоткей или кнопку выше", "Nothing yet — press a hotkey or button above")).size(12.0).color(th.muted));
            } else {
                let list_height = history_viewport_height(viewport_height, page_top, ui.next_widget_position().y, reserve);
                egui::ScrollArea::vertical().id_salt("recent-saved-media").max_height(list_height).auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (i, item) in recent.iter().take(8).enumerate() {
                            if i != 0 { ui.separator(); }
                            let key = item.path.as_ref()
                                .and_then(|path| self.clips.iter().find(|key| key.path == *path)).cloned();
                            if let Some(key) = key {
                                if self.selected.as_ref() == Some(&key.path) { self.selected_row(ui, &key, l); }
                                else { self.compact_row(ui, &key, l); }
                            } else { self.plain_recent(ui, item, l); }
                        }
                    });
            }
            if self.scan_error {
                ui.label(RichText::new(l.pick("Не удалось прочитать папку. Повтори обновление.", "Could not read the folder. Refresh to retry.")).color(th.warn).size(11.0));
            }
            if self.press_missing || self.status.as_ref().is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(8)) {
                ui.add_space(5.0);
                if let Some((msg, at)) = &self.status {
                    if at.elapsed() < Duration::from_secs(8) { ui.label(RichText::new(msg).size(11.0).color(th.muted)); }
                }
                if self.press_missing && !self.status.as_ref().is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(8)) {
                    ui.label(RichText::new(l.pick("MonoPress не найден. Скачать можно кнопкой на видео.", "MonoPress not found. Use Download on a video.")).size(11.0).color(th.muted));
                }
            }
        });
    }

}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClipAction { Open, Copy, Compress }
fn format_duration(seconds: f64) -> String {
    let secs = seconds.round().max(0.0) as u64;
    if secs >= 3600 { format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60) }
    else { format!("{}:{:02}", secs / 60, secs % 60) }
}
fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 { format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0)) }
    else if bytes >= 1024 * 1024 { format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0)) }
    else if bytes >= 1024 { format!("{:.1} KB", bytes as f64 / 1024.0) }
    else { format!("{bytes} B") }
}
fn format_date(key: &ClipKey) -> String {
    key.modified.map(|time| DateTime::<Local>::from(time).format("%d.%m.%Y %H:%M").to_string()).unwrap_or_else(|| "—".into())
}
fn shell_open(target: &std::ffi::OsStr) -> io::Result<()> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let verb: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
    let target: Vec<u16> = target.encode_wide().chain(Some(0)).collect();
    let result = unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
    if result as isize > 32 { Ok(()) } else { Err(io::Error::other(format!("ShellExecute: {}", result as isize))) }
}
fn clip_path_for_launch(path: &Path) -> io::Result<PathBuf> {
    if !saved_mp4(path) || !path.is_file() { return Err(io::Error::new(io::ErrorKind::NotFound, "clip not found")); }
    fs::canonicalize(path)
}
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct HubPaths { install_dir: String, apps: HashMap<String, HubApp> }
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct HubApp { custom_path: Option<String> }

fn find_press(exe_dir: &Path, local: Option<&Path>, path_dirs: &[PathBuf], test: bool) -> Option<PathBuf> {
    let mut candidates = vec![exe_dir.join("monopress.exe")];
    if !test {
        if let Some(local) = local {
            let cfg_path = local.join("monohub").join("config.json");
            if let Ok(file) = fs::File::open(cfg_path) {
                let mut raw = Vec::new();
                if file.take(256 * 1024 + 1).read_to_end(&mut raw).is_ok() && raw.len() <= 256 * 1024 {
                    if let Ok(text) = std::str::from_utf8(&raw) {
                        if let Ok(cfg) = serde_json::from_str::<HubPaths>(text.trim_start_matches('\u{feff}')) {
                            if let Some(custom) = cfg.apps.get("monopress").and_then(|v| v.custom_path.as_ref()) { candidates.push(PathBuf::from(custom)); }
                            if !cfg.install_dir.trim().is_empty() { candidates.push(PathBuf::from(cfg.install_dir).join("monopress.exe")); }
                        }
                    }
                }
            }
            candidates.push(local.join("mono").join("bin").join("monopress.exe"));
        }
        candidates.extend(path_dirs.iter().map(|dir| dir.join("monopress.exe")));
    }
    candidates.into_iter().find(|path| path.is_absolute() && path.is_file()
        && path.extension().and_then(|v| v.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("exe")))
}
fn press_command(exe: &Path, path: &Path, demo_root: Option<&Path>) -> Command {
    let mut command = Command::new(exe);
    if let Some(root) = demo_root { command.arg("--gallery-test-session").arg(root); }
    command.arg(path);
    if let Some(dir) = exe.parent() { command.current_dir(dir); }
    command
}
fn send_to_press(clip: &Path, demo_root: Option<&Path>) -> io::Result<()> {
    let path = clip_path_for_launch(clip)?;
    let own_exe = std::env::current_exe()?;
    let own_dir = own_exe.parent().ok_or_else(|| io::Error::other("missing app directory"))?;
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let path_dirs: Vec<_> = std::env::var_os("PATH").map(|paths| std::env::split_paths(&paths).collect()).unwrap_or_default();
    let exe = find_press(own_dir, local.as_deref(), &path_dirs, demo_root.is_some())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "monopress.exe not found"))?;
    // The existing MonoPress single-instance inbox receives exact CLI paths.
    press_command(&exe, &path, demo_root).spawn()?;
    Ok(())
}
fn copy_clip(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::System::DataExchange::{OpenClipboard, EmptyClipboard, SetClipboardData, CloseClipboard};
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT};
    use windows_sys::Win32::UI::Shell::DROPFILES;
    use windows_sys::Win32::Foundation::{GlobalFree, POINT};
    let abs = clip_path_for_launch(path)?;
    let raw = abs.to_string_lossy();
    let clean = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") { format!(r"\\{}", unc) }
        else { raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned() };
    let data: Vec<u16> = clean.encode_utf16().chain([0, 0]).collect();
    let header = std::mem::size_of::<DROPFILES>();
    let bytes = data.len() * 2;
    unsafe {
        // Allocate before clearing the clipboard to preserve it on allocation failure.
        let memory = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, header + bytes);
        if memory.is_null() { return Err(io::Error::last_os_error()); }
        let ptr = GlobalLock(memory) as *mut u8;
        if ptr.is_null() { GlobalFree(memory); return Err(io::Error::last_os_error()); }
        std::ptr::write(ptr.cast::<DROPFILES>(), DROPFILES { pFiles: header as u32, pt: POINT { x: 0, y: 0 }, fNC: 0, fWide: 1 });
        std::ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), ptr.add(header), bytes);
        GlobalUnlock(memory);
        if OpenClipboard(std::ptr::null_mut()) == 0 { GlobalFree(memory); return Err(io::Error::last_os_error()); }
        let ok = EmptyClipboard() != 0 && !SetClipboardData(15, memory).is_null(); // CF_HDROP
        let error = io::Error::last_os_error();
        CloseClipboard();
        if !ok { GlobalFree(memory); return Err(error); }
    }
    Ok(())
}

// The demo calls the same production renderer but never constructs AppCore,
// does not access the capture devices, hotkeys, real history, or updater.
fn fixture_root(root: PathBuf) -> io::Result<PathBuf> {
    let root = root.canonicalize()?;
    if !root.join(".mono-gallery-fixture").is_file() || !root.join("clips").is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a Mono gallery fixture"));
    }
    for (env, name) in [("APPDATA", "test-roaming"), ("LOCALAPPDATA", "test-local"), ("TEMP", "test-temp"), ("TMP", "test-temp")] {
        let path = root.join(name);
        fs::create_dir_all(&path)?;
        std::env::set_var(env, path);
    }
    Ok(root)
}

/// Diagnostic entry used only for the marked synthetic fixture. It invokes
/// exactly the same handoff as the production gallery button.
pub fn demo_send(root: PathBuf, clip: PathBuf) -> eframe::Result<()> {
    let result = (|| -> io::Result<()> {
        let root = fixture_root(root)?;
        let clip = clip.canonicalize()?;
        if !clip.starts_with(root.join("clips").canonicalize()?) { return Err(io::Error::new(io::ErrorKind::PermissionDenied, "fixture clips only")); }
        send_to_press(&clip, Some(&root))
    })();
    result.map_err(|e| eframe::Error::AppCreation(Box::new(e)))
}

pub fn run_demo(root: PathBuf, lang: Lang, screenshot: Option<PathBuf>, scale: f32, all: bool, select_png: bool, size: Option<[f32; 2]>) -> eframe::Result<()> {
    let root = fixture_root(root).map_err(|e| eframe::Error::AppCreation(Box::new(e)))?;
    let dir = root.join("clips");
    // Normal manual preview follows the monitor DPI, exactly like MonoCap.
    // The explicit scale is only for reproducible off-screen screenshot QA.
    let scale = (scale.is_finite() && scale > 0.0).then(|| scale.clamp(1.0, 2.0));
    let viewport_scale = scale.unwrap_or(1.0);
    let size = size.unwrap_or([540.0, 650.0]);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([size[0] * viewport_scale, size[1] * viewport_scale])
            .with_min_inner_size([500.0 * viewport_scale, 440.0 * viewport_scale])
            .with_title("mono.cap • history test").with_decorations(false).with_transparent(false),
        ..Default::default()
    };
    let mut recent = Vec::new();
    let mut files: Vec<_> = fs::read_dir(&dir).into_iter().flatten().flatten()
        .map(|entry| entry.path()).filter(|path| saved_mp4(path) && path.file_name().unwrap_or_default().to_string_lossy().starts_with("Replay 0") && !path.file_name().unwrap_or_default().to_string_lossy().contains("Broken")).collect();
    files.sort();
    for (index, path) in files.into_iter().take(2).enumerate() {
        let detail = ClipKey::from_path(path.clone()).map(|key| format_size(key.size)).unwrap_or_default();
        recent.push(RecentItem { is_clip: true, label: path.file_name().unwrap_or_default().to_string_lossy().into_owned(), detail, time: format!("22:{:02}", 41-index), path: Some(path) });
        if index == 0 {
            let png = root.join("screenshots").join("shot_region_test.png");
            recent.push(RecentItem { is_clip: false, label: "shot_region_test.png".into(), detail: "640×360".into(), time: "22:40".into(), path: png.is_file().then_some(png) });
        }
    }
    eframe::run_native("mono.cap history test", options, Box::new(move |cc| {
        if let Some(scale) = scale { cc.egui_ctx.set_pixels_per_point(scale); }
        init_suite_theme(&cc.egui_ctx, &ThemeConfig::default());
        let mut gallery = ClipGallery::default();
        gallery.demo_root = Some(root.clone()); gallery.all_clips = all;
        // Move the screenshot to the first recent row in the diagnostic mode
        // so the PNG preview is visible even on the smallest test viewport.
        let mut recent = recent;
        if select_png && !all {
            if let Some(index) = recent.iter().position(|item| !item.is_clip && item.path.is_some()) {
                let item = recent.remove(index);
                recent.insert(0, item);
            }
        }
        // These are simulated status numbers for the real Overview controls.
        // No AppCore is constructed and none of the capture actions are dispatched.
        let mut cfg = crate::config::AppConfig::default();
        cfg.cqp = 18; cfg.fps = 60; cfg.record_mic = true;
        cfg.replay_eco_fullscreen_only = true; cfg.save_png = true;
        let st = crate::replay::ReplayStatus {
            running: true, standby: false, saving: false, privacy_paused: false,
            seconds: 60, max_seconds: 60, bytes: 42 * 1024 * 1024,
            encoder_label: "NVENC HEVC".into(), last_error: None,
        };
        Ok(Box::new(Demo { gallery, dir, root, lang, screenshot, started: Instant::now(), requested: false, cfg, st, recent }))
    }))
}
struct Demo {
    gallery: ClipGallery, dir: PathBuf, root: PathBuf, lang: Lang, screenshot: Option<PathBuf>,
    started: Instant, requested: bool, cfg: crate::config::AppConfig,
    st: crate::replay::ReplayStatus, recent: Vec<RecentItem>,
}
impl eframe::App for Demo {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        mono_core::theme::ThemeTokens::dark().clear_color()
    }
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(path) = self.screenshot.as_ref() {
            let captured = ctx.input(|i| i.events.iter().find_map(|event| match event {
                egui::Event::Screenshot { image, .. } => Some(image.clone()), _ => None,
            }));
            if let Some(image) = captured {
                crate::ui::save_egui_screenshot_png(&image, &path.to_string_lossy());
                ctx.send_viewport_cmd(egui::ViewportCommand::Close); return;
            }
        }
        let th = active_tokens(ctx);
        mono_core::theme::handle_frameless_resize(ctx);
        match draw_cap_header(ctx, self.lang, th, self.st.running, self.st.standby, self.st.seconds, Tab::Overview, None) {
            Some(HeaderAction::Close) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Some(HeaderAction::ToggleReplay | HeaderAction::Navigate(Tab::Settings)) => self.gallery.note(self.lang.pick("TEST: реальный захват и настройки отключены", "TEST: real capture and settings disabled")),
            _ => {}
        }
        egui::CentralPanel::default().frame(
            Frame::none().fill(th.bg).inner_margin(egui::Margin::symmetric(14.0, 12.0)))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    for action in draw_overview_controls(ui, self.lang, &self.cfg, true, &self.st, None) {
                        match action {
                            OverviewAction::OpenClipsFolder => { let _ = shell_open(self.dir.as_os_str()); }
                            OverviewAction::OpenScreenshotsFolder => { let _ = shell_open(self.root.join("screenshots").as_os_str()); }
                            _ => self.gallery.note(self.lang.pick("TEST: реальный захват отключён", "TEST: real capture disabled")),
                        }
                    }
                    self.gallery.show_recent(ui, &self.dir, &self.recent, self.lang);
                });
            });
        if self.screenshot.is_some() && !self.requested &&
            ((self.gallery.cache.values().any(|c| c.texture.is_some()) && self.gallery.pending.is_empty() && !self.gallery.scanning)
                || self.started.elapsed() > Duration::from_secs(10)) {
            self.requested = true; ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
        }
        if self.screenshot.is_some() { ctx.request_repaint_after(Duration::from_millis(100)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_height_tracks_viewport_and_is_scroll_offset_invariant() {
        let short = history_viewport_height(600.0, 50.0, 440.0, 14.0);
        let tall = history_viewport_height(850.0, 50.0, 440.0, 14.0);
        assert!(tall > short + 200.0);
        assert_eq!(tall, history_viewport_height(850.0, -150.0, 240.0, 14.0));
        assert_eq!(history_viewport_height(400.0, 0.0, 440.0, 14.0), 2.0 * COMPACT_ROW_HEIGHT);
        assert!(history_viewport_height(f32::INFINITY, 0.0, 0.0, 14.0).is_finite());
    }
    #[test]
    fn duration_and_file_labels() {
        assert_eq!(duration_from_log(b"  Duration: 00:01:02.30, start: 0.0"), Some(62.3));
        assert_eq!(duration_from_log(b"  Duration: N/A, start: 0.0"), None);
        assert_eq!(format_duration(62.3), "1:02");
        assert_eq!(format_duration(3666.0), "1:01:06");
        assert_eq!(format_size(1024 * 1024), "1.0 MB");
        assert_eq!(format_size(4), "4 B");
    }
    #[test]
    fn session_mode_only_uses_recent_paths_not_other_files() {
        let root = std::env::temp_dir().join(format!("mono_session_{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let recent = root.join("recent.mp4");
        let older = root.join("older.mp4");
        fs::write(&recent, b"recent fixture").unwrap();
        fs::write(&older, b"older fixture").unwrap();
        let clips = session_clips(vec![recent.clone(), recent.clone(), root.join("missing.mp4")], || false);
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].path, recent);
        assert!(session_clips(vec![older.clone()], || true).is_empty());
        let mut gallery = ClipGallery::default();
        assert!(!gallery.all_clips);
        gallery.set_all(true);
        assert!(gallery.all_clips);
        gallery.set_all(false);
        assert!(!gallery.all_clips);
        fs::remove_file(recent).unwrap();
        fs::remove_file(older).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn gallery_filters_and_handoff_preserves_unicode() {
        let root = std::env::temp_dir().join(format!("mono_gallery_fixture_{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let dir = root.join("clips"); fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("Replay тест с пробелами.mp4");
        for (path, data) in [
            (clip.clone(), b"fake".as_slice()),
            (dir.join("Replay tmp.tmp.mp4"), b"temp".as_slice()),
            (dir.join("screen.png"), b"png".as_slice()),
            (dir.join("broken.mp4"), b"".as_slice()),
        ] { fs::write(path, data).unwrap(); }
        let (items, total) = scan(&dir, || false).unwrap();
        assert_eq!(total, 2); assert_eq!(items.len(), 2);
        let key = ClipKey::from_path(clip.clone()).unwrap();
        assert_eq!(preview(None, &key, || false).error, Some(PreviewError::MissingTool));
        let broken = ClipKey::from_path(dir.join("broken.mp4")).unwrap();
        assert_eq!(preview(None, &broken, || false).error, Some(PreviewError::Unreadable));
        assert_eq!(find_press(&root, None, &[], true), None);
        assert!(PRESS_RELEASE.ends_with("/monopress/releases/latest"));
        let exe = root.join("monopress.exe"); fs::write(&exe, b"fixture only").unwrap();
        assert_eq!(find_press(&root, None, &[], true), Some(exe.clone()));
        let canonical = clip_path_for_launch(&clip).unwrap();
        let cmd = press_command(&exe, &canonical, Some(&root));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args[0], "--gallery-test-session"); assert_eq!(args[2], canonical.as_os_str());
        fs::remove_file(clip).unwrap(); assert!(clip_path_for_launch(&key.path).is_err());
        assert_eq!(preview(None, &key, || false).error, Some(PreviewError::Unreadable));
        for file in fs::read_dir(&dir).unwrap() { fs::remove_file(file.unwrap().path()).unwrap(); }
        fs::remove_dir(dir).unwrap(); fs::remove_file(exe).unwrap(); fs::remove_dir(root).unwrap();
    }
    #[test]
    fn png_preview_keeps_native_resolution_dpi_and_aspect_without_ffmpeg() {
        let root = std::env::temp_dir().join(format!("mono_png_preview_{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let png_path = root.join("Test скрин.png");
        let mut encoder = png::Encoder::new(fs::File::create(&png_path).unwrap(), 80, 160);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_pixel_dims(Some(png::PixelDimensions { xppu: 3780, yppu: 3780, unit: png::Unit::Meter }));
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[230, 14, 60, 255].repeat(80 * 160)).unwrap();
        writer.finish().unwrap();
        let key = ClipKey::from_path(png_path.clone()).unwrap();
        let video = root.join("Replay test.mp4");
        fs::write(&video, b"fixture").unwrap();
        let tmp = root.join("shot.tmp.png");
        fs::write(&tmp, b"temporary").unwrap();
        let recent = session_clips(vec![png_path.clone(), video.clone(), png_path.clone(), tmp.clone()], || false);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].kind(), MediaKind::Image);
        assert_eq!(recent[1].kind(), MediaKind::Video);
        assert_eq!(scan(&root, || false).unwrap().1, 1, "All clips must still exclude PNG");
        let result = preview_png(&key, || false);
        assert!(result.error.is_none());
        let meta = result.image.unwrap();
        assert_eq!((meta.width, meta.height, meta.dpi), (80, 160, Some((96, 96))));
        let rgba = result.rgba.unwrap();
        assert_eq!(rgba.len(), FRAME_BYTES);
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0], "portrait letterbox");
        let center = ((H / 2) * W + W / 2) * 4;
        assert_eq!(&rgba[center..center+4], &[230, 14, 60, 255]);
        assert!(preview_png(&key, || true).error.is_some());
        // A changed file must invalidate its original preview.
        fs::write(&png_path, b"not a PNG").unwrap();
        assert!(preview_png(&key, || false).error.is_some());
        let corrupt = ClipKey::from_path(png_path.clone()).unwrap();
        assert!(preview_png(&corrupt, || false).error.is_some());
        fs::remove_file(png_path).unwrap();
        assert!(preview_png(&corrupt, || false).error.is_some());
        fs::remove_file(video).unwrap(); fs::remove_file(tmp).unwrap(); fs::remove_dir(root).unwrap();
    }
    #[test]
    fn png_decoder_bounds_and_normalizes_palette_without_clipboard() {
        let root = std::env::temp_dir().join(format!("mono_png_limits_{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let indexed = root.join("palette.png");
        let mut encoder = png::Encoder::new(fs::File::create(&indexed).unwrap(), 2, 1);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_palette(vec![255, 0, 0, 0, 255, 0]);
        encoder.set_trns(vec![255, 128]);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[0, 1]).unwrap();
        writer.finish().unwrap();
        let decoded = crate::screenshot::decode_saved_png(&indexed, || false).unwrap();
        assert_eq!(decoded.rgba_at(0, 0), [255, 0, 0, 255]);
        assert_eq!(decoded.rgba_at(1, 0), [0, 255, 0, 128]);
        assert!(crate::screenshot::decode_saved_png(&indexed, || true).is_err());
        let large = root.join("too-wide.png");
        let mut encoder = png::Encoder::new(fs::File::create(&large).unwrap(), 16_385, 1);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[0; 16_385]).unwrap();
        writer.finish().unwrap();
        assert!(crate::screenshot::decode_saved_png(&large, || false).err().unwrap().contains("dimensions"));
        fs::remove_file(indexed).unwrap(); fs::remove_file(large).unwrap(); fs::remove_dir(root).unwrap();
    }
    #[test]
    #[ignore]
    fn synthetic_ffmpeg_preview() {
        let exe = PathBuf::from(std::env::var_os("MONO_GALLERY_FFMPEG").unwrap());
        let path = PathBuf::from(std::env::var_os("MONO_GALLERY_FIXTURE").unwrap());
        let key = ClipKey::from_path(path).unwrap();
        let result = preview(Some(&exe), &key, || false);
        assert!(result.error.is_none()); let duration = result.duration.unwrap();
        assert!((duration - 3.0).abs() < 0.25, "duration was {duration}");
        assert_eq!(result.rgba.unwrap().len(), FRAME_BYTES);
    }
}
