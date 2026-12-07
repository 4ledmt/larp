//! Host DXGI adapter detection shared with the D3D12 renderer's selection policy.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor { Nvidia, Amd, Intel, Unknown }

impl GpuVendor {
    pub const fn from_vendor_id(vendor_id: u32) -> Self {
        match vendor_id { 0x10DE => Self::Nvidia, 0x1002 => Self::Amd, 0x8086 => Self::Intel, _ => Self::Unknown }
    }
    pub const fn as_str(self) -> &'static str {
        match self { Self::Nvidia => "NVIDIA", Self::Amd => "AMD", Self::Intel => "Intel", Self::Unknown => "Unknown" }
    }
}

/// Summary of a host DXGI graphics adapter in enumeration order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAdapterInfo {
    pub name: String,
    pub vendor: GpuVendor,
    pub vram_mib: u64,
    pub is_software: bool,
    pub d3d12_eligible: bool,
}

/// Returns whether a stock NVIDIA GPU supports native DLSS Frame Generation
/// (RTX 40 Ada / RTX 50 Blackwell and matching workstation cards).
pub fn nvidia_supports_dlss_fg(name: &str) -> bool {
    matches!(crate::mfg::classify_adapter_description(name), crate::mfg::Arch::Ada | crate::mfg::Arch::Blackwell)
}

/// Picks the first non-software/remote, D3D12-eligible hardware adapter in
/// `DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE` order, matching the renderer's selection
/// policy rather than choosing whichever secondary GPU reports the most VRAM.
pub fn select_preferred_adapter(candidates: &[GpuAdapterInfo]) -> Option<GpuAdapterInfo> {
    candidates.iter().find(|a| !a.is_software && a.d3d12_eligible).cloned()
}

#[cfg(windows)]
mod win {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, CreateDXGIFactory2, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_REMOTE,
        DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_FLAGS, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
        IDXGIAdapter1, IDXGIFactory1, IDXGIFactory6,
    };
    use super::{GpuAdapterInfo, GpuVendor, select_preferred_adapter};

    const SKIP: u32 = (DXGI_ADAPTER_FLAG_SOFTWARE.0 | DXGI_ADAPTER_FLAG_REMOTE.0) as u32;

    pub(crate) fn desc_name(d: &DXGI_ADAPTER_DESC1) -> String {
        let end = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
        String::from_utf16_lossy(&d.Description[..end]).trim().to_owned()
    }

    fn to_info(d: &DXGI_ADAPTER_DESC1, d3d12_eligible: bool) -> GpuAdapterInfo {
        GpuAdapterInfo {
            name: desc_name(d),
            vendor: GpuVendor::from_vendor_id(d.VendorId),
            vram_mib: (d.DedicatedVideoMemory as u64) >> 20,
            is_software: (d.Flags & SKIP) != 0,
            d3d12_eligible,
        }
    }

    /// Shared high-performance DXGI enumerator used by `host::create_host_device` and
    /// `detect_primary_adapter`: skips software/remote adapters and returns first `Some`.
    pub(crate) fn pick_high_performance_adapter<T>(
        mut try_pick: impl FnMut(u32, IDXGIAdapter1, Option<DXGI_ADAPTER_DESC1>) -> Option<T>,
    ) -> Option<T> {
        // SAFETY: read-only DXGI factory creation and high-performance adapter enumeration.
        let f6 = unsafe { CreateDXGIFactory2::<IDXGIFactory6>(DXGI_CREATE_FACTORY_FLAGS(0)) }.ok()?;
        for idx in 0..32u32 {
            let Ok(a) = (unsafe { f6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(idx, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE) }) else { break };
            let desc = unsafe { a.GetDesc1() }.ok();
            if desc.as_ref().is_some_and(|d| (d.Flags & SKIP) != 0) { continue; }
            if let Some(chosen) = try_pick(idx, a, desc) { return Some(chosen); }
        }
        None
    }

    pub(super) fn detect_adapter(verify_d3d12: bool) -> Option<GpuAdapterInfo> {
        let ok = |a: &IDXGIAdapter1| !verify_d3d12 || unsafe { crate::host::try_create_eligible_device(a) }.is_ok();
        if let Some(info) = pick_high_performance_adapter(|_, a, desc| desc.filter(|_| ok(&a)).map(|d| to_info(&d, true))) {
            return Some(info);
        }
        let mut list = Vec::new();
        // SAFETY: fallback to IDXGIFactory1 when IDXGIFactory6 is absent or yields nothing.
        if let Ok(f1) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
            for idx in 0..32u32 {
                let Ok(a) = (unsafe { f1.EnumAdapters1(idx) }) else { break };
                if let Ok(d) = unsafe { a.GetDesc1() } { list.push(to_info(&d, (d.Flags & SKIP) == 0 && ok(&a))); }
            }
        }
        select_preferred_adapter(&list)
    }
}

#[cfg(windows)]
pub(crate) use win::{desc_name as adapter_description_name, pick_high_performance_adapter};

/// Queries the first high-performance D3D12 hardware adapter matching the renderer's policy.
#[cfg(windows)]
pub fn detect_primary_adapter() -> Option<GpuAdapterInfo> { win::detect_adapter(true) }
#[cfg(not(windows))]
pub fn detect_primary_adapter() -> Option<GpuAdapterInfo> { None }

/// Pure read-only DXGI variant (no D3D12 device init) for pre-launch startup hints.
#[cfg(windows)]
pub fn detect_primary_adapter_dxgi() -> Option<GpuAdapterInfo> { win::detect_adapter(false) }
#[cfg(not(windows))]
pub fn detect_primary_adapter_dxgi() -> Option<GpuAdapterInfo> { None }

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(name: &str, vid: u32, vram_mib: u64, is_software: bool, d3d12_eligible: bool) -> GpuAdapterInfo {
        GpuAdapterInfo { name: name.into(), vendor: GpuVendor::from_vendor_id(vid), vram_mib, is_software, d3d12_eligible }
    }

    #[test]
    fn multi_gpu_follows_renderer_priority_order_not_largest_vram() {
        let dual = [gpu("NVIDIA GeForce RTX 5060", 0x10DE, 8010, false, true), gpu("AMD Radeon RX 7900 XTX", 0x1002, 24576, false, true)];
        let picked = select_preferred_adapter(&dual).unwrap();
        assert_eq!((picked.name.as_str(), picked.vendor, picked.vram_mib), ("NVIDIA GeForce RTX 5060", GpuVendor::Nvidia, 8010));

        let hybrid = [gpu("Intel(R) UHD Graphics 630", 0x8086, 128, false, false), gpu("NVIDIA GeForce RTX 4060 Laptop GPU", 0x10DE, 7957, false, true), gpu("AMD Radeon RX 7900 XTX", 0x1002, 24576, false, true)];
        assert_eq!(select_preferred_adapter(&hybrid).unwrap().name, "NVIDIA GeForce RTX 4060 Laptop GPU");

        let sw = [gpu("Microsoft Basic Render Driver", 0x1414, 16384, true, true), gpu("AMD Radeon RX 7600", 0x1002, 8192, false, true)];
        assert_eq!(select_preferred_adapter(&sw).unwrap().name, "AMD Radeon RX 7600");
        assert_eq!(select_preferred_adapter(&[gpu("Microsoft Basic Render Driver", 0x1414, 16384, true, true)]), None);
        assert_eq!(select_preferred_adapter(&[gpu("Old iGPU", 0x8086, 128, false, false)]), None);
        assert_eq!(select_preferred_adapter(&[]), None);
    }

    #[test]
    fn nvidia_dlss_fg_capability_matches_ada_and_blackwell_only() {
        for ok in ["NVIDIA GeForce RTX 4060", "NVIDIA GeForce RTX 5060", "NVIDIA RTX 4000 Ada Generation", "NVIDIA RTX PRO 6000 Blackwell"] {
            assert!(nvidia_supports_dlss_fg(ok), "{ok}");
        }
        for no in ["NVIDIA GeForce RTX 2060", "NVIDIA GeForce RTX 3060 12GB", "NVIDIA GeForce RTX 3080", "NVIDIA GeForce GTX 1660", "NVIDIA Quadro RTX 4000", "NVIDIA Graphics"] {
            assert!(!nvidia_supports_dlss_fg(no), "{no}");
        }
    }
}
