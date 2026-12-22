use crate::shell::{run_cmd, settings_delete, settings_get, settings_put};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayVendor {
    Xiaomi,
    Samsung,
    Oplus,
    VivoIqoo,
    Transsion,
    GenericAosp,
}

/// Stores captured original settings.
/// Outer `Option` = whether captured; inner `Option<String>` = value (`None` means originally `null`).
#[derive(Debug, Clone, Default)]
pub struct DisplaySnapshot {
    pub captured: bool,
    pub peak_hz: Option<String>,
    pub min_hz: Option<String>,
    pub vendor_key: Option<(String, String, Option<String>)>,
}

pub struct DisplayController {
    pub vendor: DisplayVendor,
    pub max_hz: u32,
    pub supported_hz: Vec<u32>,
    pub snapshot: DisplaySnapshot,
}

impl DisplayController {
    pub fn detect(manufacturer: &str) -> Self {
        let m = manufacturer.to_lowercase();
        let vendor = if m.contains("xiaomi") || m.contains("redmi") || m.contains("poco") {
            DisplayVendor::Xiaomi
        } else if m.contains("samsung") {
            DisplayVendor::Samsung
        } else if m.contains("oneplus") || m.contains("oppo") || m.contains("realme") {
            DisplayVendor::Oplus
        } else if m.contains("vivo") || m.contains("iqoo") {
            DisplayVendor::VivoIqoo
        } else if m.contains("tecno") || m.contains("infinix") || m.contains("itel") {
            DisplayVendor::Transsion
        } else {
            DisplayVendor::GenericAosp
        };

        let (max_hz, supported_hz) = detect_refresh_rates();
        Self {
            vendor,
            max_hz,
            supported_hz,
            snapshot: DisplaySnapshot::default(),
        }
    }

    /// Selects a real panel-supported intermediate refresh rate for Thermal Guard Stage 2
    /// (e.g. 90Hz only when the panel actually advertises a 90Hz mode, otherwise 60Hz).
    pub fn best_step_down_hz(&self) -> u32 {
        if self.vendor == DisplayVendor::Samsung || self.max_hz <= 60 {
            return 60;
        }
        // Prefer the highest supported rate strictly below max_hz (typically 90Hz on 120/144Hz panels)
        if let Some(&hz) = self
            .supported_hz
            .iter()
            .rev()
            .find(|&&r| r >= 60 && r < self.max_hz)
        {
            hz
        } else {
            60
        }
    }

    fn capture_snapshot_if_needed(&mut self) {
        if self.snapshot.captured {
            return;
        }
        self.snapshot.captured = true;
        self.snapshot.peak_hz = settings_get("system", "peak_refresh_rate");
        self.snapshot.min_hz = settings_get("system", "min_refresh_rate");

        self.snapshot.vendor_key = match self.vendor {
            DisplayVendor::Xiaomi => Some((
                "system".to_string(),
                "user_refresh_rate".to_string(),
                settings_get("system", "user_refresh_rate"),
            )),
            DisplayVendor::Samsung => Some((
                "secure".to_string(),
                "refresh_rate_mode".to_string(),
                settings_get("secure", "refresh_rate_mode"),
            )),
            DisplayVendor::Oplus | DisplayVendor::VivoIqoo => None,
            DisplayVendor::Transsion => Some((
                "system".to_string(),
                "tran_refresh_mode".to_string(),
                settings_get("system", "tran_refresh_mode"),
            )),
            DisplayVendor::GenericAosp => None,
        };
    }

    /// Forces a specific target refresh rate (clamped to 60..=max_hz) so 60fps-capped games
    /// don't waste panel/compositor power at 120Hz while high-FPS games unlock full panel Hz.
    pub fn force_refresh_target(&mut self, desired_hz: u32, dry_run: bool) {
        if self.max_hz <= 60 {
            return;
        }
        let target_hz = desired_hz.clamp(60, self.max_hz);
        if target_hz <= 60 {
            self.lock_60hz(dry_run);
            return;
        }
        self.capture_snapshot_if_needed();
        let hz_str = format!("{}.0", target_hz);
        let peak_ok = settings_put("system", "peak_refresh_rate", &hz_str, dry_run).is_ok();
        let _ = settings_put("system", "min_refresh_rate", &hz_str, dry_run);

        match self.vendor {
            DisplayVendor::Xiaomi => {
                let _ = settings_put(
                    "system",
                    "user_refresh_rate",
                    &target_hz.to_string(),
                    dry_run,
                );
            }
            DisplayVendor::Samsung => {
                let _ = settings_put("secure", "refresh_rate_mode", "1", dry_run);
            }
            DisplayVendor::Oplus | DisplayVendor::VivoIqoo => {}
            DisplayVendor::Transsion => {
                let _ = settings_put(
                    "system",
                    "tran_refresh_mode",
                    &target_hz.to_string(),
                    dry_run,
                );
            }
            DisplayVendor::GenericAosp => {}
        }
        if peak_ok {
            println!(
                "[display] Synced refresh rate -> {}Hz (max {}Hz, {:?})",
                target_hz, self.max_hz, self.vendor
            );
        } else {
            println!("[warn] Could not write peak_refresh_rate on this ROM");
        }
    }

    /// Locks panel refresh rate to 60Hz for Powersaver / Battery Saver mode.
    pub fn lock_60hz(&mut self, dry_run: bool) {
        if self.max_hz <= 60 {
            return;
        }
        self.capture_snapshot_if_needed();
        let peak_ok = settings_put("system", "peak_refresh_rate", "60.0", dry_run).is_ok();
        let _ = settings_put("system", "min_refresh_rate", "60.0", dry_run);

        match self.vendor {
            DisplayVendor::Xiaomi => {
                let _ = settings_put("system", "user_refresh_rate", "60", dry_run);
            }
            DisplayVendor::Samsung => {
                let _ = settings_put("secure", "refresh_rate_mode", "0", dry_run);
            }
            DisplayVendor::Oplus | DisplayVendor::VivoIqoo => {}
            DisplayVendor::Transsion => {
                let _ = settings_put("system", "tran_refresh_mode", "60", dry_run);
            }
            DisplayVendor::GenericAosp => {}
        }
        if peak_ok {
            println!("[display] Battery-Saver limiter -> 60Hz");
        }
    }

    /// Cleanly restores original display settings (uses `settings delete` when originally `null`,
    /// preserving native LTPO / adaptive refresh rate).
    pub fn restore(&mut self, dry_run: bool) {
        if !self.snapshot.captured {
            return;
        }
        restore_setting("system", "peak_refresh_rate", self.snapshot.peak_hz.take(), dry_run);
        restore_setting("system", "min_refresh_rate", self.snapshot.min_hz.take(), dry_run);

        if let Some((ns, key, old_val)) = self.snapshot.vendor_key.take() {
            restore_setting(&ns, &key, old_val, dry_run);
        }
        self.snapshot.captured = false;
    }
}

fn restore_setting(namespace: &str, key: &str, original: Option<String>, dry_run: bool) {
    match original {
        Some(val) => {
            let _ = settings_put(namespace, key, &val, dry_run);
        }
        None => {
            let _ = settings_delete(namespace, key, dry_run);
        }
    }
}

/// Self-healing display probe: prefers `DisplayModeRecord` / `Mode{` lines and excludes
/// `vsyncRate=` so internal 240Hz touch/vsync clocks cannot inflate a 120Hz panel.
/// Returns `(max_hz, sorted_unique_supported_rates)`.
pub fn detect_refresh_rates() -> (u32, Vec<u32>) {
    match run_cmd("dumpsys", &["display"], false) {
        Ok(out) => parse_refresh_rates(&out),
        Err(_) => (60, vec![60]),
    }
}

fn parse_refresh_rates(dumpsys_out: &str) -> (u32, Vec<u32>) {
    let mut mode_rates: Vec<u32> = Vec::new();
    let mut fallback_best: u32 = 60;

    for line in dumpsys_out.lines() {
        let is_mode_line = line.contains("DisplayModeRecord") || line.contains("Mode{");
        for token in line.split(|c: char| c == ',' || c == ' ' || c == '}' || c == ')') {
            let t = token.trim();
            let raw_val = t
                .strip_prefix("fps=")
                .or_else(|| t.strip_prefix("refreshRate="));
            if let Some(val) = raw_val {
                if let Ok(fps) = val.parse::<f32>() {
                    let rounded = fps.round() as u32;
                    if (60..=240).contains(&rounded) {
                        if is_mode_line {
                            mode_rates.push(rounded);
                        }
                        if rounded > fallback_best {
                            fallback_best = rounded;
                        }
                    }
                }
            }
        }
    }

    mode_rates.sort_unstable();
    mode_rates.dedup();
    if let Some(&best) = mode_rates.last() {
        (best.max(60), mode_rates)
    } else {
        (fallback_best, vec![fallback_best])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_modes_without_vsync_inflation() {
        let sample = r#"
DisplayModeRecord{mMode=Mode{id=1, width=1080, height=2400, fps=60.000004, vsyncRate=240.0}}
DisplayModeRecord{mMode=Mode{id=2, width=1080, height=2400, fps=120.00001, vsyncRate=240.0}}
"#;
        let (max_hz, rates) = parse_refresh_rates(sample);
        assert_eq!(max_hz, 120);
        assert_eq!(rates, vec![60, 120]);
    }
}
