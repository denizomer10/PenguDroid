//! Cross-platform GPU policy and optimization primitives shared by PenguDroid's graphics
//! infrastructure. Ported from DivaX Native's Vulkan/frontend layer:
//!
//! * [`fast`] — multiply-and-rotate hash maps for hot handle-keyed tables.
//! * [`heap`] — 64 MiB device-memory block suballocation logic.
//! * vendor classification and adaptive texture budgets.
//! * present-mode and zero-copy policy helpers (`PENGUDROID_MAILBOX`,
//!   `PENGUDROID_VIDEO_ZERO_COPY`, `PENGUDROID_ZERO_COPY`, `PENGUDROID_TEXTURE_MB`).
//!
//! The Vulkan WSI shim consumes the present-mode policy; the rest is the portable foundation
//! for per-OS renderer backends on Linux, Windows, macOS and Android.

pub mod fast;
pub mod heap;

pub use fast::{Fast, FastHashMap, FastHashSet};
pub use heap::{BlockAllocator, Slot, BLOCK_SIZE, DEDICATED_ABOVE};

/// The active graphics API family on this target.
pub const API: &str = "Vulkan";

/// GPU hardware vendor detected from `VkPhysicalDeviceProperties::vendorID` (or PCI ids).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Amd,
    Intel,
    Nvidia,
    /// Qualcomm Adreno (phones, handhelds).
    Qualcomm,
    /// Arm Mali.
    Arm,
    /// Imagination PowerVR.
    Imagination,
    Other,
}

impl GpuVendor {
    pub fn from_id(vendor_id: u32) -> Self {
        match vendor_id {
            0x1002 => Self::Amd,
            0x8086 => Self::Intel,
            0x10DE => Self::Nvidia,
            0x5143 => Self::Qualcomm,
            0x13B5 => Self::Arm,
            0x1010 => Self::Imagination,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Amd => "AMD",
            Self::Intel => "Intel",
            Self::Nvidia => "NVIDIA",
            Self::Qualcomm => "Qualcomm (Adreno)",
            Self::Arm => "Arm (Mali)",
            Self::Imagination => "Imagination (PowerVR)",
            Self::Other => "Other",
        }
    }

    /// Tile-based phone/handheld GPUs: pipeline compilation is comparatively slow there, so
    /// background shader work should stay on fewer threads than a desktop GPU allows.
    pub fn is_mobile(self) -> bool {
        matches!(self, Self::Qualcomm | Self::Arm | Self::Imagination)
    }
}

// --- Present modes ---------------------------------------------------------

pub const VK_PRESENT_MODE_IMMEDIATE_KHR: i32 = 1;
pub const VK_PRESENT_MODE_MAILBOX_KHR: i32 = 0;
pub const VK_PRESENT_MODE_FIFO_KHR: i32 = 2;

static VSYNC_MODES: [i32; 3] = [
    VK_PRESENT_MODE_FIFO_KHR,
    VK_PRESENT_MODE_MAILBOX_KHR,
    VK_PRESENT_MODE_IMMEDIATE_KHR,
];
static UNTHROTTLED_MODES: [i32; 3] = [
    VK_PRESENT_MODE_IMMEDIATE_KHR,
    VK_PRESENT_MODE_MAILBOX_KHR,
    VK_PRESENT_MODE_FIFO_KHR,
];
static VSYNC_NO_MAILBOX: [i32; 2] = [
    VK_PRESENT_MODE_FIFO_KHR,
    VK_PRESENT_MODE_IMMEDIATE_KHR,
];

fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v != "0")
}

/// `PENGUDROID_MAILBOX=1`: prefer mailbox presentation (lower `wait_image` hitches on
/// Linux/Intel where supported).
pub fn mailbox_preferred() -> bool {
    env_flag("PENGUDROID_MAILBOX")
}

/// Present modes the WSI shim advertises to guest applications.
pub fn advertised_present_modes() -> &'static [i32] {
    if env_flag("PENGUDROID_DISABLE_MAILBOX") {
        &VSYNC_NO_MAILBOX
    } else {
        &VSYNC_MODES
    }
}

/// Pick a present mode from `supported`, honouring vsync and `PENGUDROID_MAILBOX`.
pub fn choose_present_mode(supported: &[i32], vsync: bool) -> i32 {
    let order: &[i32] = if !vsync {
        &UNTHROTTLED_MODES
    } else if mailbox_preferred() {
        &[
            VK_PRESENT_MODE_MAILBOX_KHR,
            VK_PRESENT_MODE_FIFO_KHR,
            VK_PRESENT_MODE_IMMEDIATE_KHR,
        ]
    } else {
        &VSYNC_MODES
    };
    for wanted in order {
        if supported.contains(wanted) {
            return *wanted;
        }
    }
    if supported.contains(&VK_PRESENT_MODE_FIFO_KHR) {
        VK_PRESENT_MODE_FIFO_KHR
    } else {
        supported.first().copied().unwrap_or(VK_PRESENT_MODE_FIFO_KHR)
    }
}

/// Present modes in priority order for a caller that can only choose one.
pub fn present_mode_order(vsync: bool) -> Vec<i32> {
    let mut modes: Vec<i32> = match (vsync, mailbox_preferred()) {
        (false, _) => vec![
            VK_PRESENT_MODE_IMMEDIATE_KHR,
            VK_PRESENT_MODE_MAILBOX_KHR,
            VK_PRESENT_MODE_FIFO_KHR,
        ],
        (true, true) => vec![
            VK_PRESENT_MODE_MAILBOX_KHR,
            VK_PRESENT_MODE_FIFO_KHR,
            VK_PRESENT_MODE_IMMEDIATE_KHR,
        ],
        (true, false) => vec![
            VK_PRESENT_MODE_FIFO_KHR,
            VK_PRESENT_MODE_MAILBOX_KHR,
            VK_PRESENT_MODE_IMMEDIATE_KHR,
        ],
    };
    modes.retain(|m| !(env_flag("PENGUDROID_DISABLE_MAILBOX") && *m == VK_PRESENT_MODE_MAILBOX_KHR));
    if env_flag("PENGUDROID_VSYNC_ONLY") {
        modes.retain(|m| *m == VK_PRESENT_MODE_FIFO_KHR);
        if modes.is_empty() {
            modes.push(VK_PRESENT_MODE_FIFO_KHR);
        }
    }
    modes
}

// --- Zero-copy policy ------------------------------------------------------

fn env_toggle(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => !(v.trim() == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off")),
        Err(_) => default,
    }
}

/// Hardware video pictures stay on the GPU as shared images/DMA-BUFs unless
/// `PENGUDROID_VIDEO_ZERO_COPY=0`.
pub fn video_zero_copy_enabled() -> bool {
    env_toggle("PENGUDROID_VIDEO_ZERO_COPY", true)
}

/// Direct guest-memory GPU access is opt-in (`PENGUDROID_ZERO_COPY=1`), as in DivaX Native.
pub fn guest_zero_copy_enabled() -> bool {
    env_flag("PENGUDROID_ZERO_COPY")
}

// --- Memory budgets --------------------------------------------------------

/// This machine's total RAM in bytes, where the OS exposes it.
pub fn system_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb.saturating_mul(1024));
            }
        }
        None
    }
    #[cfg(target_os = "android")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb.saturating_mul(1024));
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn sysctlbyname(
                name: *const std::ffi::c_char,
                oldp: *mut std::ffi::c_void,
                oldlenp: *mut usize,
                newp: *mut std::ffi::c_void,
                newlen: usize,
            ) -> i32;
        }
        let mut value: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        let ok = unsafe {
            sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&mut value as *mut u64).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (ok == 0 && value > 0).then_some(value)
    }
    #[cfg(windows)]
    {
        #[repr(C)]
        struct MemoryStatusEx {
            length: u32,
            memory_load: u32,
            total_phys: u64,
            avail_phys: u64,
            total_page_file: u64,
            avail_page_file: u64,
            total_virtual: u64,
            avail_virtual: u64,
            avail_extended_virtual: u64,
        }
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
        }
        let mut status: MemoryStatusEx = unsafe { std::mem::zeroed() };
        status.length = std::mem::size_of::<MemoryStatusEx>() as u32;
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        (ok != 0 && status.total_phys > 0).then_some(status.total_phys)
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        windows
    )))]
    {
        None
    }
}

/// Shared texture cache budget: one sixteenth of RAM clamped to [256 MiB, 1.5 GiB].
/// `PENGUDROID_TEXTURE_MB` overrides it.
pub fn texture_budget_bytes() -> usize {
    if let Ok(mb) = std::env::var("PENGUDROID_TEXTURE_MB") {
        if let Ok(mb) = mb.trim().parse::<u64>() {
            return (mb.clamp(16, 8192) << 20) as usize;
        }
    }
    const FLOOR: u64 = 256 << 20;
    const CEIL: u64 = 1536 << 20;
    match system_memory_bytes() {
        Some(total) => (total / 16).clamp(FLOOR, CEIL) as usize,
        None => FLOOR as usize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendors_classify() {
        assert_eq!(GpuVendor::from_id(0x10DE), GpuVendor::Nvidia);
        assert_eq!(GpuVendor::from_id(0x8086), GpuVendor::Intel);
        assert_eq!(GpuVendor::from_id(0x1002), GpuVendor::Amd);
        assert!(GpuVendor::from_id(0x5143).is_mobile());
        assert!(!GpuVendor::from_id(0x10DE).is_mobile());
        assert_eq!(GpuVendor::from_id(0x1234), GpuVendor::Other);
    }

    #[test]
    fn present_mode_policy_picks_supported() {
        // Explicitly test independent of the host environment.
        unsafe { std::env::remove_var("PENGUDROID_MAILBOX") };
        unsafe { std::env::remove_var("PENGUDROID_DISABLE_MAILBOX") };
        unsafe { std::env::remove_var("PENGUDROID_VSYNC_ONLY") };
        assert_eq!(choose_present_mode(&[2, 1], true), 2);
        assert_eq!(
            choose_present_mode(&[1, 0], true),
            0,
            "fallback picks an available mode when FIFO is absent"
        );
        assert_eq!(choose_present_mode(&[2, 1], false), 1);
        assert!(advertised_present_modes().contains(&VK_PRESENT_MODE_MAILBOX_KHR));
        assert!(!present_mode_order(true).is_empty());
    }

    #[test]
    fn texture_budget_scales_and_respects_override() {
        unsafe { std::env::remove_var("PENGUDROID_TEXTURE_MB") };
        let budget = texture_budget_bytes();
        assert!((256 << 20) <= budget && budget <= (1536 << 20));
        unsafe { std::env::set_var("PENGUDROID_TEXTURE_MB", "512") };
        assert_eq!(texture_budget_bytes(), 512 << 20);
        unsafe { std::env::remove_var("PENGUDROID_TEXTURE_MB") };
    }

    #[test]
    fn zero_copy_flags_default_as_documented() {
        unsafe {
            std::env::remove_var("PENGUDROID_VIDEO_ZERO_COPY");
            std::env::remove_var("PENGUDROID_ZERO_COPY");
        }
        assert!(video_zero_copy_enabled());
        assert!(!guest_zero_copy_enabled());
        unsafe { std::env::set_var("PENGUDROID_VIDEO_ZERO_COPY", "0") };
        assert!(!video_zero_copy_enabled());
        unsafe { std::env::remove_var("PENGUDROID_VIDEO_ZERO_COPY") };
    }
}
