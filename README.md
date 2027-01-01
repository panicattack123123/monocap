# mono.cap (`monocap`) — RAM Instant Replay, Screenshots & 1-Click Discord Compression

Free, open-source, minimalist Windows 11 utility written in **Rust** unifying hardware-accelerated instant replay (`OBS`/`ShadowPlay`-style zero-SSD-wear RAM ring buffer), `ShareX`-style annotated screenshots, inline session gallery previews, and **1-click `monopress` handoff** to crush clips under Discord's 10 MB limit without Nitro.

[![Download](https://img.shields.io/badge/Download-Latest_.exe-FAFAFA?style=flat-square&labelColor=09090B)](https://github.com/panicattack123123/monocap/releases/latest)
[![monopress](https://img.shields.io/badge/Compress_with-monopress-18181B?style=flat-square&labelColor=09090B)](https://github.com/panicattack123123/monopress/releases/latest)
[![monohub](https://img.shields.io/badge/Install_via-monohub-18181B?style=flat-square&labelColor=09090B)](https://github.com/panicattack123123/monohub/releases/latest)
[![Website](https://img.shields.io/badge/Website-mono_suite-18181B?style=flat-square&labelColor=09090B)](https://panicattack123123.github.io/mono/)
[![License](https://img.shields.io/badge/License-MIT-18181B?style=flat-square&labelColor=09090B)](LICENSE)

![monocap screenshot](assets/screenshot.png)

## Features

- **Inline Clip Previews & 1-Click MonoPress Handoff (`v0.5.0`)**: Preview saved replays and screenshots directly inside `monocap`'s session history and click **Compress** (`Сжать`) to send any clip straight into **[monopress](https://github.com/panicattack123123/monopress)** for Discord `10 MB` / Telegram `50 MB` GPU compression and clipboard `Ctrl+V`.
- **Zero-SSD-Wear Instant Replay (`Ctrl+]`)**: Hardware-accelerated `ddagrab` capture into an in-memory rolling fragmented-MP4 buffer (`30 / 60 / 90 / 120s`, `CQP 16 / 18 / 20 / 23`, `30 / 60 fps` CFR, `Arc<Vec<u8>>` zero-copy snapshot, `+faststart` MP4 remux on save, optional soft confirmation chime).
- **Auto GPU & Multi-Monitor Detection**: DXGI enumerates active monitors and automatically selects `hevc_nvenc` (zero-copy on the monitor's NVIDIA GPU), `hevc_amf`, `hevc_qsv`, or `libx264` fallback. Optional `4:3 -> 16:9` stretch for Discord/Telegram.
- **Survives Alt+Tab / Win+L / UAC & Privacy Auto-Pause**: Multi-segment RAM buffer preserves compatible fragments across DXGI restarts and concatenates them cleanly on save. Optional `privacy_target_exe` auto-pauses buffering when you Alt+Tab out of your game.
- **3-Track WASAPI Audio**: Hardware-clocked Desktop loopback + Microphone (`All`, `Games`, `Mic` AAC tracks, or 1-track `Games`), per-device WASAPI picker, stateful `44.1 -> 48 kHz` resampler, and mic gain (`50% / 100% / 150% / 200%`).
- **Annotated Screenshots**: DXGI Desktop Duplication (no black frames in fullscreen games) with GDI fallback — frozen interactive region overlay (`Win+Shift+S`) with pure-Rust anti-aliased **Arrow**, **Ellipse**, **Freehand**, and **Blur/Pixelate** tools (`1–5`, `Ctrl+Z`), active monitor (`PrintScreen`), active window (`Alt+PrintScreen`), clipboard `CF_DIB` copy, optional PNG save, and 1-click re-copy from session history.
- **Native Windows UX**: Borderless Monochrome Glass UI (`eframe`/`egui` + DWM styling), bilingual English/Russian UI, live-rebindable & disableable global hotkeys (including Numpad & `F13–F24`), one-click `ffmpeg.exe` downloader, silent GitHub Releases update checker, single-instance guard, `--minimized` launch flag, and Windows autostart toggle.

## Download

Grab the portable single-file executable for Windows 10/11 from [Releases](https://github.com/panicattack123123/monocap/releases/latest).

> **Note:** Instant replays require `ffmpeg.exe` — `monocap` automatically finds it next to `monocap.exe`, in `%APPDATA%\monocap\ffmpeg.exe`, `PATH`, ShareX, or Jellyfin, or downloads it in 1 click directly from the app UI. Screenshots work without `ffmpeg`.

## Build from Source

Requires Rust (`x86_64-pc-windows-gnu` recommended so `windres` embeds the Windows icon and `VERSIONINFO` resource via `build.rs`; if `windres` is absent, the build still succeeds without embedded resources).

```powershell
cargo build --release
```

The compiled binary will be at `target/release/monocap.exe`.

## Data Storage & Privacy

100% local with zero telemetry. Configuration and optional managed `ffmpeg.exe` are stored under:

- `%APPDATA%\monocap\config.json`
- `%APPDATA%\monocap\ffmpeg.exe`

## mono suite

Part of a minimalist monochrome Windows utility suite:

- **[monobar](https://github.com/panicattack123123/monobar)** — Quick-bar for clipboard history, inline calculator, notes, and timers
- **[monomix](https://github.com/panicattack123123/monomix)** — Per-app audio mixer, `Alt+Wheel` volume control, native OSD, and voice ducking
- **[monotrack](https://github.com/panicattack123123/monotrack)** — Screen-time & activity tracker with smart media AFK bypass
- **[monoled](https://github.com/panicattack123123/monoled)** — Bluetooth LE LED strip controller with Ambilight & WASAPI Music Sync
- **[monovpn](https://github.com/panicattack123123/monovpn)** — Minimalist sing-box VPN client (VLESS/Reality, TUN & System Proxy)
- **[monocap](https://github.com/panicattack123123/monocap)** — Instant replay buffer (RAM, 0 SSD wear) & annotated screenshots
- **[monopress](https://github.com/panicattack123123/monopress)** — Native GPU/CPU video compressor for Discord 10 MB & Telegram limits
- **[monodrop](https://github.com/panicattack123123/monodrop)** — Local LAN phone ↔ PC drop feed via QR
- **[monohub](https://github.com/panicattack123123/monohub)** — Unified launcher, SHA-256 updater & single tray icon consolidator

## License

[MIT](LICENSE)

---

<sub>Made with love & Antigravity.</sub>
