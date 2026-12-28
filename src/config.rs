//! Persistent user settings (`%APPDATA%\monocap\config.json`) and Win32 hotkey model.

use std::env;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_OEM_6, VK_SNAPSHOT,
};

use crate::i18n::Lang;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub vk: u32,
}

impl HotkeySpec {
    pub const DISABLED: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
        win: false,
        vk: 0,
    };

    pub fn is_enabled(&self) -> bool {
        self.vk != 0
    }

    pub fn win32_mods(&self) -> u32 {
        let mut m = MOD_NOREPEAT;
        if self.ctrl {
            m |= MOD_CONTROL;
        }
        if self.alt {
            m |= MOD_ALT;
        }
        if self.shift {
            m |= MOD_SHIFT;
        }
        if self.win {
            m |= MOD_WIN;
        }
        m
    }

    pub fn label(&self) -> String {
        if !self.is_enabled() {
            return "Выкл".into();
        }
        let mut parts: Vec<&str> = Vec::new();
        if self.win {
            parts.push("Win");
        }
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        let key = vk_name(self.vk);
        if parts.is_empty() {
            key
        } else {
            format!("{}+{}", parts.join("+"), key)
        }
    }
}

pub fn vk_name(vk: u32) -> String {
    match vk {
        0 => "Выкл".into(),
        0x09 => "Tab".into(),
        0x13 => "Pause".into(),
        0x14 => "CapsLock".into(),
        0x20 => "Space".into(),
        0x21 => "PgUp".into(),
        0x22 => "PgDn".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x2C => "PrintScreen".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x6A => "Num*".into(),
        0x6B => "Num+".into(),
        0x6D => "Num-".into(),
        0x6E => "Num.".into(),
        0x6F => "Num/".into(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x91 => "ScrollLock".into(),
        0xBA => ";".into(),
        0xBB => "=".into(),
        0xBC => ",".into(),
        0xBD => "-".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xC0 => "`".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xDD => "]".into(),
        0xDE => "'".into(),
        _ => format!("0x{vk:02X}"),
    }
}

pub const DISPLAY_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
fn parse_tag_version(s: &str) -> (u32, u32, u32, String) {
    let clean = s.trim().trim_start_matches(['v', 'V']);
    let main = clean.split('-').next().unwrap_or(clean);
    let mut parts = main.split('.');
    let major = parts.next().and_then(|p| p.parse::<u32>().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|p| p.parse::<u32>().ok()).unwrap_or(0);
    let patch_raw = parts.next().unwrap_or("0");
    let digit_len = patch_raw
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    let patch = patch_raw[..digit_len].parse::<u32>().unwrap_or(0);
    let suffix = patch_raw[digit_len..].to_ascii_lowercase();
    (major, minor, patch, suffix)
}

#[cfg(test)]
pub fn is_release_newer(latest_tag: &str, current: &str) -> bool {
    parse_tag_version(latest_tag) > parse_tag_version(current)
}

fn default_chime_volume() -> f32 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub lang: Lang,
    pub replay_enabled: bool,
    #[serde(default = "default_true")]
    pub replay_eco_fullscreen_only: bool,
    pub buffer_secs: u32,
    pub cqp: u8,
    pub fps: u32,
    pub display_name: String,
    pub record_mic: bool,
    #[serde(default)]
    pub audio_out_id: String,
    #[serde(default)]
    pub audio_mic_id: String,
    #[serde(default = "default_mic_gain")]
    pub mic_gain_pct: u16,
    #[serde(default)]
    pub stretch_16_9: bool,
    #[serde(default)]
    pub privacy_target_exe: String,
    pub clips_dir: String,
    pub save_png: bool,
    pub screenshots_dir: String,
    #[serde(default)]
    pub debug_screenshots: bool,
    pub notifications: bool,
    #[serde(default = "default_true")]
    pub save_sound: bool,
    #[serde(default = "default_chime_volume")]
    pub save_chime_volume: f32,
    #[serde(default = "default_true")]
    pub check_updates: bool,
    #[serde(default)]
    pub skipped_update_tag: String,
    pub hk_replay: HotkeySpec,
    pub hk_region: HotkeySpec,
    pub hk_monitor: HotkeySpec,
    pub hk_window: HotkeySpec,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            lang: Lang::default(),
            replay_enabled: true,
            replay_eco_fullscreen_only: true,
            buffer_secs: 90,
            cqp: 18,
            fps: 60,
            display_name: String::new(),
            record_mic: true,
            audio_out_id: String::new(),
            audio_mic_id: String::new(),
            mic_gain_pct: 100,
            stretch_16_9: false,
            privacy_target_exe: String::new(),
            clips_dir: default_clips_dir().to_string_lossy().into_owned(),
            save_png: true,
            screenshots_dir: default_screenshots_dir().to_string_lossy().into_owned(),
            debug_screenshots: false,
            notifications: true,
            save_sound: true,
            save_chime_volume: 1.0,
            check_updates: true,
            skipped_update_tag: String::new(),
            hk_replay: HotkeySpec {
                ctrl: true,
                alt: false,
                shift: false,
                win: false,
                vk: VK_OEM_6 as u32,
            },
            hk_region: HotkeySpec {
                ctrl: false,
                alt: false,
                shift: true,
                win: true,
                vk: b'S' as u32,
            },
            hk_monitor: HotkeySpec {
                ctrl: false,
                alt: false,
                shift: false,
                win: false,
                vk: VK_SNAPSHOT as u32,
            },
            hk_window: HotkeySpec {
                ctrl: false,
                alt: true,
                shift: false,
                win: false,
                vk: VK_SNAPSHOT as u32,
            },
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        env::var_os("APPDATA")
            .map(|p| PathBuf::from(p).join("monocap").join("config.json"))
            .unwrap_or_else(|| PathBuf::from("monocap_config.json"))
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut cfg: Self =
            serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_default();
        cfg.sanitize();
        cfg
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::config_path();
        let json = serde_json::to_string_pretty(self).map_err(|e| format!("serialize: {e}"))?;
        mono_core::win::atomic_write(&path, json.as_bytes())
            .map_err(|e| format!("write config: {e}"))
    }

    pub fn sanitize(&mut self) {
        self.buffer_secs = self.buffer_secs.clamp(10, 300);
        self.cqp = self.cqp.clamp(12, 32);
        self.fps = if self.fps <= 30 { 30 } else { 60 };
        self.mic_gain_pct = self.mic_gain_pct.clamp(25, 300);
        if !self.save_chime_volume.is_finite() {
            self.save_chime_volume = 1.0;
        }
        self.save_chime_volume = self.save_chime_volume.clamp(0.0, 1.0);
        if self.clips_dir.trim().is_empty() {
            self.clips_dir = default_clips_dir().to_string_lossy().into_owned();
        }
        if self.screenshots_dir.trim().is_empty() {
            self.screenshots_dir = default_screenshots_dir().to_string_lossy().into_owned();
        }
    }

    pub fn replay_pipeline_differs(&self, other: &Self) -> bool {
        self.replay_eco_fullscreen_only != other.replay_eco_fullscreen_only
            || self.buffer_secs != other.buffer_secs
            || self.cqp != other.cqp
            || self.fps != other.fps
            || self.display_name != other.display_name
            || self.record_mic != other.record_mic
            || self.audio_out_id != other.audio_out_id
            || self.audio_mic_id != other.audio_mic_id
            || self.mic_gain_pct != other.mic_gain_pct
            || self.stretch_16_9 != other.stretch_16_9
            || self.privacy_target_exe != other.privacy_target_exe
    }

    pub fn hotkeys_differ(&self, other: &Self) -> bool {
        self.hk_replay != other.hk_replay
            || self.hk_region != other.hk_region
            || self.hk_monitor != other.hk_monitor
            || self.hk_window != other.hk_window
    }

    pub fn reset_hotkeys(&mut self) {
        let def = Self::default();
        self.hk_replay = def.hk_replay;
        self.hk_region = def.hk_region;
        self.hk_monitor = def.hk_monitor;
        self.hk_window = def.hk_window;
    }

    pub fn clips_path(&self) -> PathBuf {
        PathBuf::from(&self.clips_dir)
    }

    pub fn screenshots_path(&self) -> PathBuf {
        PathBuf::from(&self.screenshots_dir)
    }
}

fn default_true() -> bool {
    true
}

fn default_mic_gain() -> u16 {
    100
}

pub fn default_clips_dir() -> PathBuf {
    env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Videos").join("Clips"))
        .unwrap_or_else(|| PathBuf::from("Clips"))
}

pub fn default_screenshots_dir() -> PathBuf {
    env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Pictures").join("Screenshots"))
        .unwrap_or_else(|| PathBuf::from("Screenshots"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_and_sanitize() {
        let mut cfg = AppConfig::default();
        cfg.buffer_secs = 9999;
        cfg.cqp = 5;
        cfg.fps = 45;
        cfg.sanitize();
        assert_eq!(cfg.buffer_secs, 300);
        assert_eq!(cfg.cqp, 12);
        assert_eq!(cfg.fps, 60);

        let s = serde_json::to_string(&cfg).unwrap();
        let parsed: AppConfig = serde_json::from_str(&s).unwrap();
        assert_eq!(cfg, parsed);
        assert_eq!(cfg.hk_replay.label(), "Ctrl+]");
        assert_eq!(cfg.hk_region.label(), "Win+Shift+S");
        assert!(!cfg.debug_screenshots);
        assert_eq!(cfg.hk_region.win32_mods(), MOD_WIN | MOD_SHIFT | MOD_NOREPEAT);
        assert_eq!(cfg.hk_window.win32_mods(), MOD_ALT | MOD_NOREPEAT);
        assert!(!HotkeySpec::DISABLED.is_enabled());
        assert_eq!(HotkeySpec::DISABLED.label(), "Выкл");
        assert_eq!(vk_name(0x60), "Num0");
        assert_eq!(vk_name(0x7C), "F13");
        assert!(cfg.check_updates);
    }

    #[test]
    fn release_version_suffix_comparison() {
        assert!(!is_release_newer("v0.4.0", "0.4.0c"));
        assert!(!is_release_newer("v0.4.0a", "0.4.0c"));
        assert!(!is_release_newer("v0.4.0b", "0.4.0c"));
        assert!(!is_release_newer("v0.4.0c", "0.4.0c"));
        assert!(is_release_newer("v0.4.0d", "0.4.0c"));
        assert!(is_release_newer("v0.4.1", "0.4.0c"));
    }
}
