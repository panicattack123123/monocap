//! Zero-copy (`Arc<Vec<u8>>`) multi-segment RAM replay buffer powered by FFmpeg
//! (`ddagrab` + auto-detected NVENC / AMF / QSV / x264) and WASAPI audio pipes.
//! Survives Alt+Tab / UAC / Win+L without wiping compatible segments and writes zero bytes
//! to SSD until the user saves a clip.

use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::Local;
use mono_core::win::{query_fullscreen_state, WinEventFullscreenWatcher};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

use crate::audio::{AudioRingCapture, CaptureKind, OneShotPcmPipe};
use crate::config::AppConfig;
use crate::display::{probe_hardware, resolve_display, DisplayTarget, VideoEncoder};
use crate::screenshot::{exe_stem_for_hwnd, foreground_hwnd};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const FRAGMENT_SECS: usize = 2;
pub const MAX_BUFFER_BYTES: usize = 2048 * 1024 * 1024; // 2048 MB cap

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayParams {
    pub eco_fullscreen_only: bool,
    pub buffer_secs: u32,
    pub cqp: u8,
    pub fps: u32,
    pub display_name: String,
    pub record_mic: bool,
    pub audio_out_id: String,
    pub audio_mic_id: String,
    pub mic_gain_pct: u16,
    pub stretch_16_9: bool,
    pub privacy_target_exe: String,
}

impl From<&AppConfig> for ReplayParams {
    fn from(c: &AppConfig) -> Self {
        Self {
            eco_fullscreen_only: c.replay_eco_fullscreen_only,
            buffer_secs: c.buffer_secs,
            cqp: c.cqp,
            fps: c.fps,
            display_name: c.display_name.clone(),
            record_mic: c.record_mic,
            audio_out_id: c.audio_out_id.clone(),
            audio_mic_id: c.audio_mic_id.clone(),
            mic_gain_pct: c.mic_gain_pct,
            stretch_16_9: c.stretch_16_9,
            privacy_target_exe: c.privacy_target_exe.clone(),
        }
    }
}

impl ReplayParams {
    fn max_fragments(&self) -> usize {
        ((self.buffer_secs as usize) / FRAGMENT_SECS).max(5) + 1
    }
}

pub fn managed_ffmpeg_path() -> PathBuf {
    env::var_os("APPDATA")
        .map(|p| PathBuf::from(p).join("monocap").join("ffmpeg.exe"))
        .unwrap_or_else(|| PathBuf::from("ffmpeg.exe"))
}

pub fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe() {
        let local = exe.with_file_name("ffmpeg.exe");
        if local.is_file() {
            return Some(local);
        }
    }
    let managed = managed_ffmpeg_path();
    if managed.is_file() {
        return Some(managed);
    }
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let p = dir.join("ffmpeg.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for fallback in [
        r"C:\Program Files\ShareX\ffmpeg.exe",
        r"C:\Program Files\Jellyfin\Server\ffmpeg.exe",
    ] {
        let p = PathBuf::from(fallback);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

const FFMPEG_URLS: &[&str] = &[
    "https://github.com/ShareX/FFmpeg/releases/download/v8.1.1/ffmpeg-8.1.1-win-x64.zip",
    "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip",
];

/// Downloads and extracts `ffmpeg.exe` into `%APPDATA%\monocap\ffmpeg.exe` using
/// built-in Windows `curl.exe` and `tar.exe` (zero extra crates).
pub fn download_ffmpeg(on_stage: impl Fn(&str)) -> Result<PathBuf, String> {
    let dest = managed_ffmpeg_path();
    let dest_dir = dest
        .parent()
        .ok_or_else(|| "Invalid APPDATA path".to_string())?;
    fs::create_dir_all(dest_dir).map_err(|e| format!("Создать папку: {e}"))?;

    let nonce = Local::now().timestamp_nanos_opt().unwrap_or(0);
    let work_dir = env::temp_dir().join(format!("monocap_ffmpeg_{nonce}"));
    let zip_path = work_dir.join("ffmpeg.zip");
    let extract_dir = work_dir.join("out");
    fs::create_dir_all(&extract_dir).map_err(|e| format!("Создать temp: {e}"))?;

    let res = (|| -> Result<PathBuf, String> {
        let mut downloaded = false;
        let mut last_err = String::new();
        for (i, url) in FFMPEG_URLS.iter().enumerate() {
            on_stage(if i == 0 {
                "Скачивание ffmpeg (~121 МБ)…"
            } else {
                "Скачивание с зеркала BtbN…"
            });
            let out = Command::new("curl.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .args([
                    "-fL",
                    "--retry",
                    "2",
                    "--connect-timeout",
                    "15",
                    "-sS",
                    "-o",
                ])
                .arg(&zip_path)
                .arg(url)
                .output()
                .map_err(|e| format!("Запуск curl.exe: {e}"))?;
            if out.status.success() && zip_path.is_file() {
                downloaded = true;
                break;
            }
            last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let _ = fs::remove_file(&zip_path);
        }
        if !downloaded {
            return Err(if last_err.is_empty() {
                "Не удалось скачать архив ffmpeg".to_string()
            } else {
                last_err
            });
        }

        on_stage("Распаковка ffmpeg.exe…");
        let tar_out = Command::new("tar.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-xf"])
            .arg(&zip_path)
            .args(["-C"])
            .arg(&extract_dir)
            .output()
            .map_err(|e| format!("Запуск tar.exe: {e}"))?;
        if !tar_out.status.success() {
            return Err(format!(
                "Распаковка не удалась: {}",
                String::from_utf8_lossy(&tar_out.stderr).trim()
            ));
        }

        let found = find_file_recursive(&extract_dir, "ffmpeg.exe", 4)
            .ok_or_else(|| "ffmpeg.exe не найден внутри архива".to_string())?;

        on_stage("Проверка ffmpeg.exe…");
        let check = Command::new(&found)
            .creation_flags(CREATE_NO_WINDOW)
            .arg("-version")
            .output()
            .map_err(|e| format!("Проверка ffmpeg: {e}"))?;
        if !check.status.success() {
            return Err("Скачанный ffmpeg.exe не запускается".to_string());
        }

        let tmp_dest = dest.with_extension("exe.tmp");
        let bak_dest = dest.with_extension("exe.bak");
        fs::copy(&found, &tmp_dest).map_err(|e| format!("Копирование ffmpeg: {e}"))?;
        let had_existing = dest.exists();
        if had_existing {
            let _ = fs::remove_file(&bak_dest);
            if let Err(e) = fs::rename(&dest, &bak_dest) {
                let _ = fs::remove_file(&tmp_dest);
                return Err(format!("Резервирование ffmpeg: {e}"));
            }
        }
        if let Err(e) = fs::rename(&tmp_dest, &dest) {
            let _ = fs::remove_file(&tmp_dest);
            if had_existing {
                let _ = fs::rename(&bak_dest, &dest);
            }
            return Err(format!("Установка ffmpeg: {e}"));
        }
        if had_existing {
            let _ = fs::remove_file(&bak_dest);
        }
        Ok(dest)
    })();

    let _ = fs::remove_dir_all(&work_dir);
    res
}

fn find_file_recursive(dir: &Path, target_lower: &str, max_depth: u8) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                if name.eq_ignore_ascii_case(target_lower) {
                    return Some(p);
                }
            }
        } else if max_depth > 0 && p.is_dir() {
            if let Some(hit) = find_file_recursive(&p, target_lower, max_depth - 1) {
                return Some(hit);
            }
        }
    }
    None
}

struct FragEntry {
    data: Arc<Vec<u8>>,
    start_at: Instant,
    end_at: Instant,
}

struct RunSegment {
    init: Arc<Vec<u8>>,
    frags: VecDeque<FragEntry>,
}

#[cfg(test)]
pub type SegmentSnapshot = Vec<(Arc<Vec<u8>>, Vec<Arc<Vec<u8>>>)>;

pub struct TimedSegment {
    pub init: Arc<Vec<u8>>,
    pub frags: Vec<Arc<Vec<u8>>>,
    pub start_at: Instant,
    pub end_at: Instant,
}

fn find_child_box<'a>(mut buf: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
    while buf.len() >= 8 {
        let size = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if size < 8 || size > buf.len() {
            return None;
        }
        if &buf[4..8] == target {
            return Some(&buf[..size]);
        }
        buf = &buf[size..];
    }
    None
}

fn parse_moof_sample_count(moof: &[u8]) -> Option<u32> {
    let traf = find_child_box(moof.get(8..)?, b"traf")?;
    let trun = find_child_box(traf.get(8..)?, b"trun")?;
    if trun.len() >= 16 {
        Some(u32::from_be_bytes([trun[12], trun[13], trun[14], trun[15]]))
    } else {
        None
    }
}

/// Rolling zero-copy in-memory fragmented MP4 ring buffer spanning compatible FFmpeg restarts
/// (e.g. Alt+Tab / UAC / Win+L). Snapshots clone only `Arc` handles (0 extra video bytes in RAM).
pub struct Mp4RingBuffer {
    segments: VecDeque<RunSegment>,
    building_init: Vec<u8>,
    pending_moof: Option<(Vec<u8>, Option<u32>)>,
    total_frags: usize,
    total_bytes: usize,
    max_fragments: usize,
    max_bytes: usize,
    fps: u32,
}

impl Mp4RingBuffer {
    pub fn new(max_fragments: usize, max_bytes: usize) -> Self {
        Self {
            segments: VecDeque::new(),
            building_init: Vec::new(),
            pending_moof: None,
            total_frags: 0,
            total_bytes: 0,
            max_fragments,
            max_bytes,
            fps: 60,
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.fps = fps.max(1);
    }

    pub fn set_max_fragments(&mut self, max_fragments: usize) {
        self.max_fragments = max_fragments.max(1);
        self.evict();
    }

    pub fn clear(&mut self) {
        self.segments.clear();
        self.building_init.clear();
        self.pending_moof = None;
        self.total_frags = 0;
        self.total_bytes = 0;
    }

    pub fn reset_stream_state(&mut self) {
        self.building_init.clear();
        self.pending_moof = None;
    }

    /// Starts a new `RunSegment` reusing the current `init` header so post-pause timestamps
    /// normalize cleanly via `remux_segments_to_file` without `tfdt` gaps.
    pub fn split_segment(&mut self) {
        self.pending_moof = None;
        if let Some(last) = self.segments.back() {
            if !last.frags.is_empty() {
                let init = Arc::clone(&last.init);
                self.segments.push_back(RunSegment {
                    init,
                    frags: VecDeque::new(),
                });
            }
        }
    }

    pub fn push_box(&mut self, kind: [u8; 4], data: Vec<u8>) {
        match &kind {
            b"ftyp" => {
                self.building_init.clear();
                self.pending_moof = None;
                self.building_init.extend_from_slice(&data);
            }
            b"moov" => {
                self.building_init.extend_from_slice(&data);
                let init = Arc::new(std::mem::take(&mut self.building_init));
                // Keep prior segments only if the new run has identical codec/resolution headers.
                let compatible = self
                    .segments
                    .back()
                    .map(|last| last.init.as_ref() == init.as_ref())
                    .unwrap_or(true);
                if !compatible {
                    self.segments.clear();
                    self.total_frags = 0;
                    self.total_bytes = 0;
                }
                // Drop empty trailing segment before pushing the new active run.
                if self.segments.back().map(|s| s.frags.is_empty()).unwrap_or(false) {
                    self.segments.pop_back();
                }
                self.segments.push_back(RunSegment {
                    init,
                    frags: VecDeque::new(),
                });
            }
            b"moof" => {
                let samples = parse_moof_sample_count(&data);
                self.pending_moof = Some((data, samples));
            }
            b"mdat" => {
                if let (Some((mut frag, sample_count)), Some(seg)) =
                    (self.pending_moof.take(), self.segments.back_mut())
                {
                    let now = Instant::now();
                    let dur_secs = sample_count
                        .filter(|&c| c > 0)
                        .map(|c| c as f64 / self.fps.max(1) as f64)
                        .unwrap_or(FRAGMENT_SECS as f64);
                    let frag_dur = Duration::from_secs_f64(dur_secs.max(0.05));
                    let end_at = now;
                    let start_at = if let Some(prev) = seg.frags.back() {
                        let expected_end = prev.end_at + frag_dur;
                        if now.saturating_duration_since(expected_end) <= Duration::from_millis(350)
                            && expected_end.saturating_duration_since(now)
                                <= Duration::from_millis(350)
                        {
                            prev.end_at
                        } else {
                            now.checked_sub(frag_dur).unwrap_or(now)
                        }
                    } else {
                        now.checked_sub(frag_dur).unwrap_or(now)
                    }
                    .min(end_at.checked_sub(Duration::from_millis(50)).unwrap_or(end_at));

                    frag.extend_from_slice(&data);
                    let len = frag.len();
                    seg.frags.push_back(FragEntry {
                        data: Arc::new(frag),
                        start_at,
                        end_at,
                    });
                    self.total_frags += 1;
                    self.total_bytes += len;
                    self.evict();
                }
            }
            _ => {}
        }
    }

    fn evict(&mut self) {
        while self.total_frags > self.max_fragments
            || (self.total_bytes > self.max_bytes && self.total_frags > 1)
        {
            if let Some(front) = self.segments.front_mut() {
                if let Some(old) = front.frags.pop_front() {
                    self.total_frags = self.total_frags.saturating_sub(1);
                    self.total_bytes = self.total_bytes.saturating_sub(old.data.len());
                }
                if front.frags.is_empty() && self.segments.len() > 1 {
                    self.segments.pop_front();
                }
            } else {
                break;
            }
        }
    }

    pub fn stats(&self) -> (usize, usize) {
        (self.total_frags * FRAGMENT_SECS, self.total_bytes)
    }

    /// Zero-copy snapshot: clones only `Arc` pointers (no video bytes copied in RAM).
    #[cfg(test)]
    pub fn snapshot(&self) -> Option<(SegmentSnapshot, usize)> {
        let mut out = Vec::new();
        let mut count = 0usize;
        for seg in &self.segments {
            if !seg.frags.is_empty() {
                count += seg.frags.len();
                out.push((
                    seg.init.clone(),
                    seg.frags.iter().map(|f| f.data.clone()).collect(),
                ));
            }
        }
        if out.is_empty() {
            None
        } else {
            Some((out, count))
        }
    }

    /// Zero-copy snapshot preserving each segment's wall-clock window `[start_at..end_at]`.
    pub fn snapshot_timed(&self) -> Option<(Vec<TimedSegment>, usize)> {
        let mut out = Vec::new();
        let mut count = 0usize;
        for seg in &self.segments {
            if let (Some(first), Some(last)) = (seg.frags.front(), seg.frags.back()) {
                count += seg.frags.len();
                out.push(TimedSegment {
                    init: seg.init.clone(),
                    frags: seg.frags.iter().map(|f| f.data.clone()).collect(),
                    start_at: first.start_at,
                    end_at: last.end_at,
                });
            }
        }
        if out.is_empty() {
            None
        } else {
            Some((out, count))
        }
    }
}

/// Incremental MP4 top-level box splitter for arbitrary byte chunks from a stream.
pub struct BoxSplitter {
    buf: Vec<u8>,
}

impl BoxSplitter {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256 * 1024),
        }
    }

    pub fn feed<F: FnMut([u8; 4], Vec<u8>)>(
        &mut self,
        chunk: &[u8],
        mut on_box: F,
    ) -> Result<(), &'static str> {
        self.buf.extend_from_slice(chunk);
        let mut cursor = 0usize;
        while self.buf.len() - cursor >= 8 {
            let hdr = &self.buf[cursor..cursor + 8];
            let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
            let box_size: usize = if size32 == 1 {
                if self.buf.len() - cursor < 16 {
                    break;
                }
                let ext = u64::from_be_bytes(self.buf[cursor + 8..cursor + 16].try_into().unwrap());
                if ext < 16 {
                    return Err("invalid extended MP4 box size");
                }
                usize::try_from(ext).map_err(|_| "MP4 box size overflow")?
            } else {
                if size32 < 8 {
                    return Err("invalid MP4 box size");
                }
                size32 as usize
            };

            if self.buf.len() - cursor < box_size {
                break;
            }
            let data = self.buf[cursor..cursor + box_size].to_vec();
            cursor += box_size;
            on_box(kind, data);
        }
        if cursor > 0 {
            self.buf.drain(..cursor);
        }
        Ok(())
    }
}

/// Win32 Job Object with `KILL_ON_JOB_CLOSE` so `ffmpeg.exe` never orphans if `monocap` dies.
pub(crate) struct ProcessJob(HANDLE);
unsafe impl Send for ProcessJob {}
unsafe impl Sync for ProcessJob {}

impl ProcessJob {
    pub(crate) fn new() -> Option<Self> {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self(job))
        }
    }

    pub(crate) fn assign(&self, child: &Child) {
        unsafe {
            AssignProcessToJobObject(self.0, child.as_raw_handle() as HANDLE);
        }
    }
}

impl Drop for ProcessJob {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[derive(Clone)]
pub struct ReplayStatus {
    pub running: bool,
    pub standby: bool,
    pub saving: bool,
    pub privacy_paused: bool,
    pub seconds: usize,
    pub max_seconds: usize,
    pub bytes: usize,
    pub encoder_label: String,
    pub last_error: Option<String>,
}

struct AudioCapturePair {
    sys: Option<AudioRingCapture>,
    mic: Option<AudioRingCapture>,
    active: bool,
}

impl AudioCapturePair {
    fn empty() -> Self {
        Self {
            sys: None,
            mic: None,
            active: false,
        }
    }

    fn start_fresh(&mut self, params: &ReplayParams) {
        self.clear();
        let audio_secs = (params.buffer_secs as u64).saturating_add(15);
        self.sys = Some(AudioRingCapture::start(
            CaptureKind::Loopback,
            params.audio_out_id.clone(),
            1.0,
            audio_secs,
        ));
        self.mic = if params.record_mic {
            let mic_gain = (params.mic_gain_pct as f32 / 100.0).clamp(0.25, 3.0);
            Some(AudioRingCapture::start(
                CaptureKind::Microphone,
                params.audio_mic_id.clone(),
                mic_gain,
                audio_secs,
            ))
        } else {
            None
        };
        self.active = true;
    }

    fn pause_keep_ring(&mut self) {
        if let Some(ref mut a) = self.sys {
            a.stop_capture_keep_ring();
        }
        if let Some(ref mut m) = self.mic {
            m.stop_capture_keep_ring();
        }
        self.active = false;
    }

    fn clear(&mut self) {
        if let Some(a) = self.sys.take() {
            a.stop();
        }
        if let Some(m) = self.mic.take() {
            m.stop();
        }
        self.active = false;
    }
}

fn notify_wake(wake: &(Mutex<u64>, Condvar)) {
    if let Ok(mut g) = wake.0.lock() {
        *g = g.wrapping_add(1);
        wake.1.notify_all();
    }
}

pub struct ReplayEngine {
    ffmpeg: Option<PathBuf>,
    params: ReplayParams,
    ring: Arc<Mutex<Mp4RingBuffer>>,
    eco_fullscreen_only: Arc<AtomicBool>,
    standby: Arc<AtomicBool>,
    privacy_target: Arc<Mutex<String>>,
    privacy_paused: Arc<AtomicBool>,
    encoder_label: Arc<Mutex<String>>,
    last_error: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    saving: Arc<AtomicBool>,
    wake: Arc<(Mutex<u64>, Condvar)>,
    active_child: Arc<Mutex<Option<Child>>>,
    job: Arc<Option<ProcessJob>>,
    supervisor: Option<JoinHandle<()>>,
    audio: Arc<Mutex<AudioCapturePair>>,
}

impl ReplayEngine {
    pub fn new(params: ReplayParams) -> Self {
        let max_frags = params.max_fragments();
        let eco_fullscreen_only = Arc::new(AtomicBool::new(params.eco_fullscreen_only));
        let privacy_target = Arc::new(Mutex::new(params.privacy_target_exe.clone()));
        let hw = probe_hardware();
        let mut ring = Mp4RingBuffer::new(max_frags, MAX_BUFFER_BYTES);
        ring.set_fps(params.fps);
        Self {
            ffmpeg: find_ffmpeg(),
            params,
            ring: Arc::new(Mutex::new(ring)),
            eco_fullscreen_only,
            standby: Arc::new(AtomicBool::new(false)),
            privacy_target,
            privacy_paused: Arc::new(AtomicBool::new(false)),
            encoder_label: Arc::new(Mutex::new(hw.encoder.short_label().to_string())),
            last_error: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(true)),
            saving: Arc::new(AtomicBool::new(false)),
            wake: Arc::new((Mutex::new(0), Condvar::new())),
            active_child: Arc::new(Mutex::new(None)),
            job: Arc::new(ProcessJob::new()),
            supervisor: None,
            audio: Arc::new(Mutex::new(AudioCapturePair::empty())),
        }
    }

    pub fn has_ffmpeg(&self) -> bool {
        self.ffmpeg.is_some()
    }

    pub fn refresh_ffmpeg(&mut self) -> bool {
        self.ffmpeg = find_ffmpeg();
        self.ffmpeg.is_some()
    }

    pub fn is_running(&self) -> bool {
        self.supervisor.is_some() && !self.stop.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> ReplayStatus {
        let (seconds, bytes) = self.ring.lock().map(|r| r.stats()).unwrap_or((0, 0));
        let last_error = self.last_error.lock().ok().and_then(|e| e.clone());
        let encoder_label = self
            .encoder_label
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "HEVC".to_string());
        let running = self.is_running();
        ReplayStatus {
            running,
            standby: running && self.standby.load(Ordering::Relaxed),
            saving: self.saving.load(Ordering::Relaxed),
            privacy_paused: self.privacy_paused.load(Ordering::Relaxed),
            seconds: seconds.min(self.params.buffer_secs as usize),
            max_seconds: self.params.buffer_secs as usize,
            bytes,
            encoder_label,
            last_error,
        }
    }

    /// Updates pipeline params; restarts video FFmpeg only if video capture/encode params changed.
    /// Audio device/gain changes hot-swap the independent WASAPI ring without disturbing video FPS.
    pub fn reconfigure(&mut self, next: ReplayParams) -> Result<(), String> {
        let was_running = self.is_running();
        let video_changed = self.params.cqp != next.cqp
            || self.params.fps != next.fps
            || self.params.display_name != next.display_name
            || self.params.stretch_16_9 != next.stretch_16_9;
        let sys_changed = self.params.audio_out_id != next.audio_out_id;
        let mic_changed = self.params.record_mic != next.record_mic
            || self.params.audio_mic_id != next.audio_mic_id
            || self.params.mic_gain_pct != next.mic_gain_pct;

        self.params = next;
        self.eco_fullscreen_only
            .store(self.params.eco_fullscreen_only, Ordering::Relaxed);
        if let Ok(mut pt) = self.privacy_target.lock() {
            *pt = self.params.privacy_target_exe.clone();
        }
        if self.params.privacy_target_exe.trim().is_empty() {
            self.privacy_paused.store(false, Ordering::Relaxed);
        }
        if let Ok(mut r) = self.ring.lock() {
            r.set_max_fragments(self.params.max_fragments());
            r.set_fps(self.params.fps);
        }
        notify_wake(&self.wake);

        let audio_secs = (self.params.buffer_secs as u64).saturating_add(15);
        if was_running && !video_changed {
            if let Ok(mut ap) = self.audio.lock() {
                if ap.active {
                    if let Some(ref sa) = ap.sys {
                        sa.set_max_secs(audio_secs);
                    }
                    if let Some(ref ma) = ap.mic {
                        ma.set_max_secs(audio_secs);
                    }
                    if sys_changed {
                        if let Some(old) = ap.sys.take() {
                            old.stop();
                        }
                        ap.sys = Some(AudioRingCapture::start(
                            CaptureKind::Loopback,
                            self.params.audio_out_id.clone(),
                            1.0,
                            audio_secs,
                        ));
                    }
                    if mic_changed {
                        if let Some(old) = ap.mic.take() {
                            old.stop();
                        }
                        if self.params.record_mic {
                            let mic_gain = (self.params.mic_gain_pct as f32 / 100.0).clamp(0.25, 3.0);
                            ap.mic = Some(AudioRingCapture::start(
                                CaptureKind::Microphone,
                                self.params.audio_mic_id.clone(),
                                mic_gain,
                                audio_secs,
                            ));
                        }
                    }
                }
            }
        } else if was_running && video_changed {
            self.stop();
            self.start()?;
        }
        Ok(())
    }

    pub fn start(&mut self) -> Result<(), String> {
        if self.is_running() {
            return Ok(());
        }
        let ffmpeg = self.ffmpeg.clone().ok_or_else(|| {
            "ffmpeg.exe не найден (положи ffmpeg.exe рядом с monocap.exe или в PATH)".to_string()
        })?;

        self.stop.store(false, Ordering::Relaxed);
        self.standby.store(false, Ordering::Relaxed);
        if let Ok(mut e) = self.last_error.lock() {
            *e = None;
        }
        if let Ok(mut r) = self.ring.lock() {
            r.set_max_fragments(self.params.max_fragments());
            r.set_fps(self.params.fps);
        }

        let ring = self.ring.clone();
        let eco_fullscreen_only = self.eco_fullscreen_only.clone();
        let standby = self.standby.clone();
        let privacy_target = self.privacy_target.clone();
        let privacy_paused = self.privacy_paused.clone();
        let encoder_label = self.encoder_label.clone();
        let last_error = self.last_error.clone();
        let stop = self.stop.clone();
        let wake = self.wake.clone();
        let active_child = self.active_child.clone();
        let job = self.job.clone();
        let audio = self.audio.clone();
        let params = self.params.clone();

        self.supervisor = Some(thread::spawn(move || {
            supervisor_loop(
                ffmpeg,
                params,
                ring,
                eco_fullscreen_only,
                standby,
                privacy_target,
                privacy_paused,
                encoder_label,
                last_error,
                stop,
                wake,
                active_child,
                job,
                audio,
            );
        }));
        Ok(())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.standby.store(false, Ordering::Relaxed);
        self.privacy_paused.store(false, Ordering::Relaxed);
        notify_wake(&self.wake);
        if let Ok(mut guard) = self.active_child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.kill();
            }
        }
        if let Some(j) = self.supervisor.take() {
            let _ = j.join();
        }
        if let Ok(mut ap) = self.audio.lock() {
            ap.clear();
        }
        if let Ok(mut r) = self.ring.lock() {
            r.clear();
        }
    }

    /// Zero-copy snapshot of video segments + aligned WASAPI audio slice, muxed asynchronously.
    pub fn save_async<F>(&self, clips_dir: PathBuf, on_done: F) -> Result<(), String>
    where
        F: FnOnce(Result<(PathBuf, usize, u64), String>) + Send + 'static,
    {
        if self
            .saving
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("Откат уже сохраняется…".to_string());
        }

        let ffmpeg = match self.ffmpeg.clone() {
            Some(f) => f,
            None => {
                self.saving.store(false, Ordering::SeqCst);
                return Err("ffmpeg.exe не найден".to_string());
            }
        };
        let Some((segments, frag_count)) = self.ring.lock().ok().and_then(|r| r.snapshot_timed())
        else {
            self.saving.store(false, Ordering::SeqCst);
            return Err(if self.standby.load(Ordering::Relaxed) {
                "Эко-режим: ожидание игры / fullscreen (буфер пуст)".to_string()
            } else {
                "Буфер пуст (подожди ~2 сек)".to_string()
            });
        };

        let mux_items: Vec<(TimedSegment, Vec<f32>, Option<Vec<f32>>)> = {
            let ap = self.audio.lock().ok();
            segments
                .into_iter()
                .map(|seg| {
                    let sys_pcm = ap
                        .as_ref()
                        .and_then(|a| a.sys.as_ref())
                        .map(|a| a.snapshot_window(seg.start_at, seg.end_at))
                        .unwrap_or_default();
                    let mic_pcm = ap
                        .as_ref()
                        .and_then(|a| a.mic.as_ref())
                        .map(|m| m.snapshot_window(seg.start_at, seg.end_at));
                    (seg, sys_pcm, mic_pcm)
                })
                .collect()
        };

        let duration_secs = (frag_count * FRAGMENT_SECS).min(self.params.buffer_secs as usize);
        let saving_flag = self.saving.clone();
        thread::spawn(move || {
            let res = write_replay_mp4_with_audio(&ffmpeg, &clips_dir, &mux_items)
                .map(|(p, sz)| (p, duration_secs, sz));
            saving_flag.store(false, Ordering::SeqCst);
            on_done(res);
        });
        Ok(())
    }
}

impl Drop for ReplayEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn privacy_exe_stem(value: &str) -> &str {
    match value.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") => stem,
        _ => value,
    }
}

struct PrivacyCache {
    last_checked: Instant,
    last_hwnd: isize,
    last_stem: Option<String>,
    last_paused: bool,
}

impl PrivacyCache {
    fn new() -> Self {
        Self {
            last_checked: Instant::now() - Duration::from_secs(1),
            last_hwnd: 0,
            last_stem: None,
            last_paused: false,
        }
    }

    fn is_paused(&mut self, privacy_target: &Arc<Mutex<String>>) -> bool {
        if self.last_checked.elapsed() < Duration::from_millis(200) {
            return self.last_paused;
        }
        self.last_checked = Instant::now();

        let raw = privacy_target
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.last_paused = false;
            return false;
        }
        let target_stem = privacy_exe_stem(trimmed);

        let hwnd = foreground_hwnd();
        if hwnd != self.last_hwnd {
            self.last_hwnd = hwnd;
            self.last_stem = exe_stem_for_hwnd(hwnd);
        }
        self.last_paused = !self
            .last_stem
            .as_deref()
            .map(|s| s.eq_ignore_ascii_case(target_stem))
            .unwrap_or(false);
        self.last_paused
    }
}

const ECO_ALTTAB_GRACE: Duration = Duration::from_secs(15);

fn should_record_now(
    eco_fullscreen_only: bool,
    privacy_target: &Arc<Mutex<String>>,
    privacy_cache: &mut PrivacyCache,
) -> bool {
    let has_target = privacy_target
        .lock()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if has_target {
        return !privacy_cache.is_paused(privacy_target);
    }
    if eco_fullscreen_only {
        return query_fullscreen_state(0).is_fullscreen();
    }
    true
}

fn wait_standby_event(stop: &AtomicBool, wake: &(Mutex<u64>, Condvar), timeout: Duration) {
    if stop.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(guard) = wake.0.lock() {
        let _ = wake.1.wait_timeout(guard, timeout);
    }
}

#[allow(clippy::too_many_arguments)]
fn supervisor_loop(
    ffmpeg: PathBuf,
    params: ReplayParams,
    ring: Arc<Mutex<Mp4RingBuffer>>,
    eco_fullscreen_only: Arc<AtomicBool>,
    standby_flag: Arc<AtomicBool>,
    privacy_target: Arc<Mutex<String>>,
    privacy_paused_flag: Arc<AtomicBool>,
    encoder_label: Arc<Mutex<String>>,
    last_error: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<u64>, Condvar)>,
    active_child: Arc<Mutex<Option<Child>>>,
    job: Arc<Option<ProcessJob>>,
    audio: Arc<Mutex<AudioCapturePair>>,
) {
    let mut force_hwdownload = false;
    let mut force_x264 = false;
    let mut quick_failures: u32 = 0;
    let mut transient_streak: u32 = 0;
    let mut was_in_standby = false;
    let mut privacy_cache = PrivacyCache::new();

    // Event-driven WinEvent watcher wakes eco standby in <1ms on foreground changes
    // (only installed while in standby; strictly 0% idle CPU).
    let wake_evt = wake.clone();
    let fs_watcher = WinEventFullscreenWatcher::spawn(0, false, move |_is_fs| {
        notify_wake(&wake_evt);
    });

    while !stop.load(Ordering::Relaxed) {
        // Eco / target-game gate: keep ffmpeg and WASAPI completely stopped on desktop (0% GPU/CPU).
        let eco_on = eco_fullscreen_only.load(Ordering::Relaxed);
        if !should_record_now(eco_on, &privacy_target, &mut privacy_cache) {
            if let Ok(mut ap) = audio.lock() {
                ap.pause_keep_ring();
            }
            standby_flag.store(true, Ordering::Relaxed);
            was_in_standby = true;
            fs_watcher.set_active(true);
            // Block on Condvar woken by WinEventFullscreenWatcher (2s fallback catches F11 resizes).
            wait_standby_event(&stop, &wake, Duration::from_secs(2));
            continue;
        }
        fs_watcher.set_active(false);

        if was_in_standby {
            was_in_standby = false;
            standby_flag.store(false, Ordering::Relaxed);
            // Fresh session after standby so an older game's clips do not splice into a new game.
            if let Ok(mut r) = ring.lock() {
                r.clear();
            }
            if let Ok(mut ap) = audio.lock() {
                ap.start_fresh(&params);
            }
        } else {
            standby_flag.store(false, Ordering::Relaxed);
            if let Ok(mut ap) = audio.lock() {
                if !ap.active {
                    ap.start_fresh(&params);
                }
            }
        }

        if let Ok(mut r) = ring.lock() {
            r.reset_stream_state();
        }

        let hw = probe_hardware();
        let display = resolve_display(&hw.displays, &params.display_name).cloned();
        let encoder = if force_x264 {
            VideoEncoder::X264
        } else {
            hw.encoder
        };
        let zero_copy = !force_hwdownload
            && !params.stretch_16_9
            && encoder == VideoEncoder::NvencHevc
            && display
                .as_ref()
                .map(|d| Some(d.vendor_id) == encoder.vendor_id())
                .unwrap_or(false);

        if let Ok(mut lbl) = encoder_label.lock() {
            *lbl = if zero_copy {
                format!("{} (0-copy)", encoder.short_label())
            } else {
                encoder.short_label().to_string()
            };
        }

        let started_at = Instant::now();
        let mut cmd = build_capture_command(
            &ffmpeg,
            &params,
            display.as_ref(),
            encoder,
            zero_copy,
        );
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                set_err(&last_error, format!("Не удалось запустить ffmpeg: {e}"));
                sleep_interruptible(&stop, Duration::from_secs(3));
                continue;
            }
        };
        if let Some(j) = job.as_ref() {
            j.assign(&child);
        }

        let mut stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let err_handle = thread::spawn(move || {
            let mut s = String::new();
            let mut reader = stderr;
            let _ = reader.read_to_string(&mut s);
            s
        });

        if let Ok(mut guard) = active_child.lock() {
            *guard = Some(child);
        }

        let mut splitter = BoxSplitter::new();
        let mut chunk = vec![0u8; 64 * 1024];
        let mut got_fragment = false;
        let mut drop_current_frag = false;
        let mut skipped_during_pause = false;
        let mut last_eco_check = Instant::now();
        let mut eco_inactive_since: Option<Instant> = None;
        let mut entering_standby = false;
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let parse_res = splitter.feed(&chunk[..n], |kind, data| {
                        if &kind == b"mdat" && !got_fragment {
                            got_fragment = true;
                            quick_failures = 0;
                            transient_streak = 0;
                            if let Ok(mut e) = last_error.lock() {
                                *e = None;
                            }
                        }
                        if &kind == b"moof" {
                            drop_current_frag = privacy_cache.is_paused(&privacy_target);
                            privacy_paused_flag.store(drop_current_frag, Ordering::Relaxed);
                            if drop_current_frag {
                                skipped_during_pause = true;
                                return;
                            }
                        } else if &kind == b"mdat" && drop_current_frag {
                            return;
                        }
                        if let Ok(mut r) = ring.lock() {
                            if skipped_during_pause && &kind == b"moof" {
                                r.split_segment();
                                skipped_during_pause = false;
                            }
                            r.push_box(kind, data);
                        }
                    });
                    if parse_res.is_err() {
                        break;
                    }

                    // Check eco/target trigger every 500ms; allow a 15s Alt+Tab grace window
                    // before stopping ffmpeg so short desktop checks don't interrupt clips.
                    if last_eco_check.elapsed() >= Duration::from_millis(500) {
                        last_eco_check = Instant::now();
                        let eco_on = eco_fullscreen_only.load(Ordering::Relaxed);
                        if should_record_now(eco_on, &privacy_target, &mut privacy_cache) {
                            eco_inactive_since = None;
                        } else {
                            let since = *eco_inactive_since.get_or_insert_with(Instant::now);
                            if since.elapsed() >= ECO_ALTTAB_GRACE {
                                entering_standby = true;
                                break;
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }

        if let Ok(mut guard) = active_child.lock() {
            if let Some(mut c) = guard.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }

        let stderr_text = err_handle.join().unwrap_or_default();
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if entering_standby {
            if let Ok(mut ap) = audio.lock() {
                ap.pause_keep_ring();
            }
            standby_flag.store(true, Ordering::Relaxed);
            was_in_standby = true;
            continue;
        }

        let lower = stderr_text.to_lowercase();
        let last_line = stderr_text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("ffmpeg exited")
            .trim()
            .to_string();
        set_err(&last_error, last_line);

        let is_dxgi_transient = lower.contains("access lost")
            || lower.contains("887a0026")
            || lower.contains("cannot duplicate")
            || lower.contains("access denied")
            || lower.contains("80070005");
        if lower.contains("access denied") || lower.contains("80070005") {
            // Lock screen (Win+L) or UAC prompt: keep existing RAM segments intact and retry quietly.
            sleep_interruptible(&stop, Duration::from_millis(1500));
        } else if is_dxgi_transient {
            // F11 / Alt+Tab / OpenGL fullscreen mode switch: never degrade GPU zero-copy to CPU hwdownload.
            transient_streak = transient_streak.saturating_add(1);
            let wait_ms = if transient_streak <= 10 { 200 } else { 600 };
            sleep_interruptible(&stop, Duration::from_millis(wait_ms));
        } else if !got_fragment && started_at.elapsed() < Duration::from_secs(5) {
            transient_streak = 0;
            quick_failures += 1;
            if !force_hwdownload && quick_failures == 1 {
                force_hwdownload = true;
            } else if !force_x264 && quick_failures >= 2 {
                force_x264 = true;
            } else {
                // Reset fallbacks after sustained failure so hardware recovery works later.
                force_hwdownload = false;
                force_x264 = false;
                quick_failures = 0;
            }
            sleep_interruptible(&stop, Duration::from_secs(2));
        } else {
            // Normal recovery after Alt+Tab / fullscreen mode switch (keeps prior compatible segments).
            // Reset any temporary CPU/x264 fallback after a working run so GPU zero-copy can resume.
            if got_fragment && started_at.elapsed() >= Duration::from_secs(30) {
                force_hwdownload = false;
                force_x264 = false;
                quick_failures = 0;
            }
            sleep_interruptible(&stop, Duration::from_millis(150));
        }
    }
}

fn build_capture_command(
    ffmpeg: &Path,
    params: &ReplayParams,
    display: Option<&DisplayTarget>,
    encoder: VideoEncoder,
    zero_copy: bool,
) -> Command {
    let mut cmd = Command::new(ffmpeg);
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    cmd.args(["-hide_banner", "-loglevel", "error"]);

    let (adapter_idx, output_idx) = display
        .map(|d| (d.adapter_idx, d.output_idx))
        .unwrap_or((0, 0));
    cmd.args([
        "-init_hw_device",
        &format!("d3d11va=gpu:{adapter_idx}"),
        "-filter_hw_device",
        "gpu",
    ]);

    let gop = (params.fps * FRAGMENT_SECS as u32).to_string();
    let qp = params.cqp.to_string();
    let dda = format!(
        "ddagrab=output_idx={output_idx}:framerate={}:draw_mouse=1:dup_frames=1",
        params.fps
    );
    // shortcut: scale_d3d11 fails with E_INVALIDARG (80070057) on ddagrab frames and d3d11va->cuda hwmap
    // is unimplemented in FFmpeg; hwdownload+scale guarantees true 16:9 pixels for Discord/Telegram.
    let v_filter = if zero_copy {
        format!("{dda}[v]")
    } else if params.stretch_16_9 {
        let scale = "scale=trunc(ih*16/9/2)*2:ih:flags=bilinear,setsar=1";
        if encoder == VideoEncoder::X264 {
            format!("{dda},hwdownload,format=bgra,{scale},format=yuv420p[v]")
        } else {
            format!("{dda},hwdownload,format=bgra,{scale}[v]")
        }
    } else if encoder == VideoEncoder::X264 {
        format!("{dda},hwdownload,format=bgra,format=yuv420p[v]")
    } else {
        format!("{dda},hwdownload,format=bgra[v]")
    };

    cmd.args(["-filter_complex", &v_filter, "-map", "[v]"]);

    match encoder {
        VideoEncoder::NvencHevc => {
            cmd.args([
                "-c:v", "hevc_nvenc",
                "-preset", "p3",
                "-tune", "hq",
                "-rc", "constqp",
                "-qp", &qp,
                "-g", &gop,
                "-bf", "0",
                "-tag:v", "hvc1",
            ]);
        }
        VideoEncoder::AmfHevc => {
            cmd.args([
                "-c:v", "hevc_amf",
                "-quality", "balanced",
                "-rc", "cqp",
                "-qp_i", &qp,
                "-qp_p", &qp,
                "-g", &gop,
                "-tag:v", "hvc1",
            ]);
        }
        VideoEncoder::QsvHevc => {
            cmd.args([
                "-c:v", "hevc_qsv",
                "-global_quality", &qp,
                "-g", &gop,
                "-tag:v", "hvc1",
            ]);
        }
        VideoEncoder::X264 => {
            cmd.args([
                "-c:v", "libx264",
                "-preset", "veryfast",
                "-crf", &qp,
                "-g", &gop,
            ]);
        }
    }

    cmd.args([
        "-fps_mode", "vfr",
        "-color_range", "tv",
        "-colorspace", "bt709",
        "-color_primaries", "bt709",
        "-color_trc", "bt709",
        "-aspect", "16:9",
        "-f", "mp4",
        "-movflags", "frag_keyframe+empty_moov+default_base_moof",
        "pipe:1",
    ]);
    cmd
}

fn mux_segment_with_audio(
    ffmpeg: &Path,
    seg: &TimedSegment,
    sys_pcm: &[f32],
    mic_pcm: Option<&[f32]>,
    out_path: &Path,
    faststart: bool,
) -> Result<(), String> {
    if sys_pcm.is_empty() && mic_pcm.is_none() {
        return remux_single_segment(ffmpeg, &seg.init, &seg.frags, out_path, faststart);
    }

    let pid = std::process::id();
    let nonce = Local::now().timestamp_nanos_opt().unwrap_or(0);
    let sys_pipe = OneShotPcmPipe::spawn(
        format!("monocap_save_sys_{pid}_{nonce}"),
        sys_pcm.to_vec(),
    )?;
    let mic_pipe = match mic_pcm {
        Some(samples) => Some(OneShotPcmPipe::spawn(
            format!("monocap_save_mic_{pid}_{nonce}"),
            samples.to_vec(),
        )?),
        None => None,
    };

    let mut cmd = Command::new(ffmpeg);
    cmd.creation_flags(CREATE_NO_WINDOW).args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-fflags",
        "+genpts",
        "-f",
        "mp4",
        "-i",
        "pipe:0",
        "-thread_queue_size",
        "1024",
        "-f",
        "f32le",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-ch_layout",
        "stereo",
        "-i",
        &sys_pipe.pipe_path,
    ]);

    if let Some(ref mp) = mic_pipe {
        cmd.args([
            "-thread_queue_size",
            "1024",
            "-f",
            "f32le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-ch_layout",
            "stereo",
            "-i",
            &mp.pipe_path,
            "-filter_complex",
            "[1:a]asplit=2[a1_mix][a1_out];[2:a]asplit=2[a2_mix][a2_out];[a1_mix][a2_mix]amix=inputs=2:duration=longest:normalize=0[amix]",
            "-map",
            "0:v:0",
            "-map",
            "[amix]",
            "-map",
            "[a1_out]",
            "-map",
            "[a2_out]",
        ]);
    } else {
        cmd.args(["-map", "0:v:0", "-map", "1:a:0"]);
    }

    cmd.args([
        "-c:v",
        "copy",
        "-c:a",
        "aac",
        "-avoid_negative_ts",
        "make_zero",
        "-shortest",
    ]);

    if mic_pipe.is_some() {
        cmd.args([
            "-b:a:0", "320k",
            "-b:a:1", "320k",
            "-b:a:2", "256k",
            "-metadata:s:a:0", "title=All",
            "-metadata:s:a:1", "title=Games",
            "-metadata:s:a:2", "title=Mic",
        ]);
    } else {
        cmd.args(["-b:a:0", "320k", "-metadata:s:a:0", "title=Games"]);
    }

    if faststart {
        cmd.args(["-movflags", "+faststart"]);
    }

    let mut child = match cmd
        .arg(out_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            sys_pipe.finish(true);
            if let Some(m) = mic_pipe {
                m.finish(true);
            }
            return Err(format!("Spawn ffmpeg mux failed: {e}"));
        }
    };

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stderr = child.stderr.take().expect("piped stderr");
    let err_thread = thread::spawn(move || {
        let mut s = String::new();
        let mut r = stderr;
        let _ = r.read_to_string(&mut s);
        s
    });

    let init = seg.init.clone();
    let frags = seg.frags.clone();
    let video_thread = thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(&init)?;
        for frag in &frags {
            stdin.write_all(frag)?;
        }
        stdin.flush()?;
        drop(stdin);
        Ok(())
    });

    let status = child
        .wait()
        .map_err(|e| format!("Wait ffmpeg mux failed: {e}"))?;
    let write_res = video_thread.join().unwrap_or(Ok(()));
    let err_msg = err_thread.join().unwrap_or_default();
    sys_pipe.finish(true);
    if let Some(m) = mic_pipe {
        m.finish(true);
    }

    if write_res.is_err() || !status.success() {
        return Err(format!("Mux failed ({}): {}", status, err_msg.trim()));
    }
    Ok(())
}

fn remux_single_segment(
    ffmpeg: &Path,
    init: &[u8],
    fragments: &[Arc<Vec<u8>>],
    out_path: &Path,
    faststart: bool,
) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.creation_flags(CREATE_NO_WINDOW).args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-fflags",
        "+genpts",
        "-i",
        "pipe:0",
        "-map",
        "0",
        "-c",
        "copy",
        "-avoid_negative_ts",
        "make_zero",
    ]);
    if faststart {
        cmd.args(["-movflags", "+faststart"]);
    }
    let mut child = cmd
        .arg(out_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Spawn ffmpeg remux failed: {e}"))?;

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stderr = child.stderr.take().expect("piped stderr");
    let err_thread = thread::spawn(move || {
        let mut s = String::new();
        let mut r = stderr;
        let _ = r.read_to_string(&mut s);
        s
    });

    let write_res = (|| -> std::io::Result<()> {
        stdin.write_all(init)?;
        for frag in fragments {
            stdin.write_all(frag)?;
        }
        stdin.flush()
    })();
    drop(stdin);

    let status = child
        .wait()
        .map_err(|e| format!("Wait ffmpeg remux failed: {e}"))?;
    let err_msg = err_thread.join().unwrap_or_default();

    if write_res.is_err() || !status.success() {
        return Err(format!("Remux failed ({}): {}", status, err_msg.trim()));
    }
    Ok(())
}

#[cfg(test)]
pub fn remux_segments_to_file(
    ffmpeg: &Path,
    segments: &SegmentSnapshot,
    out_path: &Path,
) -> Result<u64, String> {
    if segments.is_empty() {
        return Err("Empty replay snapshot".to_string());
    }
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Create clips dir failed: {e}"))?;
    }
    let tmp_out = out_path.with_extension("tmp.mp4");

    if segments.len() == 1 {
        let (init, frags) = &segments[0];
        if let Err(e) = remux_single_segment(ffmpeg, init, frags, &tmp_out, true) {
            let _ = fs::remove_file(&tmp_out);
            return Err(e);
        }
    } else {
        let nonce = Local::now().timestamp_nanos_opt().unwrap_or(0);
        let temp_dir = env::temp_dir();
        let mut seg_files = Vec::with_capacity(segments.len());
        let list_path = temp_dir.join(format!("monocap_concat_{nonce}.txt"));

        let res = (|| -> Result<(), String> {
            let mut list_body = String::new();
            for (i, (init, frags)) in segments.iter().enumerate() {
                let seg_path = temp_dir.join(format!("monocap_seg_{nonce}_{i}.mp4"));
                remux_single_segment(ffmpeg, init, frags, &seg_path, false)?;
                let escaped = seg_path
                    .to_string_lossy()
                    .replace('\\', "/")
                    .replace('\'', "'\\''");
                list_body.push_str(&format!("file '{escaped}'\n"));
                seg_files.push(seg_path);
            }
            fs::write(&list_path, list_body).map_err(|e| format!("Write concat list: {e}"))?;
            concat_segment_files(ffmpeg, &list_path, &tmp_out)
        })();

        let _ = fs::remove_file(&list_path);
        for f in seg_files {
            let _ = fs::remove_file(f);
        }
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp_out);
            return Err(e);
        }
    }

    fs::rename(&tmp_out, out_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_out);
        format!("Rename clip failed: {e}")
    })?;
    Ok(fs::metadata(out_path).map(|m| m.len()).unwrap_or(0))
}

fn concat_segment_files(ffmpeg: &Path, list_path: &Path, tmp_out: &Path) -> Result<(), String> {
    let out = Command::new(ffmpeg)
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
        ])
        .arg(list_path)
        .args(["-map", "0", "-c", "copy", "-movflags", "+faststart"])
        .arg(tmp_out)
        .output()
        .map_err(|e| format!("Spawn concat failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "Concat failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub fn mux_timed_segments_to_file(
    ffmpeg: &Path,
    items: &[(TimedSegment, Vec<f32>, Option<Vec<f32>>)],
    out_path: &Path,
) -> Result<u64, String> {
    if items.is_empty() {
        return Err("Empty replay snapshot".to_string());
    }
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Create clips dir failed: {e}"))?;
    }
    let tmp_out = out_path.with_extension("tmp.mp4");

    if items.len() == 1 {
        let (seg, sys_pcm, mic_pcm) = &items[0];
        if let Err(e) = mux_segment_with_audio(
            ffmpeg,
            seg,
            sys_pcm,
            mic_pcm.as_deref(),
            &tmp_out,
            true,
        ) {
            let _ = fs::remove_file(&tmp_out);
            return Err(e);
        }
    } else {
        let nonce = Local::now().timestamp_nanos_opt().unwrap_or(0);
        let temp_dir = env::temp_dir();
        let mut seg_files = Vec::with_capacity(items.len());
        let list_path = temp_dir.join(format!("monocap_concat_{nonce}.txt"));

        let res = (|| -> Result<(), String> {
            let mut list_body = String::new();
            for (i, (seg, sys_pcm, mic_pcm)) in items.iter().enumerate() {
                let seg_path = temp_dir.join(format!("monocap_seg_{nonce}_{i}.mp4"));
                mux_segment_with_audio(
                    ffmpeg,
                    seg,
                    sys_pcm,
                    mic_pcm.as_deref(),
                    &seg_path,
                    false,
                )?;
                let escaped = seg_path
                    .to_string_lossy()
                    .replace('\\', "/")
                    .replace('\'', "'\\''");
                list_body.push_str(&format!("file '{escaped}'\n"));
                seg_files.push(seg_path);
            }
            fs::write(&list_path, list_body).map_err(|e| format!("Write concat list: {e}"))?;
            concat_segment_files(ffmpeg, &list_path, &tmp_out)
        })();

        let _ = fs::remove_file(&list_path);
        for f in seg_files {
            let _ = fs::remove_file(f);
        }
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp_out);
            return Err(e);
        }
    }

    fs::rename(&tmp_out, out_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_out);
        format!("Rename clip failed: {e}")
    })?;
    Ok(fs::metadata(out_path).map(|m| m.len()).unwrap_or(0))
}

fn write_replay_mp4_with_audio(
    ffmpeg: &Path,
    dir: &Path,
    items: &[(TimedSegment, Vec<f32>, Option<Vec<f32>>)],
) -> Result<(PathBuf, u64), String> {
    let stamp = Local::now().format("%Y-%m-%d %H-%M-%S");
    let mut path = dir.join(format!("Replay {stamp}.mp4"));
    if path.exists() {
        let ms = Local::now().timestamp_subsec_millis();
        path = dir.join(format!("Replay {stamp}-{ms:03}.mp4"));
    }
    let size = mux_timed_segments_to_file(ffmpeg, items, &path)?;
    Ok((path, size))
}

fn set_err(slot: &Arc<Mutex<Option<String>>>, msg: String) {
    if let Ok(mut g) = slot.lock() {
        *g = Some(msg);
    }
}

fn sleep_interruptible(stop: &AtomicBool, dur: Duration) {
    let end = Instant::now() + dur;
    while !stop.load(Ordering::Relaxed) && Instant::now() < end {
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn find_file_recursive_locates_nested_ffmpeg() {
        let root = env::temp_dir().join(format!("monocap_find_test_{}", std::process::id()));
        let nested = root.join("ffmpeg-8.1").join("bin");
        fs::create_dir_all(&nested).unwrap();
        let target = nested.join("ffmpeg.exe");
        fs::write(&target, b"stub").unwrap();
        let found = find_file_recursive(&root, "ffmpeg.exe", 4);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(found, Some(target));
    }

    #[test]
    fn multi_segment_ring_keeps_compatible_restarts_and_drops_incompatible() {
        let mut ring = Mp4RingBuffer::new(3, 4096);
        let feed_run = |ring: &mut Mp4RingBuffer, moov: &[u8], ids: &[u8]| {
            ring.push_box(*b"ftyp", make_box(b"ftyp", b"isom"));
            ring.push_box(*b"moov", make_box(b"moov", moov));
            for &id in ids {
                ring.push_box(*b"moof", make_box(b"moof", &[id; 4]));
                ring.push_box(*b"mdat", make_box(b"mdat", &[id; 8]));
            }
        };

        // Run 1 + compatible Run 2 (simulating Alt+Tab): must span both segments and evict oldest.
        feed_run(&mut ring, b"1080p", &[1, 2]);
        feed_run(&mut ring, b"1080p", &[3, 4]);
        let (segs, count) = ring.snapshot().unwrap();
        assert_eq!(count, 3);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].1.len(), 1); // fragment 2 kept, fragment 1 evicted
        assert_eq!(segs[0].1[0][8], 2);
        assert_eq!(segs[1].1.len(), 2); // fragments 3 and 4

        // Incompatible Run 3 (resolution changed): older segments cleared cleanly.
        feed_run(&mut ring, b"1440x", &[5]);
        let (segs2, count2) = ring.snapshot().unwrap();
        assert_eq!(count2, 1);
        assert_eq!(segs2.len(), 1);
        assert_eq!(segs2[0].1[0][8], 5);
    }

    #[test]
    fn ffmpeg_multi_segment_concat_remux_end_to_end() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        let gen_run = |ring: &mut Mp4RingBuffer| {
            let mut child = Command::new(&ffmpeg)
                .creation_flags(CREATE_NO_WINDOW)
                .args([
                    "-hide_banner", "-loglevel", "error",
                    "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30:duration=4",
                    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=4,aformat=channel_layouts=stereo",
                    "-c:v", "hevc_nvenc", "-preset", "p4", "-rc", "constqp", "-qp", "24", "-g", "60", "-tag:v", "hvc1",
                    "-c:a", "aac", "-b:a", "128k",
                    "-f", "mp4", "-movflags", "frag_keyframe+empty_moov+default_base_moof",
                    "pipe:1",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn ffmpeg test");
            let mut splitter = BoxSplitter::new();
            let mut out = child.stdout.take().unwrap();
            let mut buf = [0u8; 16384];
            loop {
                let n = out.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                splitter.feed(&buf[..n], |k, d| ring.push_box(k, d)).unwrap();
            }
            assert!(child.wait().unwrap().success());
        };

        let mut ring = Mp4RingBuffer::new(3, 64 * 1024 * 1024);
        gen_run(&mut ring);
        gen_run(&mut ring); // simulates Alt+Tab restart with matching headers

        let (segs, count) = ring.snapshot().expect("snapshot ready");
        assert_eq!(segs.len(), 2);
        assert_eq!(count, 3);

        let out_file = env::temp_dir().join(format!("monocap_concat_test_{}.mp4", std::process::id()));
        let size = remux_segments_to_file(&ffmpeg, &segs, &out_file).expect("concat remux ok");
        assert!(size > 2048);
        let bytes = fs::read(&out_file).unwrap();
        assert_eq!(&bytes[4..8], b"ftyp");
        let _ = fs::remove_file(&out_file);
    }

    #[test]
    fn ffmpeg_decoupled_video_plus_audio_mux_end_to_end() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        let mut ring = Mp4RingBuffer::new(4, 64 * 1024 * 1024);
        ring.set_fps(60);

        let mut child = Command::new(&ffmpeg)
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=60:duration=2",
                "-c:v", "hevc_nvenc", "-preset", "p3", "-rc", "constqp", "-qp", "24", "-g", "120", "-bf", "0", "-tag:v", "hvc1",
                "-f", "mp4", "-movflags", "frag_keyframe+empty_moov+default_base_moof",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn video-only test");
        let mut splitter = BoxSplitter::new();
        let mut out = child.stdout.take().unwrap();
        let mut buf = [0u8; 16384];
        loop {
            let n = out.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            splitter.feed(&buf[..n], |k, d| ring.push_box(k, d)).unwrap();
        }
        assert!(child.wait().unwrap().success());

        let (timed, count) = ring.snapshot_timed().expect("timed snapshot");
        assert_eq!(count, 1);
        let sys_pcm = vec![0.1_f32; 48_000 * 2 * 2];
        let mic_pcm = vec![-0.05_f32; 48_000 * 2 * 2];
        let items: Vec<_> = timed
            .into_iter()
            .map(|s| (s, sys_pcm.clone(), Some(mic_pcm.clone())))
            .collect();

        let out_file = env::temp_dir().join(format!("monocap_mux_test_{}.mp4", std::process::id()));
        let size = mux_timed_segments_to_file(&ffmpeg, &items, &out_file).expect("decoupled mux ok");
        assert!(size > 4096);
        let info = Command::new(&ffmpeg)
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-hide_banner", "-i"])
            .arg(&out_file)
            .output()
            .unwrap();
        let probe = String::from_utf8_lossy(&info.stderr);
        assert!(probe.contains("60 fps"), "expected 60 fps in probe:\n{probe}");
        assert!(probe.contains("Stream #0:1"), "missing All track:\n{probe}");
        assert!(probe.contains("Stream #0:2"), "missing Games track:\n{probe}");
        assert!(probe.contains("Stream #0:3"), "missing Mic track:\n{probe}");
        let _ = fs::remove_file(&out_file);
    }
}


#[cfg(test)]
mod privacy_name_tests {
    use super::*;
    #[test]
    fn privacy_names_are_safe_at_unicode_boundaries() {
        for name in ["игра1", "😀x", "пример", "测试", "game"] {
            assert_eq!(privacy_exe_stem(name), name);
            assert_eq!(privacy_exe_stem(&format!("{}.EXE", name)), name);
        }
        assert_eq!(privacy_exe_stem("game.bin"), "game.bin");
    }
}
