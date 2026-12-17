//! DXGI display & GPU adapter discovery + native Windows folder picker.
//! Enables zero-copy capture on the monitor's own GPU and automatic encoder selection
//! across NVIDIA, AMD, Intel, and software fallback on any Windows 10/11 PC.

use std::path::PathBuf;

use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_INTEL: u32 = 0x8086;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEncoder {
    NvencHevc,
    AmfHevc,
    QsvHevc,
    X264,
}

impl VideoEncoder {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::NvencHevc => "HEVC NVENC",
            Self::AmfHevc => "HEVC AMF",
            Self::QsvHevc => "HEVC QSV",
            Self::X264 => "H.264 CPU",
        }
    }

    pub fn vendor_id(self) -> Option<u32> {
        match self {
            Self::NvencHevc => Some(VENDOR_NVIDIA),
            Self::AmfHevc => Some(VENDOR_AMD),
            Self::QsvHevc => Some(VENDOR_INTEL),
            Self::X264 => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DisplayTarget {
    pub device_name: String,
    pub adapter_idx: u32,
    pub output_idx: u32,
    pub vendor_id: u32,
    pub gpu_name: String,
    pub width: i32,
    pub height: i32,
    pub is_primary: bool,
}

impl DisplayTarget {
    pub fn label(&self, index: usize, lang: crate::i18n::Lang) -> String {
        let short_gpu = shorten_gpu_name(&self.gpu_name);
        let prim = if self.is_primary {
            lang.pick(" [Осн.]", " [Main]")
        } else {
            ""
        };
        format!(
            "{} {} · {}×{} ({}){}",
            lang.pick("Монитор", "Monitor"),
            index + 1,
            self.width,
            self.height,
            short_gpu,
            prim
        )
    }
}

pub struct HardwareInfo {
    pub displays: Vec<DisplayTarget>,
    pub encoder: VideoEncoder,
}

pub fn probe_hardware() -> HardwareInfo {
    let mut displays = Vec::new();
    let mut has_nv = false;
    let mut has_amd = false;
    let mut has_intel = false;

    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut adapter_idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                if let Ok(desc) = adapter.GetDesc1() {
                    let is_sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                    if !is_sw {
                        match desc.VendorId {
                            VENDOR_NVIDIA => has_nv = true,
                            VENDOR_AMD => has_amd = true,
                            VENDOR_INTEL => has_intel = true,
                            _ => {}
                        }

                        let gpu_name = utf16_z(&desc.Description);
                        let mut output_idx = 0u32;
                        while let Ok(output) = adapter.EnumOutputs(output_idx) {
                            if let Ok(od) = output.GetDesc() {
                                if od.AttachedToDesktop.as_bool() {
                                    let r = od.DesktopCoordinates;
                                    let w = (r.right - r.left).abs();
                                    let h = (r.bottom - r.top).abs();
                                    if w > 0 && h > 0 {
                                        displays.push(DisplayTarget {
                                            device_name: utf16_z(&od.DeviceName),
                                            adapter_idx,
                                            output_idx,
                                            vendor_id: desc.VendorId,
                                            gpu_name: gpu_name.clone(),
                                            width: w,
                                            height: h,
                                            is_primary: r.left == 0 && r.top == 0,
                                        });
                                    }
                                }
                            }
                            output_idx += 1;
                        }
                    }
                }
                adapter_idx += 1;
            }
        }
    }

    // Put primary display first so default index 0 is always the user's main monitor.
    displays.sort_by_key(|d| (!d.is_primary, d.adapter_idx, d.output_idx));

    let encoder = if has_nv {
        VideoEncoder::NvencHevc
    } else if has_amd {
        VideoEncoder::AmfHevc
    } else if has_intel {
        VideoEncoder::QsvHevc
    } else {
        VideoEncoder::X264
    };

    HardwareInfo { displays, encoder }
}

pub fn resolve_display<'a>(
    displays: &'a [DisplayTarget],
    preferred_name: &str,
) -> Option<&'a DisplayTarget> {
    if !preferred_name.is_empty() {
        if let Some(d) = displays.iter().find(|d| d.device_name == preferred_name) {
            return Some(d);
        }
    }
    displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())
}

/// Opens the native Windows folder picker dialog (blocks calling thread; invoke from a worker thread).
pub fn pick_folder_dialog() -> Option<PathBuf> {
    unsafe {
        let co_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let result = (|| -> Option<PathBuf> {
            let dlg: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).ok()?;
            let opts = dlg.GetOptions().ok()?;
            dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
                .ok()?;
            dlg.Show(None).ok()?;
            let item = dlg.GetResult().ok()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let s = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            s.map(PathBuf::from)
        })();
        if co_ok {
            CoUninitialize();
        }
        result
    }
}

fn utf16_z(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn shorten_gpu_name(name: &str) -> String {
    let s = name
        .replace("NVIDIA GeForce ", "")
        .replace(" Laptop GPU", "")
        .replace("Intel(R) ", "Intel ")
        .replace("AMD Radeon(TM) ", "AMD ")
        .replace("AMD Radeon ", "AMD ");
    s.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_probe_detects_active_displays_and_encoder() {
        let hw = probe_hardware();
        assert!(!hw.displays.is_empty(), "expected at least one DXGI display");
        assert!(hw.displays.iter().any(|d| d.is_primary));
        assert_eq!(shorten_gpu_name("NVIDIA GeForce RTX 3050 6GB Laptop GPU"), "RTX 3050 6GB");
    }
}
