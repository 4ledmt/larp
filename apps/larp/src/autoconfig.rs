//! `larp auto-config`: detects host GPU, VRAM, system RAM, and CPU threads,
//! classifies the PC into `low` / `mid` / `high` / `ultra`, and previews or
//! applies safe, reversible `[picture]` and startup settings.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::ValueEnum;
use larp_hle::hardware::GpuVendor;

const DEFAULT_TITLE_ID: &str = "7952987A";
// Thresholds in MiB with BIOS/OS reservation margin for nominal 6/8/10/12/16/32 GiB PCs:
// - 15 GiB catches 8–12 GiB PCs without penalizing nominal 16 GiB PCs reporting ~15.5–15.9 GiB.
// - 16.5 GiB captures nominal 16 GiB PCs; 20 GiB, 24 GiB, and 32 GiB systems are > 16 GiB.
// - 30 GiB captures nominal 32 GiB PCs reporting ~31.9 GiB while keeping 24 GiB below Ultra.
const VRAM_BELOW_6_GIB: u64 = 5_632;
const VRAM_UP_TO_6_GIB: u64 = 6_656;
const VRAM_UP_TO_9_GIB: u64 = 9_472;
const VRAM_AT_LEAST_15_GIB: u64 = 15 * 1024;
const RAM_BELOW_16_GIB: u64 = 15 * 1024;
const RAM_UP_TO_16_GIB: u64 = 16 * 1024 + 512;
const RAM_AT_LEAST_32_GIB: u64 = 30 * 1024;

/// Tested `[picture]` keys managed by `auto-config` (never `[untested]`).
pub const MANAGED_PICTURE_KEYS: &[&str] = &[
    "resolution", "frame_rate", "upscaler", "upscaler_mode",
    "frame_generation", "frame_generator", "reflex", "texture_detail",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Tier { Low, Mid, High, Ultra }

impl Tier {
    pub const fn as_str(self) -> &'static str {
        match self { Self::Low => "low", Self::Mid => "mid", Self::High => "high", Self::Ultra => "ultra" }
    }
    pub const fn label(self) -> &'static str {
        match self { Self::Low => "Low", Self::Mid => "Mid", Self::High => "High", Self::Ultra => "Ultra" }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwareInfo {
    pub gpu_name: String,
    pub gpu_vendor: GpuVendor,
    pub vram_mib: u64,
    pub ram_mib: u64,
    pub cpu_threads: usize,
    pub gpu_detected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwareRecommendation {
    pub tier: Tier,
    pub console: &'static str,
    pub launcher: &'static str,
    pub resolution: &'static str,
    pub frame_rate: &'static str,
    pub upscaler: &'static str,
    pub upscaler_mode: &'static str,
    pub frame_generation: &'static str,
    pub frame_generator: &'static str,
    pub reflex: &'static str,
    pub texture_detail: &'static str,
    pub stream_budget_mb: Option<u32>,
    pub nvidia_shader_heap_mb: Option<u32>,
}

impl HardwareRecommendation {
    pub fn picture_settings(&self) -> [(&'static str, &'static str); 8] {
        [
            ("resolution", self.resolution),
            ("frame_rate", self.frame_rate),
            ("upscaler", self.upscaler),
            ("upscaler_mode", self.upscaler_mode),
            ("frame_generation", self.frame_generation),
            ("frame_generator", self.frame_generator),
            ("reflex", self.reflex),
            ("texture_detail", self.texture_detail),
        ]
    }

    pub fn stream_budget_text(&self) -> String {
        self.stream_budget_mb.map_or_else(|| "default".into(), |mb| mb.to_string())
    }
}

fn hardware_info_from_adapter(adapter: Option<larp_hle::hardware::GpuAdapterInfo>) -> HardwareInfo {
    let cpu_threads = std::thread::available_parallelism().map_or(0, std::num::NonZeroUsize::get);
    let ram_mib = detect_ram_mib();
    match adapter {
        Some(g) => HardwareInfo { gpu_name: g.name, gpu_vendor: g.vendor, vram_mib: g.vram_mib, ram_mib, cpu_threads, gpu_detected: true },
        None => HardwareInfo { gpu_name: "Unknown GPU".into(), gpu_vendor: GpuVendor::Unknown, vram_mib: 0, ram_mib, cpu_threads, gpu_detected: false },
    }
}

/// Detects the renderer's preferred D3D12 hardware GPU, system RAM, and logical CPU threads.
pub fn detect_hardware() -> HardwareInfo {
    hardware_info_from_adapter(larp_hle::hardware::detect_primary_adapter())
}

/// Pure read-only DXGI detection (no D3D12 init) for startup advisor hints before mod/unlocker load.
pub fn detect_hardware_dxgi() -> HardwareInfo {
    hardware_info_from_adapter(larp_hle::hardware::detect_primary_adapter_dxgi())
}

#[cfg(windows)]
fn detect_ram_mib() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut s = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: `s` is valid and `dwLength` matches `MEMORYSTATUSEX`.
    if unsafe { GlobalMemoryStatusEx(&mut s) } != 0 { s.ullTotalPhys >> 20 } else { 0 }
}

#[cfg(not(windows))]
fn detect_ram_mib() -> u64 { 0 }

/// Pure, deterministic profile selector from detected hardware and optional tier override.
pub fn recommend_for_hardware(hw: &HardwareInfo, forced_tier: Option<Tier>) -> HardwareRecommendation {
    let ram_below_16 = hw.ram_mib > 0 && hw.ram_mib < RAM_BELOW_16_GIB;
    let ram_up_to_16 = hw.ram_mib > 0 && hw.ram_mib <= RAM_UP_TO_16_GIB;
    let auto_tier = if hw.vram_mib <= VRAM_UP_TO_6_GIB || ram_below_16 {
        Tier::Low
    } else if hw.vram_mib <= VRAM_UP_TO_9_GIB {
        Tier::Mid
    } else if hw.vram_mib >= VRAM_AT_LEAST_15_GIB && hw.ram_mib >= RAM_AT_LEAST_32_GIB {
        Tier::Ultra
    } else {
        Tier::High
    };

    let forced = forced_tier.is_some();
    let tier = forced_tier.unwrap_or(auto_tier);
    let is_nvidia = hw.gpu_vendor == GpuVendor::Nvidia;
    let dlss_fg = is_nvidia && larp_hle::hardware::nvidia_supports_dlss_fg(&hw.gpu_name);
    let (upscaler, reflex) = if is_nvidia { ("dlss", "boost") } else { ("fsr", "default") };
    let (frame_generation, frame_generator) = if is_nvidia && !dlss_fg {
        // Stock RTX 20/30/GTX cards lack native DLSS FG; leave off by default.
        ("default", "default")
    } else {
        (if tier == Tier::Low { "off" } else { "2x" }, if dlss_fg { "dlss" } else { "fsr" })
    };
    let (console, resolution, upscaler_mode, texture_detail, stream_budget_mb) = match tier {
        Tier::Low => (
            "series-s", "1920x1080", "performance",
            if forced || hw.vram_mib <= VRAM_UP_TO_6_GIB { "1 level down" } else { "default" },
            Some(if !forced && (hw.vram_mib < VRAM_BELOW_6_GIB || ram_below_16) { 1536 } else { 1800 }),
        ),
        Tier::Mid => (
            "series-s", "1920x1080", "performance", "default",
            Some(if !forced && ram_up_to_16 { 2400 } else { 3000 }),
        ),
        Tier::High => (
            if !forced && ram_up_to_16 { "series-s" } else { "series-x" },
            "2560x1440", "balanced", "default", None,
        ),
        Tier::Ultra => ("series-x", "default", "quality", "default", None),
    };

    HardwareRecommendation {
        tier, console, launcher: if console == "series-s" { "series-s.cmd" } else { "series-x.cmd" },
        resolution, frame_rate: "60", upscaler, upscaler_mode, frame_generation, frame_generator,
        reflex, texture_detail, stream_budget_mb,
        nvidia_shader_heap_mb: is_nvidia.then_some(if hw.vram_mib >= 11_264 { 2048 } else { 1024 }),
    }
}

/// Returns `true` when neither `settings.ini` nor `menu_style.ini` has custom managed options.
pub fn is_unconfigured(settings_path: &Path) -> bool {
    let pic = larp_hle::settings::read_picture_values(settings_path);
    !MANAGED_PICTURE_KEYS.iter().any(|&k| pic.get(k).is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case("default")))
        && larp_hle::settings::menu_value(settings_path, "console").is_none()
        && larp_hle::settings::menu_value(settings_path, "stream_budget").is_none()
}

#[derive(Clone, Debug)]
pub struct Targets {
    pub settings_path: PathBuf,
    pub menu_path: PathBuf,
    pub options_path: Option<PathBuf>,
}

fn resolve_targets(settings_override: Option<PathBuf>, options_override: Option<PathBuf>) -> Result<Targets> {
    let exe = std::env::current_exe().ok();
    let root = exe.as_deref().and_then(Path::parent).and_then(Path::parent).map(Path::to_path_buf);
    let settings_path = match settings_override {
        Some(p) => p,
        None => {
            let data_dir = if let Some(d) = std::env::var_os("LARP_DATA_DIR").filter(|v| !v.is_empty()) {
                PathBuf::from(d)
            } else if let Some(r) = root.as_deref()
                && (r.join("data").is_dir() || r.join("options.ini").is_file() || r.join("game-dir.txt").is_file())
            {
                r.join("data")
            } else {
                larp_core::Config::load()?.data_dir
            };
            data_dir.join(resolve_title_id(root.as_deref(), &data_dir)).join("settings.ini")
        }
    };
    let options_path = options_override.or_else(|| {
        root.as_deref()
            .map(|r| r.join("options.ini"))
            .filter(|p| p.is_file() || backup_path(p).is_file() || absent_marker_path(p).is_file())
    });
    Ok(Targets { menu_path: settings_path.with_file_name("menu_style.ini"), settings_path, options_path })
}

fn resolve_title_id(root: Option<&Path>, data_dir: &Path) -> String {
    let game_dir = std::env::var_os("LARP_GAME_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| {
        let raw = std::fs::read_to_string(root?.join("game-dir.txt")).ok()?;
        let line = raw.trim_start_matches('\u{FEFF}').lines().next()?.trim();
        (!line.is_empty()).then(|| PathBuf::from(line))
    });
    if let Some(dir) = game_dir
        && let Ok(manifest) = std::fs::read_to_string(dir.join("MicrosoftGame.config"))
    {
        let title = larp_hle::runtime::Title::from_manifest(&manifest);
        if title.id != 0 { return format!("{:08X}", title.id); }
    }
    if data_dir.join(DEFAULT_TITLE_ID).join("settings.ini").is_file() {
        return DEFAULT_TITLE_ID.to_owned();
    }
    if let Ok(entries) = std::fs::read_dir(data_dir) {
        let found: Vec<String> = entries.flatten().filter_map(|e| {
            let p = e.path();
            (p.is_dir() && p.join("settings.ini").is_file()).then(|| p.file_name()?.to_str().map(str::to_owned)).flatten()
        }).collect();
        if found.len() == 1 { return found[0].clone(); }
    }
    DEFAULT_TITLE_ID.to_owned()
}

fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn backup_path(path: &Path) -> PathBuf { suffixed_path(path, ".bak") }
fn absent_marker_path(path: &Path) -> PathBuf { suffixed_path(path, ".bak.absent") }

fn backup_if_needed(path: &Path) -> Result<Option<PathBuf>> {
    let (bak, absent) = (backup_path(path), absent_marker_path(path));
    if bak.is_file() || absent.is_file() { return Ok(None); }
    if path.is_file() {
        std::fs::copy(path, &bak).with_context(|| format!("backing up {} to {}", path.display(), bak.display()))?;
        Ok(Some(bak))
    } else {
        if let Some(parent) = absent.parent() { std::fs::create_dir_all(parent)?; }
        std::fs::write(&absent, b"").with_context(|| format!("recording absent original {}", absent.display()))?;
        Ok(None)
    }
}

fn update_options_file(path: &Path, stream_budget: &str) -> Result<()> {
    let existing = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut lines: Vec<String> = existing.trim_start_matches('\u{FEFF}').lines().map(str::to_owned).collect();
    let mut replaced = false;
    for line in lines.iter_mut().rev() {
        let t = line.trim();
        if t.is_empty() || t.starts_with([';', '#', '[']) { continue; }
        if let Some((k, rest)) = line.split_once('=') && k.trim().eq_ignore_ascii_case("stream_budget") {
            *line = match rest.find([';', '#']).map(|at| rest[at..].trim_end()) {
                Some(c) => format!("stream_budget = {stream_budget} {c}"),
                None => format!("stream_budget = {stream_budget}"),
            };
            replaced = true;
            break;
        }
    }
    if !replaced { lines.push(format!("stream_budget = {stream_budget}")); }
    if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
    let tmp = path.with_extension("ini.new");
    std::fs::write(&tmp, format!("{}\n", lines.join("\n"))).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

pub fn apply_recommendation(rec: &HardwareRecommendation, targets: &Targets) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    for p in [&targets.settings_path, &targets.menu_path] {
        if let Some(bak) = backup_if_needed(p)? { notes.push(format!("backup: {}", bak.display())); }
    }
    larp_hle::settings::update_picture_settings(&targets.settings_path, &rec.picture_settings())
        .with_context(|| format!("updating {}", targets.settings_path.display()))?;
    notes.push(format!("updated: {}", targets.settings_path.display()));
    let budget = rec.stream_budget_mb.map(|mb| mb.to_string());
    larp_hle::settings::update_menu_values(&targets.settings_path, &[("console", Some(rec.console)), ("stream_budget", budget.as_deref())])
        .with_context(|| format!("updating {}", targets.menu_path.display()))?;
    notes.push(format!("updated: {}", targets.menu_path.display()));
    if let Some(opt) = &targets.options_path {
        if let Some(bak) = backup_if_needed(opt)? { notes.push(format!("backup: {}", bak.display())); }
        update_options_file(opt, &rec.stream_budget_text())?;
        notes.push(format!("updated: {}", opt.display()));
    }
    Ok(notes)
}

pub fn revert_targets(targets: &Targets) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    let mut restore_or = |path: &Path, reset: &dyn Fn() -> Result<()>| -> Result<()> {
        let (bak, absent) = (backup_path(path), absent_marker_path(path));
        if absent.is_file() {
            if path.is_file() {
                std::fs::remove_file(path).with_context(|| format!("removing generated {}", path.display()))?;
            }
            std::fs::remove_file(&absent).with_context(|| format!("removing {}", absent.display()))?;
            notes.push(format!("removed generated file: {}", path.display()));
        } else if bak.is_file() {
            std::fs::copy(&bak, path).with_context(|| format!("restoring {}", path.display()))?;
            std::fs::remove_file(&bak).with_context(|| format!("removing {}", bak.display()))?;
            notes.push(format!("restored from backup: {}", path.display()));
        } else if path.is_file() {
            reset()?;
            notes.push(format!("reset to default: {}", path.display()));
        }
        Ok(())
    };
    restore_or(&targets.settings_path, &|| {
        let defs: Vec<(&str, &str)> = MANAGED_PICTURE_KEYS.iter().map(|&k| (k, "default")).collect();
        larp_hle::settings::update_picture_settings(&targets.settings_path, &defs)
            .with_context(|| format!("resetting {}", targets.settings_path.display()))
    })?;
    restore_or(&targets.menu_path, &|| {
        larp_hle::settings::update_menu_values(&targets.settings_path, &[("console", None), ("stream_budget", None)])
            .with_context(|| format!("resetting {}", targets.menu_path.display()))
    })?;
    if let Some(opt) = &targets.options_path {
        restore_or(opt, &|| update_options_file(opt, "default"))?;
    }
    if notes.is_empty() { notes.push("nothing to revert (no settings files or backups found)".into()); }
    Ok(notes)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => { let _ = write!(out, "\\u{:04x}", c as u32); }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn format_json(hw: &HardwareInfo, rec: &HardwareRecommendation, targets: &Targets, applied: bool) -> String {
    let opt = targets.options_path.as_deref().map_or_else(|| "null".into(), |p| json_escape(&p.to_string_lossy()));
    let budget = rec.stream_budget_mb.map_or_else(|| "null".into(), |m| m.to_string());
    let heap = rec.nvidia_shader_heap_mb.map_or_else(|| "null".into(), |m| m.to_string());
    let mut pic = String::new();
    for (i, (k, v)) in rec.picture_settings().iter().enumerate() {
        let comma = if i + 1 < MANAGED_PICTURE_KEYS.len() { "," } else { "" };
        let _ = writeln!(pic, "      \"{}\": {}{}", k, json_escape(v), comma);
    }
    format!(
        "{{\n  \"hardware\": {{ \"gpu_name\": {}, \"gpu_vendor\": {}, \"gpu_detected\": {}, \"vram_mib\": {}, \"ram_mib\": {}, \"cpu_threads\": {} }},\n  \"recommendation\": {{\n    \"tier\": {}, \"console\": {}, \"launcher\": {}, \"stream_budget_mb\": {}, \"nvidia_shader_heap_mb\": {},\n    \"picture\": {{\n{}    }}\n  }},\n  \"targets\": {{ \"settings_ini\": {}, \"menu_style_ini\": {}, \"options_ini\": {} }},\n  \"applied\": {}\n}}",
        json_escape(&hw.gpu_name), json_escape(hw.gpu_vendor.as_str()), hw.gpu_detected, hw.vram_mib, hw.ram_mib, hw.cpu_threads,
        json_escape(rec.tier.as_str()), json_escape(rec.console), json_escape(rec.launcher), budget, heap, pic,
        json_escape(&targets.settings_path.to_string_lossy()), json_escape(&targets.menu_path.to_string_lossy()), opt, applied,
    )
}

pub fn run(apply: bool, revert: bool, tier: Option<Tier>, json: bool, settings_override: Option<PathBuf>, options_override: Option<PathBuf>) -> Result<()> {
    let targets = resolve_targets(settings_override, options_override)?;
    if revert {
        for line in revert_targets(&targets)? { println!("auto-config    {line}"); }
        return Ok(());
    }
    let hw = detect_hardware();
    let rec = recommend_for_hardware(&hw, tier);
    let notes = if apply { apply_recommendation(&rec, &targets)? } else { Vec::new() };
    if json { println!("{}", format_json(&hw, &rec, &targets, apply)); return Ok(()); }
    print_summary(&hw, &rec, &targets, apply);
    for line in notes { println!("  {line}"); }
    if apply {
        println!("Run `larp auto-config --revert` at any time to restore the previous settings.");
    } else {
        println!("Dry run — no files were modified. Run `larp auto-config --apply` to write these settings.");
    }
    Ok(())
}

fn print_summary(hw: &HardwareInfo, rec: &HardwareRecommendation, targets: &Targets, applied: bool) {
    let cur_pic = larp_hle::settings::read_picture_values(&targets.settings_path);
    let cur_console = larp_hle::settings::menu_value(&targets.settings_path, "console").unwrap_or_else(|| "default".into());
    let cur_budget = larp_hle::settings::menu_value(&targets.settings_path, "stream_budget").unwrap_or_else(|| "default".into());
    let show = |k: &str, v: &str, cur: &str| {
        if applied || cur == v { println!("  {k:<18} = {v}"); } else { println!("  {k:<18} = {v}  (current: {cur})"); }
    };
    println!("Hardware detected:\n  GPU          : {} ({})\n  VRAM         : {:.1} GiB ({} MiB)\n  System RAM   : {:.1} GiB ({} MiB)\n  CPU threads  : {}\n",
        hw.gpu_name, hw.gpu_vendor.as_str(), hw.vram_mib as f64 / 1024.0, hw.vram_mib, hw.ram_mib as f64 / 1024.0, hw.ram_mib, hw.cpu_threads);
    println!("Recommended profile: {} (launcher: {})\n", rec.tier.label(), rec.launcher);
    println!("{} settings ({}):", if applied { "Applied" } else { "Proposed" }, targets.settings_path.display());
    for (k, v) in rec.picture_settings() { show(k, v, cur_pic.get(k).map_or("default", String::as_str)); }
    println!("\nStartup options ({}):", targets.menu_path.display());
    show("console", rec.console, &cur_console);
    let rec_budget = rec.stream_budget_text();
    show("stream_budget", &rec_budget, &cur_budget);
    if let Some(opt) = &targets.options_path { println!("  options.ini        : {} (stream_budget = {rec_budget})", opt.display()); }
    if let Some(heap_mb) = rec.nvidia_shader_heap_mb {
        println!("\nNVIDIA tip: ensure shader heap is set once as Administrator: `larp.exe nv-profile --mb {heap_mb}`");
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hw(name: &str, vendor: GpuVendor, vram_mib: u64, ram_mib: u64, cpu: usize) -> HardwareInfo {
        HardwareInfo { gpu_name: name.into(), gpu_vendor: vendor, vram_mib, ram_mib, cpu_threads: cpu, gpu_detected: true }
    }

    #[test]
    fn real_pc_profiles_classify_and_only_emit_tested_picture_settings() {
        let cases = [
            ("GTX 1650 4G", GpuVendor::Nvidia, 4096, 16384, Tier::Low, "series-s", "1920x1080", "dlss", "performance", "default", "default", "boost", "1 level down", Some(1536)),
            ("GTX 1660 6G", GpuVendor::Nvidia, 6144, 16384, Tier::Low, "series-s", "1920x1080", "dlss", "performance", "default", "default", "boost", "1 level down", Some(1800)),
            ("RTX 2060 6G", GpuVendor::Nvidia, 6144, 16384, Tier::Low, "series-s", "1920x1080", "dlss", "performance", "default", "default", "boost", "1 level down", Some(1800)),
            ("RX 5600 XT 6G/8G", GpuVendor::Amd, 6144, 8192, Tier::Low, "series-s", "1920x1080", "fsr", "performance", "off", "fsr", "default", "1 level down", Some(1536)),
            ("RTX 4060 8G/8G RAM", GpuVendor::Nvidia, 8192, 8192, Tier::Low, "series-s", "1920x1080", "dlss", "performance", "off", "dlss", "boost", "default", Some(1536)),
            ("RTX 4060 8G/32G", GpuVendor::Nvidia, 8192, 32768, Tier::Mid, "series-s", "1920x1080", "dlss", "performance", "2x", "dlss", "boost", "default", Some(3000)),
            ("RTX 3060 Ti 8G/16G", GpuVendor::Nvidia, 8192, 16384, Tier::Mid, "series-s", "1920x1080", "dlss", "performance", "default", "default", "boost", "default", Some(2400)),
            ("RTX 5060 8G/32G real DXGI", GpuVendor::Nvidia, 7896, 32690, Tier::Mid, "series-s", "1920x1080", "dlss", "performance", "2x", "dlss", "boost", "default", Some(3000)),
            ("RX 7600 8G/32G", GpuVendor::Amd, 8192, 32768, Tier::Mid, "series-s", "1920x1080", "fsr", "performance", "2x", "fsr", "default", "default", Some(3000)),
            ("RTX 3060 12GB/32G", GpuVendor::Nvidia, 12288, 32768, Tier::High, "series-x", "2560x1440", "dlss", "balanced", "default", "default", "boost", "default", None),
            ("RTX 3080 10G/16G", GpuVendor::Nvidia, 10240, 16384, Tier::High, "series-s", "2560x1440", "dlss", "balanced", "default", "default", "boost", "default", None),
            ("RTX 4070 12G/32G", GpuVendor::Nvidia, 12288, 32768, Tier::High, "series-x", "2560x1440", "dlss", "balanced", "2x", "dlss", "boost", "default", None),
            ("RX 6700 XT 12G/32G", GpuVendor::Amd, 12288, 32768, Tier::High, "series-x", "2560x1440", "fsr", "balanced", "2x", "fsr", "default", "default", None),
            ("RTX 4080 16G/16G", GpuVendor::Nvidia, 16384, 16384, Tier::High, "series-s", "2560x1440", "dlss", "balanced", "2x", "dlss", "boost", "default", None),
            ("RTX 4080 16G/32G", GpuVendor::Nvidia, 16384, 32768, Tier::Ultra, "series-x", "default", "dlss", "quality", "2x", "dlss", "boost", "default", None),
            ("RTX PRO 6000 Blackwell", GpuVendor::Nvidia, 24576, 32768, Tier::Ultra, "series-x", "default", "dlss", "quality", "2x", "dlss", "boost", "default", None),
            ("RX 7900 XTX 24G/32G", GpuVendor::Amd, 24576, 32768, Tier::Ultra, "series-x", "default", "fsr", "quality", "2x", "fsr", "default", "default", None),
            ("Intel Arc A770 16G/32G", GpuVendor::Intel, 16384, 32768, Tier::Ultra, "series-x", "default", "fsr", "quality", "2x", "fsr", "default", "default", None),
            ("Unknown GPU 0G/16G", GpuVendor::Unknown, 0, 16384, Tier::Low, "series-s", "1920x1080", "fsr", "performance", "off", "fsr", "default", "1 level down", Some(1536)),
        ];
        for (name, vendor, vram, ram, tier, console, res, up, mode, fg, fgen, reflex, tex, budget) in cases {
            let r = recommend_for_hardware(&hw(name, vendor, vram, ram, 16), None);
            assert_eq!(
                (r.tier, r.console, r.resolution, r.upscaler, r.upscaler_mode, r.frame_generation, r.frame_generator, r.reflex, r.texture_detail, r.frame_rate, r.stream_budget_mb),
                (tier, console, res, up, mode, fg, fgen, reflex, tex, "60", budget),
                "profile mismatch for {name}"
            );
            for (k, v) in r.picture_settings() {
                let def = larp_game::settings::SETTINGS.iter().find(|s| s.key == k).unwrap();
                assert_eq!(def.page, larp_game::settings::Page::Picture, "{k} must stay in [picture]");
                assert!(v == "default" || def.choices.iter().any(|c| c.text == v), "{k}={v} invalid");
            }
        }
    }

    #[test]
    fn ram_boundary_thresholds_match_16_and_32_gib_cutoffs() {
        let mid_cases = [
            (14 * 1024, Tier::Low, Some(1536)),
            (15 * 1024 + 512, Tier::Mid, Some(2400)),
            (16 * 1024, Tier::Mid, Some(2400)),
            (20 * 1024, Tier::Mid, Some(3000)),
            (24 * 1024, Tier::Mid, Some(3000)),
            (32_665, Tier::Mid, Some(3000)),
        ];
        for (ram, tier, budget) in mid_cases {
            let r = recommend_for_hardware(&hw("RTX 5060", GpuVendor::Nvidia, 8192, ram, 16), None);
            assert_eq!((r.tier, r.stream_budget_mb), (tier, budget), "8G VRAM @ {ram} MiB");
        }
        let high_cases = [
            (14 * 1024, Tier::Low, "series-s"),
            (15 * 1024 + 512, Tier::High, "series-s"),
            (16 * 1024, Tier::High, "series-s"),
            (20 * 1024, Tier::High, "series-x"),
            (24 * 1024, Tier::High, "series-x"),
            (32_665, Tier::Ultra, "series-x"),
        ];
        for (ram, tier, console) in high_cases {
            let r = recommend_for_hardware(&hw("RTX 4080", GpuVendor::Nvidia, 16384, ram, 16), None);
            assert_eq!((r.tier, r.console), (tier, console), "16G VRAM @ {ram} MiB");
        }
    }

    #[test]
    fn forced_tier_override_respects_tier_and_vendor() {
        let nv = recommend_for_hardware(&hw("RTX 2060", GpuVendor::Nvidia, 6144, 16384, 12), Some(Tier::Ultra));
        assert_eq!((nv.tier, nv.console, nv.upscaler, nv.upscaler_mode, nv.frame_generation, nv.frame_generator, nv.stream_budget_mb), (Tier::Ultra, "series-x", "dlss", "quality", "default", "default", None));
        let amd = recommend_for_hardware(&hw("RX 7900 XTX", GpuVendor::Amd, 24576, 32768, 16), Some(Tier::Low));
        assert_eq!((amd.tier, amd.upscaler, amd.texture_detail, amd.stream_budget_mb), (Tier::Low, "fsr", "1 level down", Some(1800)));
    }

    #[test]
    fn fresh_install_apply_mid_then_low_and_revert_restores_absence() {
        let dir = std::env::temp_dir().join(format!("larp-autoconfig-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (sp, mp, op) = (dir.join("settings.ini"), dir.join("menu_style.ini"), dir.join("options.ini"));
        let targets = Targets { settings_path: sp.clone(), menu_path: mp.clone(), options_path: Some(op.clone()) };
        let mid = recommend_for_hardware(&hw("RTX 5060", GpuVendor::Nvidia, 7896, 32690, 16), Some(Tier::Mid));
        let low = recommend_for_hardware(&hw("RTX 5060", GpuVendor::Nvidia, 7896, 32690, 16), Some(Tier::Low));
        apply_recommendation(&mid, &targets).unwrap();
        apply_recommendation(&low, &targets).unwrap();
        for p in [&sp, &mp, &op] {
            assert!(p.is_file() && absent_marker_path(p).is_file() && !backup_path(p).exists());
        }
        revert_targets(&targets).unwrap();
        for p in [&sp, &mp, &op] {
            assert!(!p.exists() && !backup_path(p).exists() && !absent_marker_path(p).exists(), "{} should be absent", p.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_preserves_comments_is_idempotent_and_revert_restores_or_resets() {
        let dir = std::env::temp_dir().join(format!("larp-autoconfig-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (sp, mp, op) = (dir.join("settings.ini"), dir.join("menu_style.ini"), dir.join("options.ini"));
        let orig_s = "; user header\n[picture]\nresolution = 2560x1440 ; keep\nframe_rate = 30\nupscaler = fsr\nupscaler_mode = quality\nframe_generation = off\nframe_generator = fsr\nreflex = off\ntexture_detail = full\ngamma = 18\n\n[untested]\nwater_quality = high\n";
        let orig_m = "style = new\nsee = 30\n";
        let orig_o = "; launcher\nstream_budget = 4000 ; manual\n";
        std::fs::write(&sp, orig_s).unwrap();
        std::fs::write(&mp, orig_m).unwrap();
        std::fs::write(&op, orig_o).unwrap();
        let targets = Targets { settings_path: sp.clone(), menu_path: mp.clone(), options_path: Some(op.clone()) };

        let mid = recommend_for_hardware(&hw("RTX 5060", GpuVendor::Nvidia, 7896, 32690, 16), None);
        apply_recommendation(&mid, &targets).unwrap();
        let s = std::fs::read_to_string(&sp).unwrap();
        assert!(s.contains("; user header") && s.contains("resolution = 1920x1080 ; keep") && s.contains("gamma = 18") && s.contains("water_quality = high"));
        assert!(std::fs::read_to_string(&mp).unwrap().contains("console = series-s") && std::fs::read_to_string(&mp).unwrap().contains("style = new"));
        assert!(std::fs::read_to_string(&op).unwrap().contains("stream_budget = 3000 ; manual"));

        let low = recommend_for_hardware(&hw("RTX 5060", GpuVendor::Nvidia, 7896, 32690, 16), Some(Tier::Low));
        apply_recommendation(&low, &targets).unwrap();
        assert_eq!(std::fs::read_to_string(backup_path(&sp)).unwrap(), orig_s);

        revert_targets(&targets).unwrap();
        assert_eq!((std::fs::read_to_string(&sp).unwrap(), std::fs::read_to_string(&mp).unwrap(), std::fs::read_to_string(&op).unwrap()), (orig_s.into(), orig_m.into(), orig_o.into()));
        assert!(!backup_path(&sp).exists() && !backup_path(&mp).exists() && !backup_path(&op).exists());

        apply_recommendation(&mid, &targets).unwrap();
        for p in [&sp, &mp, &op] { std::fs::remove_file(backup_path(p)).unwrap(); }
        revert_targets(&targets).unwrap();
        assert!(is_unconfigured(&sp) && std::fs::read_to_string(&sp).unwrap().contains("gamma = 18") && std::fs::read_to_string(&op).unwrap().contains("stream_budget = default"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_output_escapes_strings_and_paths() {
        let info = hw("NVIDIA \"RTX\" 5060", GpuVendor::Nvidia, 7896, 32690, 16);
        let rec = recommend_for_hardware(&info, None);
        let targets = Targets { settings_path: PathBuf::from(r"C:\Larp\data\7952987A\settings.ini"), menu_path: PathBuf::from(r"C:\Larp\data\7952987A\menu_style.ini"), options_path: None };
        let out = format_json(&info, &rec, &targets, false);
        assert!(out.contains(r#""gpu_name": "NVIDIA \"RTX\" 5060""#) && out.contains(r#""tier": "mid""#) && out.contains(r#""stream_budget_mb": 3000"#) && out.contains(r#""options_ini": null"#));
    }
}
