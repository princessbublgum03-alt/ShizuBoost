use crate::shell::{current_uid, getprop, run_cmd, settings_get};
use std::fmt;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocVendor {
    Qualcomm,
    MediaTek,
    Exynos,
    Tensor,
    Kirin,
    Unisoc,
    Other(String),
}

impl fmt::Display for SocVendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SocVendor::Qualcomm => write!(f, "Qualcomm Snapdragon"),
            SocVendor::MediaTek => write!(f, "MediaTek"),
            SocVendor::Exynos => write!(f, "Samsung Exynos"),
            SocVendor::Tensor => write!(f, "Google Tensor"),
            SocVendor::Kirin => write!(f, "HiSilicon Kirin"),
            SocVendor::Unisoc => write!(f, "Unisoc"),
            SocVendor::Other(name) => write!(f, "Other ({})", name),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivilegeLevel {
    Root,
    ShizukuShell,
    Unprivileged(u32),
    Unknown,
}

impl fmt::Display for PrivilegeLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PrivilegeLevel::Root => write!(f, "Root (UID 0)"),
            PrivilegeLevel::ShizukuShell => write!(f, "Shizuku / ADB Shell (UID 2000)"),
            PrivilegeLevel::Unprivileged(uid) => write!(f, "App/Unprivileged (UID {})", uid),
            PrivilegeLevel::Unknown => write!(f, "Unknown"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BatteryTelemetry {
    pub level: u32,
    pub temp_c: Option<f32>,
    pub charging: bool,
}

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub vendor: SocVendor,
    pub soc_model: String,
    pub gpu_model: String,
    pub platform: String,
    pub hardware: String,
    pub manufacturer: String,
    pub kernel_version: String,
    pub cpu_topology: String,
    pub sdk: u32,
    pub preview_sdk: u32,
    pub android_release: String,
    pub privilege: PrivilegeLevel,
    pub is_flagship_mtk: bool,
    pub updatable_driver_pkg: Option<String>,
    pub angle_supported: bool,
    pub hw_vulkan_ok: bool,
}

impl DeviceInfo {
    pub fn detect() -> Self {
        let soc_manufacturer = getprop("ro.soc.manufacturer").to_lowercase();
        let soc_model = getprop("ro.soc.model");
        let platform = getprop("ro.board.platform").to_lowercase();
        let hardware = getprop("ro.hardware").to_lowercase();
        let chipname = getprop("ro.hardware.chipname").to_lowercase();
        let qti_name = getprop("ro.vendor.qti.soc_name").to_lowercase();
        let manufacturer = getprop("ro.product.manufacturer");
        let sdk = getprop("ro.build.version.sdk").parse::<u32>().unwrap_or(0);
        let preview_sdk = getprop("ro.build.version.preview_sdk")
            .parse::<u32>()
            .unwrap_or(0);
        let android_release = getprop("ro.build.version.release");
        let kernel_version = run_cmd("uname", &["-r"], false).unwrap_or_else(|_| "unknown".into());
        let cpu_topology = detect_cpu_topology();

        let vendor = classify_vendor(
            &soc_manufacturer,
            &soc_model.to_lowercase(),
            &platform,
            &hardware,
            &chipname,
            &qti_name,
        );
        let is_flagship_mtk = vendor == SocVendor::MediaTek
            && is_dimensity_flagship(&soc_model.to_lowercase(), &platform);

        let privilege = match current_uid() {
            Some(0) => PrivilegeLevel::Root,
            Some(2000) => PrivilegeLevel::ShizukuShell,
            Some(uid) => PrivilegeLevel::Unprivileged(uid),
            None => PrivilegeLevel::Unknown,
        };
        let updatable_driver_pkg = detect_updatable_driver_pkg();
        let angle_supported = detect_angle_support();
        let hw_vulkan_ok = detect_hardware_vulkan();
        let gpu_model = detect_gpu_model();

        Self {
            vendor,
            soc_model: if soc_model.is_empty() {
                platform.clone()
            } else {
                soc_model
            },
            gpu_model,
            platform,
            hardware,
            manufacturer,
            kernel_version,
            cpu_topology,
            sdk,
            preview_sdk,
            android_release,
            privilege,
            is_flagship_mtk,
            updatable_driver_pkg,
            angle_supported,
            hw_vulkan_ok,
        }
    }

    /// Effective API level accounting for Android 16/17 developer preview builds.
    pub fn effective_sdk(&self) -> u32 {
        if self.preview_sdk > 0 {
            self.sdk.saturating_add(1)
        } else {
            self.sdk
        }
    }

    pub fn android_label(&self) -> String {
        if self.preview_sdk > 0 {
            format!("{} Preview (SDK {}+)", self.android_release, self.sdk)
        } else {
            format!("{} (SDK {})", self.android_release, self.sdk)
        }
    }

    pub fn print_summary(&self, max_hz: u32) {
        println!("=== ShizuBoost v1.4.0 (Android 13-17 | Shizuku UID 2000) ===");
        println!("Privilege : {}", self.privilege);
        println!("Device    : {}", self.manufacturer);
        println!("Android   : {}", self.android_label());
        if self.sdk > 0 && self.effective_sdk() < 33 {
            println!("[warn] Designed for Android 13-17 (SDK 33-37); older Android may lack GameManager APIs.");
        }
        println!("Kernel    : {}", self.kernel_version);
        println!("SoC Vendor: {}", self.vendor);
        println!("SoC Model : {}", self.soc_model);
        println!("GPU Model : {}", self.gpu_model);
        println!("Topology  : {}", self.cpu_topology);
        println!("Display   : max {}Hz", max_hz);
        println!(
            "Graphics  : ANGLE={} | UpdatableDriver={}",
            if self.angle_supported { "available" } else { "default" },
            self.updatable_driver_pkg.as_deref().unwrap_or("none")
        );
        if self.vendor == SocVendor::MediaTek {
            println!(
                "MTK Tier  : {}",
                if self.is_flagship_mtk {
                    "Dimensity 8xxx/9xxx (Vulkan-capable Immortalis/Mali)"
                } else {
                    "Dimensity/Helio mainstream (SkiaGL recommended)"
                }
            );
        }
        if let Some(status) = read_thermal_status() {
            println!("Thermal   : level {} ({})", status, thermal_label(status));
        } else {
            println!("Thermal   : unavailable");
        }
        if let Some(bat) = read_battery_telemetry() {
            let temp_str = bat
                .temp_c
                .map(|t| format!("{:.1}°C", t))
                .unwrap_or_else(|| "N/A".to_string());
            println!(
                "Battery   : {}% | {} | charging={} | saver={}",
                bat.level,
                temp_str,
                bat.charging,
                is_battery_saver_enabled()
            );
        }
        if let Some(gpu_busy) = read_gpu_busy_percent(&self.vendor) {
            println!("GPU Load  : {}%", gpu_busy);
        }
    }
}

/// Dynamically inspects `/sys/devices/system/cpu/cpufreq/policy*` and `related_cpus`
/// so modern layouts (e.g. 2+6 Snapdragon 8 Elite, 1+5+2 8 Gen 3, 1+3+4 Dimensity 9400)
/// are reported accurately without hardcoded cluster assumptions.
fn detect_cpu_topology() -> String {
    let base = Path::new("/sys/devices/system/cpu/cpufreq");
    let entries = match fs::read_dir(base) {
        Ok(e) => e,
        Err(_) => return "Restricted (SELinux)".to_string(),
    };

    let mut policies: Vec<(u32, usize)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if let Some(num_str) = name_str.strip_prefix("policy") {
            if let Ok(idx) = num_str.parse::<u32>() {
                let cpus_count = fs::read_to_string(entry.path().join("related_cpus"))
                    .ok()
                    .map(|s| s.split_whitespace().count())
                    .filter(|&c| c > 0)
                    .unwrap_or(0);
                policies.push((idx, cpus_count));
            }
        }
    }

    if policies.is_empty() {
        return "Restricted (SELinux)".to_string();
    }
    policies.sort_by_key(|&(idx, _)| idx);

    let all_have_counts = policies.iter().all(|&(_, c)| c > 0);
    if all_have_counts {
        let shape: Vec<String> = policies.iter().map(|&(_, c)| c.to_string()).collect();
        format!("{}-Cluster ({})", policies.len(), shape.join("+"))
    } else {
        let names: Vec<String> = policies
            .iter()
            .map(|&(idx, _)| format!("p{}", idx))
            .collect();
        format!("{}-Cluster ({})", policies.len(), names.join("/"))
    }
}

fn classify_vendor(
    manufacturer: &str,
    model: &str,
    platform: &str,
    hardware: &str,
    chipname: &str,
    qti_name: &str,
) -> SocVendor {
    if manufacturer.contains("qti")
        || manufacturer.contains("qualcomm")
        || hardware.contains("qcom")
        || !qti_name.is_empty()
        || model.starts_with("sm")
        || model.starts_with("sdm")
        || model.starts_with("msm")
        || matches!(
            platform,
            "taro"
                | "kalama"
                | "pineapple"
                | "sun"
                | "canoe"
                | "alor"
                | "malibu"
                | "tuna"
                | "milos"
                | "volcano"
                | "pitti"
                | "kera"
                | "blair"
                | "lahaina"
                | "kona"
                | "bengal"
                | "khaje"
                | "holi"
                | "parrot"
                | "garnet"
                | "cliffs"
                | "crow"
                | "cape"
                | "ukee"
                | "lito"
                | "atoll"
                | "trinket"
        )
    {
        return SocVendor::Qualcomm;
    }

    if manufacturer.contains("mediatek")
        || hardware.starts_with("mt")
        || platform.starts_with("mt")
        || model.starts_with("mt")
        || model.contains("dimensity")
        || model.contains("helio")
    {
        return SocVendor::MediaTek;
    }

    if manufacturer.contains("google")
        || model.contains("tensor")
        || matches!(platform, "gs101" | "gs201" | "zuma" | "zumapro" | "laguna")
    {
        return SocVendor::Tensor;
    }

    if manufacturer.contains("samsung")
        || model.contains("exynos")
        || platform.starts_with("s5e")
        || platform.starts_with("exynos")
        || chipname.starts_with("s5e")
    {
        return SocVendor::Exynos;
    }

    if manufacturer.contains("hisilicon")
        || model.contains("kirin")
        || platform.starts_with("kirin")
        || platform.starts_with("hi3")
        || platform.starts_with("hi6")
    {
        return SocVendor::Kirin;
    }

    if manufacturer.contains("unisoc")
        || manufacturer.contains("spreadtrum")
        || platform.starts_with("ums")
        || platform.starts_with("sp98")
        || model.starts_with("ums")
    {
        return SocVendor::Unisoc;
    }

    let fallback = if !manufacturer.is_empty() {
        manufacturer.to_string()
    } else if !hardware.is_empty() {
        hardware.to_string()
    } else {
        "unknown".to_string()
    };
    SocVendor::Other(fallback)
}

fn is_dimensity_flagship(model: &str, platform: &str) -> bool {
    let combined = format!("{} {}", model, platform);
    for token in [
        "mt6993", "mt6991", "mt6989", "mt6985", "mt6983", "mt6899", "mt6897", "mt6896", "mt6895", "mt6893", "mt6878",
        "9500", "9400", "9300", "9200", "9000", "8500", "8400", "8350", "8300", "8200", "8100", "7300",
    ] {
        if combined.contains(token) {
            return true;
        }
    }
    false
}

pub fn read_thermal_status() -> Option<u32> {
    let out = run_cmd("dumpsys", &["thermalservice"], false).ok()?;
    for line in out.lines() {
        let trimmed = line.trim();
        let raw = trimmed
            .strip_prefix("Thermal Status:")
            .or_else(|| trimmed.strip_prefix("CurrentStatus:"))
            .or_else(|| trimmed.strip_prefix("mStatus="));
        if let Some(rest) = raw {
            let token = rest.trim().split_whitespace().next().unwrap_or("");
            if let Ok(val) = token.parse::<u32>() {
                return Some(val);
            }
        }
    }
    None
}

pub fn thermal_label(level: u32) -> &'static str {
    match level {
        0 => "NONE",
        1 => "LIGHT",
        2 => "MODERATE",
        3 => "SEVERE",
        4 => "CRITICAL",
        5 => "EMERGENCY",
        _ => "SHUTDOWN/UNKNOWN",
    }
}

pub fn read_battery_telemetry() -> Option<BatteryTelemetry> {
    // Fast zero-fork path (~0.05ms): read sysfs directly when readable under UID 2000
    if let Ok(cap_raw) = fs::read_to_string("/sys/class/power_supply/battery/capacity") {
        if let Ok(level) = cap_raw.trim().parse::<u32>() {
            let temp_c = fs::read_to_string("/sys/class/power_supply/battery/temp")
                .ok()
                .and_then(|t| t.trim().parse::<i32>().ok())
                .map(|t| t as f32 / 10.0);
            let charging = fs::read_to_string("/sys/class/power_supply/battery/status")
                .ok()
                .map(|s| {
                    let lc = s.trim().to_lowercase();
                    lc == "charging" || lc == "full"
                })
                .unwrap_or(false);
            return Some(BatteryTelemetry {
                level,
                temp_c,
                charging,
            });
        }
    }

    let out = run_cmd("dumpsys", &["battery"], false).ok()?;
    let mut level: Option<u32> = None;
    let mut temp_tenths: Option<i32> = None;
    let mut charging = false;

    for line in out.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("level:") {
            level = rest.trim().parse::<u32>().ok();
        } else if let Some(rest) = trimmed.strip_prefix("temperature:") {
            temp_tenths = rest.trim().parse::<i32>().ok();
        } else if trimmed == "AC powered: true"
            || trimmed == "USB powered: true"
            || trimmed == "Wireless powered: true"
        {
            charging = true;
        }
    }

    Some(BatteryTelemetry {
        level: level?,
        temp_c: temp_tenths.map(|t| t as f32 / 10.0),
        charging,
    })
}

pub fn is_battery_saver_enabled() -> bool {
    settings_get("global", "low_power").as_deref() == Some("1")
}

pub fn read_gpu_busy_percent(vendor: &SocVendor) -> Option<u32> {
    match vendor {
        SocVendor::Qualcomm => {
            let raw = fs::read_to_string("/sys/class/kgsl/kgsl-3d0/gpu_busy_percentage").ok()?;
            raw.trim().trim_end_matches('%').trim().parse::<u32>().ok()
        }
        SocVendor::MediaTek => {
            for path in [
                "/sys/module/ged/parameters/gpu_loading",
                "/proc/mali/utilization",
            ] {
                if let Ok(raw) = fs::read_to_string(path) {
                    if let Ok(v) = raw.trim().parse::<u32>() {
                        return Some(v);
                    }
                }
            }
            None
        }
        SocVendor::Exynos | SocVendor::Tensor | SocVendor::Kirin => {
            for path in [
                "/sys/class/misc/mali0/device/utilization",
                "/sys/kernel/gpu/gpu_busy",
            ] {
                if let Ok(raw) = fs::read_to_string(path) {
                    if let Ok(v) = raw.trim().trim_end_matches('%').trim().parse::<u32>() {
                        return Some(v);
                    }
                }
            }
            None
        }
        SocVendor::Unisoc | SocVendor::Other(_) => None,
    }
}

/// Detects an OEM/Google Updatable Production GPU Driver package via `ro.gfx.driver.0` / `ro.gfx.driver.1`.
fn detect_updatable_driver_pkg() -> Option<String> {
    for prop in ["ro.gfx.driver.0", "ro.gfx.driver.1"] {
        let val = getprop(prop);
        let trimmed = val.trim();
        if !trimmed.is_empty() && trimmed.contains('.') {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// Checks whether Android ANGLE (OpenGL ES over Vulkan) driver packages or system properties are present.
fn detect_angle_support() -> bool {
    if getprop("ro.gfx.angle.supported").eq_ignore_ascii_case("true") {
        return true;
    }
    if getprop("ro.hardware.egl").to_lowercase().contains("angle") {
        return true;
    }
    for pkg in ["com.android.angle", "org.chromium.angle"] {
        if let Ok(out) = run_cmd("pm", &["path", pkg], false) {
            if !out.trim().is_empty() {
                return true;
            }
        }
    }
    false
}

/// Detects the exact GPU renderer string (e.g. `Adreno (TM) 740`, `Mali-G720`, `Xclipse 940`)
/// from `dumpsys SurfaceFlinger` `GLES:` header with fallbacks to `ro.hardware.vulkan` / `egl`.
fn detect_gpu_model() -> String {
    if let Ok(out) = run_cmd("dumpsys", &["SurfaceFlinger"], false) {
        for line in out.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("GLES:") {
                // Format: "GLES: Vendor, Renderer, OpenGL ES ..."
                let parts: Vec<&str> = rest.split(',').map(str::trim).collect();
                if parts.len() >= 2 && !parts[1].is_empty() {
                    let renderer = parts[1].trim();
                    // Handle "Samsung Electronics Co., Ltd., ANGLE (...)" where vendor has a comma
                    if renderer.eq_ignore_ascii_case("Ltd.") && parts.len() >= 3 && !parts[2].is_empty() {
                        return parts[2].trim().to_string();
                    }
                    return renderer.to_string();
                }
            }
        }
    }
    for prop in ["ro.hardware.vulkan", "ro.hardware.egl"] {
        let val = getprop(prop);
        let t = val.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    "Unknown GPU".to_string()
}

/// Guards against software Vulkan emulators (`pastel`, `swiftshader`, `lavapipe`, `ranchu`, `goldfish`)
/// before allowing `debug.hwui.renderer=skiavk`.
fn detect_hardware_vulkan() -> bool {
    let vk = getprop("ro.hardware.vulkan").to_lowercase();
    for bad in ["pastel", "swiftshader", "lvp", "lavapipe", "ranchu", "goldfish"] {
        if vk.contains(bad) {
            return false;
        }
    }
    true
}
