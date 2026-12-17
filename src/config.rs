//! Persistent user settings (`%APPDATA%\monocap\config.json`) and Win32 hotkey model.

use std::env;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_OEM_6, VK_SNAPSHOT,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub vk: u32,
}

impl HotkeySpec {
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
        0x2C => "PrintScreen".into(),
        0xDD => "]".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xBA => ";".into(),
        0xDE => "'".into(),
        0xBC => ",".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xBD => "-".into(),
        0xBB => "=".into(),
        0xC0 => "`".into(),
        0x20 => "Space".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x21 => "PgUp".into(),
        0x22 => "PgDn".into(),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        0x70..=0x7B => format!("F{}", vk - 0x6F),
        _ => format!("0x{vk:02X}"),
    }
}

pub fn egui_key_to_vk(key: egui::Key) -> Option<u32> {
    use egui::Key;
    Some(match key {
        Key::A => b'A' as u32,
        Key::B => b'B' as u32,
        Key::C => b'C' as u32,
        Key::D => b'D' as u32,
        Key::E => b'E' as u32,
        Key::F => b'F' as u32,
        Key::G => b'G' as u32,
        Key::H => b'H' as u32,
        Key::I => b'I' as u32,
        Key::J => b'J' as u32,
        Key::K => b'K' as u32,
        Key::L => b'L' as u32,
        Key::M => b'M' as u32,
        Key::N => b'N' as u32,
        Key::O => b'O' as u32,
        Key::P => b'P' as u32,
        Key::Q => b'Q' as u32,
        Key::R => b'R' as u32,
        Key::S => b'S' as u32,
        Key::T => b'T' as u32,
        Key::U => b'U' as u32,
        Key::V => b'V' as u32,
        Key::W => b'W' as u32,
        Key::X => b'X' as u32,
        Key::Y => b'Y' as u32,
        Key::Z => b'Z' as u32,
        Key::Num0 => b'0' as u32,
        Key::Num1 => b'1' as u32,
        Key::Num2 => b'2' as u32,
        Key::Num3 => b'3' as u32,
        Key::Num4 => b'4' as u32,
        Key::Num5 => b'5' as u32,
        Key::Num6 => b'6' as u32,
        Key::Num7 => b'7' as u32,
        Key::Num8 => b'8' as u32,
        Key::Num9 => b'9' as u32,
        Key::F1 => 0x70,
        Key::F2 => 0x71,
        Key::F3 => 0x72,
        Key::F4 => 0x73,
        Key::F5 => 0x74,
        Key::F6 => 0x75,
        Key::F7 => 0x76,
        Key::F8 => 0x77,
        Key::F9 => 0x78,
        Key::F10 => 0x79,
        Key::F11 => 0x7A,
        Key::F12 => 0x7B,
        Key::OpenBracket => 0xDB,
        Key::CloseBracket => 0xDD,
        Key::Backslash => 0xDC,
        Key::Semicolon => 0xBA,
        Key::Quote => 0xDE,
        Key::Comma => 0xBC,
        Key::Period => 0xBE,
        Key::Slash => 0xBF,
        Key::Minus => 0xBD,
        Key::Equals => 0xBB,
        Key::Backtick => 0xC0,
        Key::Space => 0x20,
        Key::Insert => 0x2D,
        Key::Delete => 0x2E,
        Key::Home => 0x24,
        Key::End => 0x23,
        Key::PageUp => 0x21,
        Key::PageDown => 0x22,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub replay_enabled: bool,
    pub buffer_secs: u32,
    pub cqp: u8,
    pub fps: u32,
    pub display_name: String,
    pub record_mic: bool,
    pub clips_dir: String,
    pub save_png: bool,
    pub screenshots_dir: String,
    pub notifications: bool,
    pub hk_replay: HotkeySpec,
    pub hk_region: HotkeySpec,
    pub hk_monitor: HotkeySpec,
    pub hk_window: HotkeySpec,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            replay_enabled: true,
            buffer_secs: 90,
            cqp: 18,
            fps: 60,
            display_name: String::new(),
            record_mic: true,
            clips_dir: default_clips_dir().to_string_lossy().into_owned(),
            save_png: true,
            screenshots_dir: default_screenshots_dir().to_string_lossy().into_owned(),
            notifications: true,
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
        let mut cfg: Self = serde_json::from_str(&raw).unwrap_or_default();
        cfg.sanitize();
        cfg
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| format!("serialize: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json).map_err(|e| format!("write config: {e}"))?;
        fs::rename(&tmp, &path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("rename config: {e}")
        })
    }

    pub fn sanitize(&mut self) {
        self.buffer_secs = self.buffer_secs.clamp(10, 300);
        self.cqp = self.cqp.clamp(12, 32);
        self.fps = if self.fps <= 30 { 30 } else { 60 };
        if self.clips_dir.trim().is_empty() {
            self.clips_dir = default_clips_dir().to_string_lossy().into_owned();
        }
        if self.screenshots_dir.trim().is_empty() {
            self.screenshots_dir = default_screenshots_dir().to_string_lossy().into_owned();
        }
    }

    pub fn replay_pipeline_differs(&self, other: &Self) -> bool {
        self.buffer_secs != other.buffer_secs
            || self.cqp != other.cqp
            || self.fps != other.fps
            || self.display_name != other.display_name
            || self.record_mic != other.record_mic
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
    }
}
