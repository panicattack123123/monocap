# monocap

Minimalist Windows utility in Rust combining NVENC/AMF/QSV instant replay (`OBS`-style RAM ring buffer) and `ShareX`-style screenshots in one tray app.

## Features

- **Zero-SSD-Wear Instant Replay (`Ctrl+]`)**: Hardware-accelerated `ddagrab` capture into an in-memory rolling fragmented-MP4 buffer (`30 / 60 / 90 / 120s`, `Arc<Vec<u8>>` zero-copy snapshot, `+faststart` MP4 remux on save).
- **Auto GPU & Multi-Monitor Detection**: DXGI enumerates active monitors and selects `hevc_nvenc` (zero-copy on the monitor's NVIDIA GPU), `hevc_amf`, `hevc_qsv`, or `libx264` fallback.
- **Survives Alt+Tab / Win+L / UAC**: Multi-segment buffer preserves compatible fragments across DXGI restarts and concatenates them cleanly on save.
- **3-Track WASAPI Audio**: Hardware-clocked Desktop loopback + Mic (`All`, `Games`, `Mic` AAC tracks, or 1-track `Games` when mic is disabled).
- **Screenshots**: Frozen interactive region overlay (`Win+Shift+S`), active monitor (`PrintScreen`), active window (`Alt+PrintScreen`) — copies `CF_DIB` to clipboard and optionally saves PNGs.
- **Monochrome Glass Tray UI**: Compact `mono-core` / `egui` window with live hotkeys, native folder picker, session history, single-instance guard, and `--minimized` autostart.

## Requirements

- Windows 10 / 11
- `ffmpeg.exe` for instant replays (resolved from next to `monocap.exe`, `%APPDATA%\monocap\ffmpeg.exe`, `PATH`, ShareX, or Jellyfin — or downloaded in 1 click directly from the app UI). Screenshots work without `ffmpeg`.

## Build from Source

```powershell
cargo build --release
```

Output binary: `target/release/monocap.exe`. Settings are stored in `%APPDATA%\monocap\config.json`.

## mono suite

- **[monobar](https://github.com/panicattack123123/monobar)** — Clipboard manager, notes, calculator & timers
- **[monomix](https://github.com/panicattack123123/monomix)** — Per-app WASAPI audio mixer & auto-ducking
- **[monotrack](https://github.com/panicattack123123/monotrack)** — Minimalist PC screen-time tracker
- **[monoled](https://github.com/panicattack123123/monoled)** — Bluetooth LE LED strip controller with Ambilight & Music Sync
- **[monovpn](https://github.com/panicattack123123/monovpn)** — Minimalist sing-box VPN client (VLESS/Reality, TUN & System Proxy)
- **[monocap](https://github.com/panicattack123123/monocap)** — Instant replay buffer & screenshots
