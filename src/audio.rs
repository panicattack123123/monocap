//! Wall-clock paced WASAPI capture (desktop loopback & mic) streaming 48kHz stereo f32le
//! into a Windows Named Pipe so FFmpeg never blocks during silence or device switches.

use std::collections::VecDeque;
use std::f32::consts::TAU;
use std::fs::OpenOptions;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows_sys::Win32::Storage::FileSystem::{WriteFile, PIPE_ACCESS_OUTBOUND};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT,
};

pub const TARGET_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const CHUNK_MS: u64 = 10;
const CHUNK_FRAMES: usize = (TARGET_RATE as usize * CHUNK_MS as usize) / 1000; // 480 frames
const MAX_QUEUE_FRAMES: usize = (TARGET_RATE as usize * 150) / 1000; // cap drift at 150ms

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_PCM_DATA1: u32 = 1;
const SUBTYPE_IEEE_FLOAT_DATA1: u32 = 3;

#[derive(Clone, Copy)]
pub enum CaptureKind {
    Loopback,
    Microphone,
}

#[derive(Debug, Clone)]
pub struct AudioDeviceItem {
    pub id: String,
    pub name: String,
}

/// Lists active Windows WASAPI playback (`Loopback`) or recording (`Microphone`) devices.
pub fn list_audio_devices(kind: CaptureKind) -> Vec<AudioDeviceItem> {
    let mut out = Vec::new();
    unsafe {
        let co_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let flow = match kind {
            CaptureKind::Loopback => eRender,
            CaptureKind::Microphone => eCapture,
        };
        if let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        {
            if let Ok(coll) = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) {
                let count = coll.GetCount().unwrap_or(0);
                for i in 0..count {
                    if let Ok(dev) = coll.Item(i) {
                        let id = dev
                            .GetId()
                            .ok()
                            .map(|p| {
                                let s = p.to_string().unwrap_or_default();
                                CoTaskMemFree(Some(p.0 as *const _));
                                s
                            })
                            .unwrap_or_default();
                        if id.is_empty() {
                            continue;
                        }
                        let name = device_friendly_name(&dev).unwrap_or_else(|| id.clone());
                        out.push(AudioDeviceItem { id, name });
                    }
                }
            }
        }
        if co_ok {
            CoUninitialize();
        }
    }
    out
}

unsafe fn device_friendly_name(dev: &IMMDevice) -> Option<String> {
    let store = dev.OpenPropertyStore(STGM_READ).ok()?;
    let prop = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
    let pwstr = PropVariantToStringAlloc(&prop).ok()?;
    let name = pwstr.to_string().ok();
    CoTaskMemFree(Some(pwstr.0 as *const _));
    name
}

const REPLAY_SAVED_WAV: &[u8] = include_bytes!("../assets/replay_saved.wav");

/// Plays the confirmation sound in-memory via `PlaySoundW` with local 16-bit PCM volume scaling.
pub fn play_save_chime(volume: f32) {
    let vol = volume.clamp(0.0, 1.0);
    if vol <= 0.001 {
        return;
    }

    static SCALED_WAV: OnceLock<std::sync::Mutex<Vec<u8>>> = OnceLock::new();
    let base: &[u8] = if REPLAY_SAVED_WAV.len() >= 44 {
        REPLAY_SAVED_WAV
    } else {
        static FALLBACK: OnceLock<Vec<u8>> = OnceLock::new();
        FALLBACK.get_or_init(build_chime_wav)
    };

    unsafe {
        if (vol - 1.0).abs() < 0.01 {
            PlaySoundW(
                base.as_ptr() as *const u16,
                null_mut(),
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
            return;
        }

        // Acquire the buffer lock BEFORE stopping async playback so two concurrent chimes
        // can never mutate `buf` while `PlaySoundW(SND_MEMORY | SND_ASYNC)` is still reading it.
        let lock = SCALED_WAV.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        if let Ok(mut buf) = lock.lock() {
            PlaySoundW(null(), null_mut(), 0);
            buf.clear();
            buf.extend_from_slice(base);
            scale_pcm16_wav_in_place(&mut buf, vol);
            PlaySoundW(
                buf.as_ptr() as *const u16,
                null_mut(),
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
        }
    }
}

fn scale_pcm16_wav_in_place(wav: &mut [u8], vol: f32) {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return;
    }
    let mut pos = 12usize;
    let mut is_pcm16 = false;
    while pos + 8 <= wav.len() {
        let id = [wav[pos], wav[pos + 1], wav[pos + 2], wav[pos + 3]];
        let size = u32::from_le_bytes([wav[pos + 4], wav[pos + 5], wav[pos + 6], wav[pos + 7]]) as usize;
        let payload_start = pos + 8;
        let payload_end = payload_start.saturating_add(size).min(wav.len());
        if &id == b"fmt " && payload_end - payload_start >= 16 {
            let fmt_tag = u16::from_le_bytes([wav[payload_start], wav[payload_start + 1]]);
            let bits = u16::from_le_bytes([wav[payload_start + 14], wav[payload_start + 15]]);
            is_pcm16 = fmt_tag == 1 && bits == 16;
        } else if &id == b"data" && is_pcm16 {
            for sample_bytes in wav[payload_start..payload_end].chunks_exact_mut(2) {
                let s = i16::from_le_bytes([sample_bytes[0], sample_bytes[1]]);
                let scaled = (s as f32 * vol)
                    .round()
                    .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                sample_bytes.copy_from_slice(&scaled.to_le_bytes());
            }
            break;
        }
        // RIFF chunks are word-aligned (padded to even byte boundary).
        pos = payload_start.saturating_add(size + (size & 1));
    }
}

fn build_chime_wav() -> Vec<u8> {
    let sr: u32 = 44_100;
    let total = (sr as usize * 70) / 1000; // 70 ms
    let half = total / 2;
    let data_bytes = (total * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&sr.to_le_bytes());
    wav.extend_from_slice(&(sr * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());

    for i in 0..total {
        let t = i as f32 / sr as f32;
        let (freq, local_pos) = if i < half {
            (880.0_f32, i as f32 / half as f32)
        } else {
            (1318.5_f32, (i - half) as f32 / (total - half) as f32)
        };
        let env = (local_pos * std::f32::consts::PI).sin();
        let s = (TAU * freq * t).sin() * env * 0.16;
        let pcm = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        wav.extend_from_slice(&pcm.to_le_bytes());
    }
    wav
}

struct AudioChunk {
    start_at: Instant,
    samples: Vec<f32>,
}

/// Rolling in-memory 48kHz stereo `f32` audio ring buffer decoupled from video capture.
pub struct AudioRingBuffer {
    chunks: VecDeque<AudioChunk>,
    max_duration: Duration,
}

impl AudioRingBuffer {
    pub fn new(max_secs: u64) -> Self {
        Self {
            chunks: VecDeque::new(),
            max_duration: Duration::from_secs(max_secs.max(10)),
        }
    }

    pub fn set_max_secs(&mut self, max_secs: u64) {
        self.max_duration = Duration::from_secs(max_secs.max(10));
        self.evict(Instant::now());
    }

    pub fn push_chunk(&mut self, start_at: Instant, samples: Vec<f32>, now: Instant) {
        if samples.is_empty() {
            return;
        }
        self.chunks.push_back(AudioChunk { start_at, samples });
        self.evict(now);
    }

    fn evict(&mut self, now: Instant) {
        let cutoff = now.checked_sub(self.max_duration);
        let Some(cutoff) = cutoff else {
            return;
        };
        while let Some(front) = self.chunks.front() {
            let frames = front.samples.len() / CHANNELS;
            let end_at =
                front.start_at + Duration::from_secs_f64(frames as f64 / TARGET_RATE as f64);
            if end_at < cutoff {
                self.chunks.pop_front();
            } else {
                break;
            }
        }
    }

    /// Slices `[win_start..win_end]` into a contiguous 48kHz stereo `f32` buffer,
    /// zero-filling any silent gaps so total sample count strictly matches window duration.
    pub fn slice_window(&self, win_start: Instant, win_end: Instant) -> Vec<f32> {
        if win_end <= win_start {
            return Vec::new();
        }
        let dur_secs = win_end.duration_since(win_start).as_secs_f64();
        let total_frames = (dur_secs * TARGET_RATE as f64).round() as usize;
        if total_frames == 0 {
            return Vec::new();
        }
        let mut out = vec![0.0f32; total_frames * CHANNELS];

        for chunk in &self.chunks {
            let c_frames = chunk.samples.len() / CHANNELS;
            if c_frames == 0 {
                continue;
            }
            let c_end =
                chunk.start_at + Duration::from_secs_f64(c_frames as f64 / TARGET_RATE as f64);
            let ov_start = win_start.max(chunk.start_at);
            let ov_end = win_end.min(c_end);
            if ov_end <= ov_start {
                continue;
            }
            let dst_frame = (ov_start.duration_since(win_start).as_secs_f64() * TARGET_RATE as f64)
                .round() as usize;
            let src_frame = (ov_start.duration_since(chunk.start_at).as_secs_f64()
                * TARGET_RATE as f64)
                .round() as usize;
            let copy_frames = (ov_end.duration_since(ov_start).as_secs_f64() * TARGET_RATE as f64)
                .round() as usize;
            if dst_frame >= total_frames || src_frame >= c_frames {
                continue;
            }
            let n = copy_frames
                .min(total_frames - dst_frame)
                .min(c_frames - src_frame);
            if n > 0 {
                out[dst_frame * CHANNELS..(dst_frame + n) * CHANNELS].copy_from_slice(
                    &chunk.samples[src_frame * CHANNELS..(src_frame + n) * CHANNELS],
                );
            }
        }
        out
    }
}

pub struct AudioRingCapture {
    ring: Arc<Mutex<AudioRingBuffer>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl AudioRingCapture {
    pub fn start(
        kind: CaptureKind,
        preferred_device_id: String,
        gain: f32,
        max_secs: u64,
    ) -> Self {
        let ring = Arc::new(Mutex::new(AudioRingBuffer::new(max_secs)));
        let stop = Arc::new(AtomicBool::new(false));
        let ring_t = ring.clone();
        let stop_t = stop.clone();
        let join = thread::spawn(move || {
            run_ring_loop(kind, preferred_device_id, gain, ring_t, stop_t);
        });
        Self {
            ring,
            stop,
            join: Some(join),
        }
    }

    pub fn set_max_secs(&self, max_secs: u64) {
        if let Ok(mut r) = self.ring.lock() {
            r.set_max_secs(max_secs);
        }
    }

    pub fn snapshot_window(&self, start: Instant, end: Instant) -> Vec<f32> {
        self.ring
            .lock()
            .map(|r| r.slice_window(start, end))
            .unwrap_or_default()
    }

    /// Stops the WASAPI capture thread (0% CPU) while keeping already-recorded
    /// audio chunks intact in RAM so a post-game replay save still includes full audio.
    pub fn stop_capture_keep_ring(&mut self) {
        self.shutdown();
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for AudioRingCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_ring_loop(
    kind: CaptureKind,
    preferred_id: String,
    gain: f32,
    ring: Arc<Mutex<AudioRingBuffer>>,
    stop: Arc<AtomicBool>,
) {
    let co_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let mut cap = WasapiStream::open(kind, &preferred_id, gain);
    let mut reopen_at = Instant::now() + Duration::from_secs(2);
    let mut queue: VecDeque<f32> = VecDeque::with_capacity(MAX_QUEUE_FRAMES * CHANNELS);
    let mut stream_cursor: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        if let Some(stream) = cap.as_mut() {
            if !stream.drain_into(&mut queue) {
                cap = None;
                reopen_at = Instant::now() + Duration::from_millis(500);
            }
        } else if Instant::now() >= reopen_at {
            cap = WasapiStream::open(kind, &preferred_id, gain);
            reopen_at = Instant::now() + Duration::from_secs(2);
        }

        let max_samples = MAX_QUEUE_FRAMES * CHANNELS;
        while queue.len() > max_samples {
            queue.pop_front();
            queue.pop_front();
        }

        if queue.len() >= CHUNK_FRAMES * CHANNELS {
            let avail_frames = queue.len() / CHANNELS;
            let mut samples = Vec::with_capacity(avail_frames * CHANNELS);
            for _ in 0..(avail_frames * CHANNELS) {
                samples.push(queue.pop_front().unwrap_or(0.0));
            }
            let dur = Duration::from_secs_f64(avail_frames as f64 / TARGET_RATE as f64);
            let now = Instant::now();
            let start_at = match stream_cursor {
                Some(cursor)
                    if now.saturating_duration_since(cursor + dur) <= Duration::from_millis(45)
                        && (cursor + dur).saturating_duration_since(now) <= Duration::from_millis(45) =>
                {
                    cursor
                }
                _ => now - dur,
            };
            stream_cursor = Some(start_at + dur);
            if let Ok(mut r) = ring.lock() {
                r.push_chunk(start_at, samples, now);
            }
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }

    drop(cap);
    if co_ok {
        unsafe { CoUninitialize() };
    }
}

/// One-shot Named Pipe writer used only during clip save/mux so video capture never blocks on audio.
pub struct OneShotPcmPipe {
    pub pipe_path: String,
    abort: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl OneShotPcmPipe {
    pub fn spawn(pipe_name: String, samples: Vec<f32>) -> Result<Self, String> {
        let pipe_path = format!(r"\\.\pipe\{pipe_name}");
        let wide: Vec<u16> = pipe_path.encode_utf16().chain(Some(0)).collect();

        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_OUTBOUND,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                131_072,
                0,
                0,
                null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(format!("CreateNamedPipeW({pipe_path}) failed: {}", unsafe {
                GetLastError()
            }));
        }

        let abort = Arc::new(AtomicBool::new(false));
        let abort_t = abort.clone();
        let raw_handle = handle as usize;
        let join = thread::spawn(move || {
            let pipe = raw_handle as HANDLE;
            let connected = unsafe {
                let ok = ConnectNamedPipe(pipe, null_mut());
                ok != 0 || GetLastError() == ERROR_PIPE_CONNECTED
            };
            if connected && !abort_t.load(Ordering::Relaxed) {
                for chunk in samples.chunks(16_384) {
                    if abort_t.load(Ordering::Relaxed) || !write_all(pipe, chunk) {
                        break;
                    }
                }
            }
            unsafe { CloseHandle(pipe) };
        });

        Ok(Self {
            pipe_path,
            abort,
            join: Some(join),
        })
    }

    pub fn finish(mut self, abort_if_blocked: bool) {
        if abort_if_blocked {
            self.abort.store(true, Ordering::Relaxed);
            // Unblock ConnectNamedPipe if FFmpeg exited before opening this pipe.
            let _ = OpenOptions::new().read(true).open(&self.pipe_path);
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for OneShotPcmPipe {
    fn drop(&mut self) {
        if self.join.is_some() {
            self.abort.store(true, Ordering::Relaxed);
            let _ = OpenOptions::new().read(true).open(&self.pipe_path);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }
}

fn write_all(pipe: HANDLE, samples: &[f32]) -> bool {
    let bytes = unsafe {
        std::slice::from_raw_parts(samples.as_ptr() as *const u8, std::mem::size_of_val(samples))
    };
    let mut offset = 0;
    while offset < bytes.len() {
        let mut written: u32 = 0;
        let ok = unsafe {
            WriteFile(
                pipe,
                bytes[offset..].as_ptr(),
                (bytes.len() - offset) as u32,
                &mut written,
                null_mut(),
            )
        };
        if ok == 0 || written == 0 {
            return false;
        }
        offset += written as usize;
    }
    true
}

#[derive(Clone, Copy)]
struct SampleFmt {
    rate: u32,
    channels: usize,
    bits: u16,
    is_float: bool,
}

struct WasapiStream {
    _client: IAudioClient,
    capture: IAudioCaptureClient,
    fmt: SampleFmt,
    kind: CaptureKind,
    follow_default: bool,
    gain: f32,
    device_id: String,
    last_dev_check: Instant,
    scratch: Vec<f32>,
    resampler: LinearResampler,
}

impl WasapiStream {
    fn open(kind: CaptureKind, preferred_id: &str, gain: f32) -> Option<Self> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let (flow, flags) = match kind {
                CaptureKind::Loopback => (eRender, AUDCLNT_STREAMFLAGS_LOOPBACK),
                CaptureKind::Microphone => (eCapture, 0),
            };
            let follow_default = preferred_id.trim().is_empty();
            let dev = if !follow_default {
                let wide: Vec<u16> = preferred_id.encode_utf16().chain(Some(0)).collect();
                enumerator
                    .GetDevice(PCWSTR(wide.as_ptr()))
                    .or_else(|_| enumerator.GetDefaultAudioEndpoint(flow, eConsole))
                    .ok()?
            } else {
                enumerator.GetDefaultAudioEndpoint(flow, eConsole).ok()?
            };
            let id_pwstr = dev.GetId().ok()?;
            let device_id = id_pwstr.to_string().unwrap_or_default();
            CoTaskMemFree(Some(id_pwstr.0 as *const _));

            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).ok()?;
            let mix_ptr = client.GetMixFormat().ok()?;
            let fmt = parse_wave_format(mix_ptr);

            // 100ms shared buffer (in 100ns units).
            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                1_000_000,
                0,
                mix_ptr,
                None,
            );
            CoTaskMemFree(Some(mix_ptr as *const _));
            init_res.ok()?;

            let capture: IAudioCaptureClient = client.GetService().ok()?;
            client.Start().ok()?;

            let fmt = fmt?;
            Some(Self {
                _client: client,
                capture,
                resampler: LinearResampler::new(fmt.rate, TARGET_RATE),
                fmt,
                kind,
                follow_default,
                gain,
                device_id,
                last_dev_check: Instant::now(),
                scratch: Vec::with_capacity(4096),
            })
        }
    }

    /// Drains all ready WASAPI packets into `out` as 48kHz stereo f32 samples.
    /// Returns `false` if the device was invalidated or the default endpoint switched.
    fn drain_into(&mut self, out: &mut VecDeque<f32>) -> bool {
        if self.follow_default && self.last_dev_check.elapsed() >= Duration::from_secs(2) {
            self.last_dev_check = Instant::now();
            if default_device_id(self.kind).as_deref() != Some(self.device_id.as_str()) {
                return false;
            }
        }

        unsafe {
            loop {
                let pkt_frames = match self.capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(_) => return false,
                };
                if pkt_frames == 0 {
                    return true;
                }

                let mut data_ptr = null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                if self
                    .capture
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    .is_err()
                {
                    return false;
                }

                let frames = num_frames as usize;
                let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                self.scratch.clear();
                if silent || data_ptr.is_null() {
                    self.scratch.resize(frames * CHANNELS, 0.0);
                } else {
                    let byte_len = frames * self.fmt.channels * (self.fmt.bits as usize / 8);
                    let raw = std::slice::from_raw_parts(data_ptr, byte_len);
                    decode_to_stereo_f32(raw, self.fmt, &mut self.scratch);
                    if (self.gain - 1.0).abs() > 0.01 {
                        for s in &mut self.scratch {
                            *s = (*s * self.gain).clamp(-1.0, 1.0);
                        }
                    }
                }

                let _ = self.capture.ReleaseBuffer(num_frames);

                if self.fmt.rate == TARGET_RATE {
                    out.extend(self.scratch.iter().copied());
                } else {
                    self.resampler.process(&self.scratch, out);
                }
            }
        }
    }
}

fn default_device_id(kind: CaptureKind) -> Option<String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let flow = match kind {
            CaptureKind::Loopback => eRender,
            CaptureKind::Microphone => eCapture,
        };
        let dev = enumerator.GetDefaultAudioEndpoint(flow, eConsole).ok()?;
        let id_pwstr = dev.GetId().ok()?;
        let id = id_pwstr.to_string().ok();
        CoTaskMemFree(Some(id_pwstr.0 as *const _));
        id
    }
}

unsafe fn parse_wave_format(ptr: *const WAVEFORMATEX) -> Option<SampleFmt> {
    let wf = &*ptr;
    let is_float = match wf.wFormatTag {
        WAVE_FORMAT_IEEE_FLOAT => true,
        WAVE_FORMAT_PCM => false,
        WAVE_FORMAT_EXTENSIBLE => {
            let ext = &*(ptr as *const WAVEFORMATEXTENSIBLE);
            match ext.SubFormat.data1 {
                SUBTYPE_IEEE_FLOAT_DATA1 => true,
                SUBTYPE_PCM_DATA1 => false,
                _ => return None,
            }
        }
        _ => return None,
    };
    if wf.nChannels == 0 || wf.nSamplesPerSec == 0 {
        return None;
    }
    Some(SampleFmt {
        rate: wf.nSamplesPerSec,
        channels: wf.nChannels as usize,
        bits: wf.wBitsPerSample,
        is_float,
    })
}

fn decode_to_stereo_f32(raw: &[u8], fmt: SampleFmt, out: &mut Vec<f32>) {
    let bps = (fmt.bits / 8) as usize;
    if bps == 0 || fmt.channels == 0 {
        return;
    }
    let frame_bytes = fmt.channels * bps;
    let frames = raw.len() / frame_bytes;
    out.reserve(frames * CHANNELS);

    let read_sample = |off: usize| -> f32 {
        match (fmt.is_float, fmt.bits) {
            (true, 32) => {
                let v = f32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
                if v.is_finite() { v } else { 0.0 }
            }
            (false, 16) => i16::from_le_bytes(raw[off..off + 2].try_into().unwrap()) as f32 / 32768.0,
            (false, 24) => {
                let b0 = raw[off] as i32;
                let b1 = (raw[off + 1] as i32) << 8;
                let b2 = (raw[off + 2] as i8 as i32) << 16;
                (b0 | b1 | b2) as f32 / 8_388_608.0
            }
            (false, 32) => {
                i32::from_le_bytes(raw[off..off + 4].try_into().unwrap()) as f32 / 2_147_483_648.0
            }
            _ => 0.0,
        }
    };

    for f in 0..frames {
        let base = f * frame_bytes;
        let l = read_sample(base);
        let r = if fmt.channels > 1 {
            read_sample(base + bps)
        } else {
            l
        };
        out.push(l);
        out.push(r);
    }
}

/// Stateful stereo linear resampler that preserves phase and last frame across packet edges.
struct LinearResampler {
    step: f64,
    phase: f64,
    prev: [f32; 2],
    has_prev: bool,
}

impl LinearResampler {
    fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            step: src_rate as f64 / dst_rate as f64,
            phase: 0.0,
            prev: [0.0, 0.0],
            has_prev: false,
        }
    }

    fn process(&mut self, src: &[f32], out: &mut VecDeque<f32>) {
        let frames = src.len() / CHANNELS;
        if frames == 0 {
            return;
        }
        if !self.has_prev {
            self.prev = [src[0], src[1]];
            self.has_prev = true;
        }
        // Index -1 maps to `self.prev`, indices 0..frames map to `src`.
        while self.phase < frames as f64 {
            let idx = self.phase.floor() as isize;
            let frac = (self.phase - idx as f64) as f32;
            let s0 = if idx < 0 {
                self.prev
            } else {
                let i = (idx as usize).min(frames - 1) * 2;
                [src[i], src[i + 1]]
            };
            let s1 = if idx + 1 < 0 {
                self.prev
            } else {
                let i = ((idx + 1) as usize).min(frames - 1) * 2;
                [src[i], src[i + 1]]
            };
            out.push_back(s0[0] + (s1[0] - s0[0]) * frac);
            out.push_back(s0[1] + (s1[1] - s0[1]) * frac);
            self.phase += self.step;
        }
        self.phase -= frames as f64;
        self.prev = [src[(frames - 1) * 2], src[(frames - 1) * 2 + 1]];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_mono_i16_duplicates_to_stereo_f32() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&(16384i16).to_le_bytes());
        raw.extend_from_slice(&(-16384i16).to_le_bytes());
        let fmt = SampleFmt {
            rate: 48_000,
            channels: 1,
            bits: 16,
            is_float: false,
        };
        let mut out = Vec::new();
        decode_to_stereo_f32(&raw, fmt, &mut out);
        assert_eq!(out, vec![0.5, 0.5, -0.5, -0.5]);
    }

    #[test]
    fn decode_f32_sanitizes_nan_and_inf() {
        let mut raw = Vec::new();
        for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.25f32] {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        let fmt = SampleFmt {
            rate: 48_000,
            channels: 2,
            bits: 32,
            is_float: true,
        };
        let mut out = Vec::new();
        decode_to_stereo_f32(&raw, fmt, &mut out);
        assert_eq!(out, vec![0.0, 0.0, 0.0, 0.25]);
    }

    #[test]
    fn stateful_resampler_44100_to_48000_continuous_across_packets() {
        let mut rs = LinearResampler::new(44_100, 48_000);
        let mut out = VecDeque::new();
        // Feed 10 packets of 441 frames (total 100ms @ 44.1kHz -> 4800 stereo frames @ 48kHz).
        let pkt: Vec<f32> = vec![0.25, -0.25].repeat(441);
        for _ in 0..10 {
            rs.process(&pkt, &mut out);
        }
        let frames = out.len() / 2;
        assert!((4798..=4802).contains(&frames), "unexpected frame count {frames}");
        assert!((out[0] - 0.25).abs() < 1e-5);
        assert!((out[1] + 0.25).abs() < 1e-5);
    }

    #[test]
    fn audio_ring_fills_silence_and_slices_exact_window() {
        let t0 = Instant::now();
        let mut ring = AudioRingBuffer::new(30);
        // Push 10ms chunk at t0 + 100ms, leaving 0..100ms and 110..200ms as WASAPI silence.
        let chunk = vec![0.5_f32; 480 * 2];
        ring.push_chunk(t0 + Duration::from_millis(100), chunk, t0 + Duration::from_millis(110));

        let sliced = ring.slice_window(t0, t0 + Duration::from_millis(200));
        // 200ms @ 48kHz stereo = 9600 frames = 19200 f32 samples.
        assert_eq!(sliced.len(), 9600 * 2);
        // Leading silence at frame 0
        assert_eq!(sliced[0], 0.0);
        // Signal inside [100ms..110ms] at frame 4800
        assert!((sliced[4800 * 2] - 0.5).abs() < 1e-6);
        // Trailing silence at frame 6000
        assert_eq!(sliced[6000 * 2], 0.0);
    }
}
