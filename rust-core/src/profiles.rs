use crate::config::{AppRule, Config};
use crate::display::DisplayController;
use crate::freezer::AppFreezer;
use crate::notify;
use crate::shell::{run_cmd, setprop, settings_delete, settings_get, settings_put};
use crate::soc::{BatteryTelemetry, DeviceInfo, SocVendor};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::{mpsc, OnceLock};
use std::thread;
use std::time::{Instant, SystemTime};

static ART_COMPILE_TX: OnceLock<mpsc::Sender<(String, u32, bool)>> = OnceLock::new();

fn enqueue_art_compile(pkg: String, api: u32, dry_run: bool) {
    let tx = ART_COMPILE_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(String, u32, bool)>();
        thread::spawn(move || {
            for (target, sdk, dry) in rx {
                let mut full_compiled = false;
                if sdk >= 34 {
                    if run_cmd(
                        "cmd",
                        &["package", "compile", "-m", "speed-profile", "--full", &target],
                        dry,
                    )
                    .is_ok()
                    {
                        full_compiled = true;
                    } else {
                        let _ = run_cmd(
                            "cmd",
                            &["package", "compile", "-m", "speed-profile", &target],
                            dry,
                        );
                    }
                } else {
                    let _ = run_cmd(
                        "cmd",
                        &["package", "compile", "-m", "speed-profile", &target],
                        dry,
                    );
                    let _ = run_cmd(
                        "cmd",
                        &["package", "compile", "--compile-layouts", &target],
                        dry,
                    );
                }
                // Secondary DEX compilation (only needed when `--full` did not already run)
                if !full_compiled {
                    let _ = run_cmd(
                        "cmd",
                        &[
                            "package",
                            "compile",
                            "-m",
                            "speed-profile",
                            "--secondary-dex",
                            &target,
                        ],
                        dry,
                    );
                }
                // Freshly installed games have no .prof yet and stay `verify`/`run-from-apk`;
                // upgrade them to `speed` on this single background worker so cold-launch & glue code compile.
                let needs_speed = if dry {
                    false
                } else {
                    run_cmd("dumpsys", &["package", &target], false)
                        .map(|out| {
                            out.contains("status=verify") || out.contains("status=run-from-apk")
                        })
                        .unwrap_or(false)
                };
                if needs_speed {
                    match run_cmd("cmd", &["package", "compile", "-m", "speed", &target], dry) {
                        Ok(_) => println!("[optimize] ART speed compiled (fresh app) -> {}", target),
                        Err(e) => println!("[optimize] ART speed fallback skipped for {}: {}", target, e),
                    }
                } else {
                    println!("[optimize] ART deep speed-profile (+secondary-dex) -> {}", target);
                }
            }
        });
        tx
    });
    let _ = tx.send((pkg, api, dry_run));
}

const DRIVER_BACKUP_FILE: &str = "/data/local/tmp/shizuboost/driver_opt_in.bak";
const ANGLE_PKGS_BACKUP_FILE: &str = "/data/local/tmp/shizuboost/angle_pkgs.bak";
const ANGLE_VALS_BACKUP_FILE: &str = "/data/local/tmp/shizuboost/angle_vals.bak";
const NETPOLICY_BACKUP_FILE: &str = "/data/local/tmp/shizuboost/netpolicy.bak";
const NULL_SENTINEL: &str = "__NULL__";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileMode {
    Gaming,
    Balanced,
    Powersaver,
}

impl fmt::Display for ProfileMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProfileMode::Gaming => write!(f, "Gaming"),
            ProfileMode::Balanced => write!(f, "Balanced"),
            ProfileMode::Powersaver => write!(f, "Powersaver"),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct StateSnapshot {
    pub anim_captured: bool,
    pub window_anim: Option<String>,
    pub transition_anim: Option<String>,
    pub animator_scale: Option<String>,
    pub long_press_captured: bool,
    pub long_press_timeout: Option<String>,
    pub dnd_enabled_by_us: bool,
    pub fixed_perf_applied: bool,
    pub active_rule_lite: bool,
    pub audio_in_game_notified: bool,
    pub audio_notified_preset: Option<String>,
    pub netpolicy_restricted_by_us: bool,
    pub intervention_pkg: Option<String>,
    pub active_package: Option<String>,
}

pub struct Optimizer {
    pub device: DeviceInfo,
    pub config: Config,
    pub dry_run: bool,
    pub mode: ProfileMode,
    pub snapshot: StateSnapshot,
    pub display: DisplayController,
    pub freezer: AppFreezer,
    pub thermal_backed_off: bool,
    pub thermal_stage: u8,
    pub last_fps: Option<u32>,
    pub last_jank_pct: Option<f32>,
    pub last_p95_ms: Option<u32>,
    pub last_frame_source: Option<&'static str>,
    pub screen_on: bool,
    pub manual_override: bool,
    pub last_self_write_mtime: Option<SystemTime>,
    pub session_token: Option<String>,
    pub cached_thermal_level: Option<u32>,
    pub cached_battery: Option<BatteryTelemetry>,
    pub cached_battery_saver: bool,
    pub cached_telemetry_at: Option<Instant>,
}

impl Optimizer {
    pub fn new(device: DeviceInfo, config: Config, dry_run: bool) -> Self {
        let display = DisplayController::detect(&device.manufacturer);
        Self {
            device,
            config,
            dry_run,
            mode: ProfileMode::Balanced,
            snapshot: StateSnapshot::default(),
            display,
            freezer: AppFreezer::new(),
            thermal_backed_off: false,
            thermal_stage: 0,
            last_fps: None,
            last_jank_pct: None,
            last_p95_ms: None,
            last_frame_source: None,
            screen_on: true,
            manual_override: false,
            last_self_write_mtime: None,
            session_token: None,
            cached_thermal_level: None,
            cached_battery: None,
            cached_battery_saver: false,
            cached_telemetry_at: None,
        }
    }

    pub fn update_telemetry_cache(
        &mut self,
        thermal: Option<u32>,
        bat: Option<BatteryTelemetry>,
        saver: bool,
    ) {
        self.cached_thermal_level = thermal;
        self.cached_battery = bat;
        self.cached_battery_saver = saver;
        self.cached_telemetry_at = Some(Instant::now());
    }

    /// Applies process-launch graphics hints ONCE at daemon startup (before games launch),
    /// registers installed Snapdragon games into Updatable Production Driver so `GraphicsEnvironment`
    /// sees them at bind time, and recovers any leftover suspended apps from a previous crash/reboot.
    pub fn apply_startup_graphics_hints(&mut self) {
        self.freezer.recover_leftover_frozen(self.dry_run);
        if !self.dry_run && Path::new(NETPOLICY_BACKUP_FILE).exists() {
            let _ = run_cmd("cmd", &["netpolicy", "set", "restrict-background", "false"], false);
            let _ = fs::remove_file(NETPOLICY_BACKUP_FILE);
            println!("[init] Recovered leftover netpolicy restrict-background from previous run");
        }
        // Protect ShizuBoost app & Gaming Audio Service from OEM background kills (UID 2000)
        let _ = run_cmd("cmd", &["deviceidle", "whitelist", "+com.shizuboost.app"], self.dry_run);
        let _ = run_cmd(
            "cmd",
            &[
                "appops",
                "set",
                "--user",
                "0",
                "com.shizuboost.app",
                "RUN_ANY_IN_BACKGROUND",
                "allow",
            ],
            self.dry_run,
        );
        let _ = setprop("debug.sf.enable_transaction_tracing", "false", self.dry_run);

        // Only override 2D HWUI renderer when explicitly requested (3D games use Vulkan/GLES directly)
        let chosen_renderer: Option<&str> = match self.config.renderer.as_str() {
            "skiavk" => Some("skiavk"),
            "skiagl" => Some("skiagl"),
            _ => None,
        };
        if let Some(renderer) = chosen_renderer {
            let _ = setprop("debug.hwui.renderer", renderer, self.dry_run);
            println!("[init] Explicit HWUI renderer override -> {}", renderer);
        }

        if self.supports_updatable_driver() {
            self.sync_snapdragon_game_driver_pool();
        }
        self.sync_angle_driver_pool();
    }

    /// Returns true if the device supports Android Updatable Production GPU Drivers
    /// (Qualcomm Adreno or any SoC advertising `ro.gfx.driver.0` / `ro.gfx.driver.1`).
    pub fn supports_updatable_driver(&self) -> bool {
        self.device.vendor == SocVendor::Qualcomm || self.device.updatable_driver_pkg.is_some()
    }

    /// Switches the Android 2D HWUI Skia renderer (`auto`, `skiavk`, `skiagl`) for newly launched UI processes.
    /// Refuses `skiavk` if software Vulkan is detected (SkiaVK safety guard).
    pub fn apply_hwui_renderer(&mut self, renderer: &str) -> bool {
        let norm = renderer.trim().to_lowercase();
        if norm == "skiavk" && !self.device.hw_vulkan_ok {
            println!("[graphics] Blocked skiavk: software Vulkan detected");
            return false;
        }
        match norm.as_str() {
            "skiavk" | "skiagl" => {
                self.config.renderer = norm.clone();
                let _ = setprop("debug.hwui.renderer", &norm, self.dry_run);
                println!("[graphics] HWUI 2D renderer -> {}", norm);
                true
            }
            "auto" => {
                self.config.renderer = "auto".to_string();
                let _ = setprop("debug.hwui.renderer", "", self.dry_run);
                println!("[graphics] HWUI 2D renderer -> auto (system default)");
                true
            }
            _ => false,
        }
    }

    /// Syncs per-game ANGLE (OpenGL ES -> Vulkan) vs Native GLES driver overrides into
    /// Android `global` settings (`angle_gl_driver_selection_pkgs` / `angle_gl_driver_selection_values`)
    /// BEFORE games launch. Backs up original values for safe rollback on shutdown / `clean`.
    pub fn sync_angle_driver_pool(&mut self) {
        let mut custom_entries: Vec<(String, String)> = Vec::new();
        for (pkg, rule) in &self.config.app_rules {
            if rule.profile == ProfileMode::Gaming {
                if let Some(ref drv) = rule.gl_driver {
                    if drv == "angle" || drv == "native" {
                        custom_entries.push((pkg.clone(), drv.clone()));
                    }
                }
            }
        }
        custom_entries.sort_by(|a, b| a.0.cmp(&b.0));

        if custom_entries.is_empty() {
            restore_angle_from_backup(self.dry_run);
            return;
        }

        let orig_pkgs = load_or_create_setting_backup(
            ANGLE_PKGS_BACKUP_FILE,
            "global",
            "angle_gl_driver_selection_pkgs",
            self.dry_run,
        );
        let orig_vals = load_or_create_setting_backup(
            ANGLE_VALS_BACKUP_FILE,
            "global",
            "angle_gl_driver_selection_values",
            self.dry_run,
        );

        let mut merged_pkgs: Vec<String> = orig_pkgs
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let mut merged_vals: Vec<String> = orig_vals
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();

        // Keep parallel arrays aligned if original settings were mismatched
        let min_len = merged_pkgs.len().min(merged_vals.len());
        merged_pkgs.truncate(min_len);
        merged_vals.truncate(min_len);

        let installed = list_installed_third_party_pkgs(self.dry_run);
        let mut applied = 0usize;
        for (pkg, drv) in custom_entries {
            if !self.dry_run && !installed.contains(&pkg) {
                continue;
            }
            if let Some(pos) = merged_pkgs.iter().position(|p| p == &pkg) {
                merged_vals[pos] = drv;
            } else {
                merged_pkgs.push(pkg);
                merged_vals.push(drv);
            }
            applied += 1;
        }

        if applied > 0 {
            let pkgs_str = merged_pkgs.join(",");
            let vals_str = merged_vals.join(",");
            let ok1 = settings_put(
                "global",
                "angle_gl_driver_selection_pkgs",
                &pkgs_str,
                self.dry_run,
            )
            .is_ok();
            let ok2 = settings_put(
                "global",
                "angle_gl_driver_selection_values",
                &vals_str,
                self.dry_run,
            )
            .is_ok();
            if ok1 && ok2 {
                println!(
                    "[graphics] Synced ANGLE/Native GLES driver selection for {} game(s)",
                    applied
                );
            }
        } else {
            restore_angle_from_backup(self.dry_run);
        }
    }

    /// Opts installed games from `config.app_rules` into Updatable Production GPU Driver
    /// BEFORE games launch (since Android reads this setting in `GraphicsEnvironment.setup()`).
    /// Persists the original setting to `driver_opt_in.bak` for crash/CLI `clean` recovery.
    pub fn sync_snapdragon_game_driver_pool(&mut self) {
        if !self.supports_updatable_driver() {
            return;
        }
        if !self.config.snapdragon_game_driver {
            restore_driver_opt_in_from_backup(self.dry_run);
            return;
        }

        let original = load_or_create_driver_backup(self.dry_run);
        let installed = list_installed_third_party_pkgs(self.dry_run);
        let mut pkgs: Vec<String> = original
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let mut seen: HashSet<String> = pkgs.iter().cloned().collect();

        let mut added = 0usize;
        for (pkg, rule) in &self.config.app_rules {
            if rule.profile == ProfileMode::Gaming
                && (self.dry_run || installed.contains(pkg))
                && seen.insert(pkg.clone())
            {
                pkgs.push(pkg.clone());
                added += 1;
            }
        }

        if added > 0 {
            let value = pkgs.join(",");
            if settings_put(
                "global",
                "updatable_driver_production_opt_in_apps",
                &value,
                self.dry_run,
            )
            .is_ok()
            {
                println!(
                    "[snapdragon] Registered {} installed game(s) for Adreno Production Game Driver",
                    added
                );
            }
        } else {
            restore_driver_opt_in_from_backup(self.dry_run);
        }
    }

    /// Immediate genuine UID 2000 optimization executed the moment a user adds a game:
    /// 1) GameManager performance mode (`cmd game mode performance`)
    /// 2) Active App Standby bucket (`cmd activity set-standby-bucket ... active`)
    /// 3) Qualcomm Adreno Production Game Driver opt-in (if Snapdragon)
    /// 4) Detached background ART `speed-profile` compilation (`cmd package compile -m speed-profile`)
    pub fn optimize_added_game(&mut self, pkg: &str) -> Vec<&'static str> {
        let mut steps: Vec<&'static str> = Vec::new();
        let api = self.device.effective_sdk();

        if api >= 31
            && run_cmd("cmd", &["game", "mode", "performance", pkg], self.dry_run).is_ok()
        {
            steps.push("game_mode_performance");
        }

        if run_cmd(
            "cmd",
            &["activity", "set-standby-bucket", pkg, "active"],
            self.dry_run,
        )
        .is_ok()
        {
            steps.push("standby_active");
        }

        if self.supports_updatable_driver() && self.config.snapdragon_game_driver {
            self.sync_snapdragon_game_driver_pool();
            steps.push("gpu_driver");
        }
        self.sync_angle_driver_pool();

        // Queue ART deep speed-profile (+secondary-dex) compilation onto a single background worker
        enqueue_art_compile(pkg.to_string(), api, self.dry_run);
        steps.push("art_speed_profile");

        println!(
            "[optimize] Game {} added and optimized ({})",
            pkg,
            steps.join(", ")
        );
        steps
    }

    /// Immediately applies persistent per-game GameManager resolution downscale & FPS cap (Android 13-17)
    /// without polluting `snapshot.intervention_pkg` so screen-off / switching games never wipes user settings.
    pub fn tune_game_intervention(&mut self, pkg: &str, rule: &AppRule) {
        let api = self.device.effective_sdk();
        if api >= 33 {
            if rule.fps.is_none() && rule.downscale.is_none() {
                let _ = run_cmd("cmd", &["game", "reset", pkg], self.dry_run);
            } else {
                let _ = self.apply_game_intervention_cmd(pkg, rule);
            }
        }
        if api >= 31 {
            let _ = run_cmd("cmd", &["game", "mode", "performance", pkg], self.dry_run);
        }
        self.sync_angle_driver_pool();
    }

    /// Reverts per-game GameManager & ANGLE overrides when a game is removed by the user.
    pub fn reset_removed_game(&mut self, pkg: &str) {
        let api = self.device.effective_sdk();
        if api >= 33 {
            let _ = run_cmd("cmd", &["game", "reset", pkg], self.dry_run);
        }
        if api >= 31 {
            let _ = run_cmd("cmd", &["game", "mode", "standard", pkg], self.dry_run);
        }
        if self.supports_updatable_driver() && self.config.snapdragon_game_driver {
            self.sync_snapdragon_game_driver_pool();
        }
        self.sync_angle_driver_pool();
    }

    /// Runs targeted ART Deep Compile (`--full` + `--secondary-dex`) for all installed games
    /// in `config.app_rules` via the serialized background worker, plus `pm art cleanup` on Android 14+.
    pub fn run_art_maintenance(&self) -> (usize, bool) {
        let api = self.device.effective_sdk();
        let installed = list_installed_third_party_pkgs(self.dry_run);
        let mut queued = 0usize;
        for (pkg, rule) in &self.config.app_rules {
            if rule.profile == ProfileMode::Gaming && (self.dry_run || installed.contains(pkg)) {
                enqueue_art_compile(pkg.clone(), api, self.dry_run);
                queued += 1;
            }
        }
        let cleaned = if api >= 34 {
            run_cmd("pm", &["art", "cleanup"], self.dry_run).is_ok()
        } else {
            false
        };
        println!(
            "[art] Queued deep compile for {} installed game(s) | cleanup={}",
            queued, cleaned
        );
        (queued, cleaned)
    }

    /// Full rollback called on daemon shutdown or CLI `clean` / `balanced`:
    /// restores Balanced profile, unsuspends leftover frozen apps, AND restores GPU/ANGLE driver opt-in.
    pub fn shutdown_cleanup(&mut self) {
        self.apply_balanced();
        restore_driver_opt_in_from_backup(self.dry_run);
        restore_angle_from_backup(self.dry_run);
    }

    pub fn apply_gaming(&mut self, package: Option<&str>, rule: Option<&AppRule>) {
        let target_label = package.unwrap_or("Manual Performance Mode");
        let api = self.device.effective_sdk();
        let is_coop = self.config.oem_coop_mode;
        let is_lite = rule.and_then(|r| r.lite_mode).unwrap_or(self.config.lite_mode);

        // If transitioning directly from Powersaver (e.g. WebUI Performance button while YouTube was active),
        // reset the previous app's `game mode battery` back to `standard` first.
        if self.mode == ProfileMode::Powersaver {
            if let Some(old_pkg) = self.snapshot.active_package.take() {
                if api >= 31 {
                    let _ = run_cmd("cmd", &["game", "mode", "standard", &old_pkg], self.dry_run);
                }
            }
            if !self.config.force_refresh_rate {
                self.display.restore(self.dry_run);
            }
        }
        if package.is_none()
            && (self.snapshot.active_package.is_some() || self.snapshot.intervention_pkg.is_some())
        {
            self.reset_active_game_only();
        }

        println!(
            "[profile:Gaming{}] Activating for {} on {} ({})",
            if is_coop { ":OEM-Coop" } else if is_lite { ":Lite" } else { "" },
            target_label,
            self.device.vendor,
            self.device.soc_model
        );

        self.mode = ProfileMode::Gaming;
        self.thermal_backed_off = false;
        self.thermal_stage = 0;
        self.snapshot.active_rule_lite = is_lite;
        self.snapshot.active_package = package.map(str::to_string);

        // 1. Optional animation disable
        if self.config.disable_animations {
            if !self.snapshot.anim_captured {
                self.snapshot.anim_captured = true;
                self.snapshot.window_anim = settings_get("global", "window_animation_scale");
                self.snapshot.transition_anim =
                    settings_get("global", "transition_animation_scale");
                self.snapshot.animator_scale = settings_get("global", "animator_duration_scale");
            }
            let _ = settings_put("global", "window_animation_scale", "0.0", self.dry_run);
            let _ = settings_put("global", "transition_animation_scale", "0.0", self.dry_run);
            let _ = settings_put("global", "animator_duration_scale", "0.0", self.dry_run);
        }

        // 2. FPS-synced display refresh rate (deferred to OEM Game Booster in OEM Co-op Mode)
        if !is_coop && self.config.force_refresh_rate {
            let target_hz = rule.and_then(|r| r.fps).unwrap_or(self.display.max_hz);
            self.display.force_refresh_target(target_hz, self.dry_run);
        }

        // 3. Real Background Network & I/O Guard (stops Play Store / cloud uploads from spiking ping & UFS I/O)
        if !self.snapshot.netpolicy_restricted_by_us {
            let currently_restricted = run_cmd("cmd", &["netpolicy", "get", "restrict-background"], self.dry_run)
                .map(|s| s.to_lowercase().contains("enabled"))
                .unwrap_or(false);
            if !currently_restricted
                && run_cmd("cmd", &["netpolicy", "set", "restrict-background", "true"], self.dry_run).is_ok()
            {
                if !self.dry_run {
                    let _ = fs::write(NETPOLICY_BACKUP_FILE, "1");
                }
                self.snapshot.netpolicy_restricted_by_us = true;
                println!("[profile:Gaming] Background Network/I/O Guard: ON");
            }
        }

        // 4. Optional Gaming Do Not Disturb (only if user did NOT already have DND enabled)
        if self.config.dnd_on_game && !self.snapshot.dnd_enabled_by_us {
            let current_zen = settings_get("global", "zen_mode").unwrap_or_else(|| "0".to_string());
            if current_zen == "0" {
                if run_cmd("cmd", &["notification", "set_dnd", "priority"], self.dry_run).is_ok() {
                    self.snapshot.dnd_enabled_by_us = true;
                }
            }
        }

        // 5. Android PowerHAL Fixed Performance Mode (skipped in Lite Mode or OEM Co-op Mode)
        if !is_coop && !is_lite && self.config.fixed_perf_mode && api >= 30 {
            match run_cmd(
                "cmd",
                &["power", "set-fixed-performance-mode-enabled", "true"],
                self.dry_run,
            ) {
                Ok(_) => {
                    self.snapshot.fixed_perf_applied = true;
                    println!("[profile:Gaming] PowerHAL fixed-performance-mode: ON");
                }
                Err(e) => println!("[warn] PowerHAL fixed-performance-mode unsupported: {}", e),
            }
        }

        // 6. Per-package GameManager intervention FIRST, then mode=performance
        // (in OEM Co-op Mode, defer GameManager FPS/downscale to built-in Game Space / Ultra Game Mode)
        if let Some(pkg) = package {
            if !is_coop {
                if api >= 33 {
                    if let Some(r) = rule {
                        self.apply_game_intervention(pkg, r);
                    }
                }
                if api >= 31 {
                    if let Err(e) =
                        run_cmd("cmd", &["game", "mode", "performance", pkg], self.dry_run)
                    {
                        println!("[warn] cmd game mode performance failed: {}", e);
                    } else {
                        println!("[profile:Gaming] GameManager mode=performance -> {}", pkg);
                    }
                }
            }
            let _ = run_cmd(
                "cmd",
                &["activity", "set-standby-bucket", pkg, "active"],
                self.dry_run,
            );
            let _ = run_cmd(
                "cmd",
                &["deviceidle", "tempwhitelist", "-d", "3600000", pkg],
                self.dry_run,
            );
        }

        // 7. Cancel background ART dexopt compilation
        if self.config.cancel_bg_dexopt {
            if api >= 34 {
                if run_cmd("pm", &["art", "cancel"], self.dry_run).is_err() {
                    let _ = run_cmd(
                        "cmd",
                        &["package", "bg-dexopt-job", "--cancel"],
                        self.dry_run,
                    );
                }
            } else {
                let _ = run_cmd(
                    "cmd",
                    &["package", "bg-dexopt-job", "--cancel"],
                    self.dry_run,
                );
            }
        }

        // 8. Gently idle user-listed background hogs for --user 0
        for bg_pkg in &self.config.idle_background_pkgs {
            if Some(bg_pkg.as_str()) != package {
                let _ = run_cmd("am", &["make-uid-idle", "--user", "0", bg_pkg], self.dry_run);
            }
        }
        // Optional non-destructive GMS Gaming Idle (no-root safe alternative to GMS Doze)
        if self.config.gms_gaming_idle {
            let _ = run_cmd("am", &["make-uid-idle", "--user", "0", "com.google.android.gms"], self.dry_run);
            let _ = run_cmd("am", &["send-trim-memory", "com.google.android.gms", "RUNNING_LOW"], self.dry_run);
            println!("[profile:Gaming] GMS Gaming Idle applied (non-destructive)");
        }

        // 8a. Responsive touch tuning (`touch_game` per-app flag) with clean rollback in restore_gaming_only
        if rule.map(|r| r.touch_game).unwrap_or(false) && !self.snapshot.long_press_captured {
            self.snapshot.long_press_timeout = settings_get("secure", "long_press_timeout");
            self.snapshot.long_press_captured = true;
            let _ = settings_put("secure", "long_press_timeout", "250", self.dry_run);
        }

        // Scan running third-party apps once for both soft RAM trim and auto-freeze
        let running_third_party = if self.dry_run {
            Vec::new()
        } else {
            AppFreezer::discover_running_third_party_pkgs(false)
        };

        // 8b. Soft RAM trim (`RUNNING_LOW`) only when auto-freeze is off (avoid trimming apps about to be force-stopped)
        if !self.config.auto_freeze_bg {
            trim_background_apps_memory(
                package,
                &self.config.freeze_exclude,
                &running_third_party,
                self.dry_run,
            );
        }

        // 8c. Smart RAM reclaim: only run `am kill-all` when available RAM is actually low
        // (< 1536 MB or < 25% of total) to avoid cold-restart CPU stutters on high-RAM phones.
        if let Some((avail_mb, total_mb)) = low_ram_pressure_mb() {
            if run_cmd("am", &["kill-all"], self.dry_run).is_ok() {
                println!(
                    "[memory] Reclaimed cached RAM (MemAvailable={}MB / {}MB)",
                    avail_mb, total_mb
                );
            }
        }

        // 9. Automatic Hail-style non-destructive background app freezing (`pm suspend` + `RUN_ANY_IN_BACKGROUND ignore`).
        // Automatically unsuspended when leaving the game or stopping the daemon.
        if self.config.auto_freeze_bg {
            let extra = self.config.freeze_during_game.clone();
            let exclude = self.config.freeze_exclude.clone();
            let gaming_pkgs: HashSet<String> = self
                .config
                .app_rules
                .iter()
                .filter(|(_, r)| r.profile == ProfileMode::Gaming)
                .map(|(k, _)| k.clone())
                .collect();
            self.freezer.auto_freeze_background_with_running(
                package,
                &extra,
                &exclude,
                &gaming_pkgs,
                Some(&running_third_party),
                self.dry_run,
            );
        } else if !self.config.freeze_during_game.is_empty() {
            let to_freeze = self.config.freeze_during_game.clone();
            self.freezer.freeze_list(&to_freeze, package, self.dry_run);
        }

        // Note: post-launch `debug.egl.swapinterval=0` is intentionally omitted because EGL reads
        // swapinterval at surface creation; frame pacing is controlled cleanly via GameManager `--fps`.

        notify::post_status(
            "ShizuBoost",
            &format!(
                "{} • {}{}",
                target_label,
                if is_coop { "OEM Co-op" } else if is_lite { "Lite Perf" } else { "Performance" },
                if self.device.vendor == SocVendor::Qualcomm {
                    " (Adreno)"
                } else {
                    ""
                }
            ),
            self.config.native_notifications,
            self.dry_run,
        );
        let game_audio = rule.and_then(|r| r.audio_preset.as_deref());
        self.notify_audio_game_state(true, game_audio);
    }

    fn notify_audio_game_state(&mut self, in_game: bool, preset: Option<&str>) {
        let preset_owned = if in_game { preset.map(str::to_string) } else { None };
        if self.snapshot.audio_in_game_notified == in_game
            && self.snapshot.audio_notified_preset == preset_owned
        {
            return;
        }
        self.snapshot.audio_in_game_notified = in_game;
        self.snapshot.audio_notified_preset = preset_owned.clone();
        let flag = if in_game { "true" } else { "false" };
        let mut args: Vec<&str> = vec![
            "broadcast",
            "-a",
            "com.shizuboost.AUDIO_GAME_STATE",
            "--ez",
            "in_game",
            flag,
            "-p",
            "com.shizuboost.app",
        ];
        if let Some(ref p) = preset_owned {
            args.push("--es");
            args.push("preset");
            args.push(p.as_str());
        }
        if let Some(ref tok) = self.session_token {
            args.push("--es");
            args.push("token");
            args.push(tok.as_str());
        }
        let _ = run_cmd("am", &args, self.dry_run);
    }

    pub fn apply_powersaver(&mut self, package: Option<&str>) {
        if self.mode == ProfileMode::Powersaver && self.snapshot.active_package.as_deref() == package
        {
            return;
        }
        println!(
            "[profile:Powersaver] Activating low-power profile ({})",
            package.unwrap_or("system")
        );
        self.restore_gaming_only();
        self.mode = ProfileMode::Powersaver;
        self.snapshot.active_package = package.map(str::to_string);

        if self.config.battery_saver_60hz {
            self.display.lock_60hz(self.dry_run);
        } else {
            self.display.restore(self.dry_run);
        }
        if let Some(pkg) = package {
            if self.device.effective_sdk() >= 31 {
                let _ = run_cmd("cmd", &["game", "mode", "battery", pkg], self.dry_run);
            }
        }
    }

    /// Resets only the previous game's per-package GameManager intervention/mode
    /// when switching directly from Game A to Game B (avoids freeze/unfreeze & display thrashing).
    pub fn reset_active_game_only(&mut self) {
        let api = self.device.effective_sdk();
        if let Some(pkg) = self.snapshot.intervention_pkg.take() {
            if api >= 33 {
                let _ = run_cmd("cmd", &["game", "reset", &pkg], self.dry_run);
            }
        }
        if let Some(pkg) = self.snapshot.active_package.take() {
            if api >= 31 {
                let _ = run_cmd("cmd", &["game", "mode", "standard", &pkg], self.dry_run);
            }
        }
        if self.snapshot.long_press_captured {
            restore_opt_setting(
                "secure",
                "long_press_timeout",
                self.snapshot.long_press_timeout.take(),
                self.dry_run,
            );
            self.snapshot.long_press_captured = false;
        }
    }

    pub fn apply_balanced(&mut self) {
        self.restore_gaming_only();
        self.display.restore(self.dry_run);
        self.mode = ProfileMode::Balanced;
        println!("[profile:Balanced] Restored balanced state");
    }

    /// Safety guard for manual override when the screen turns off: releases PowerHAL fixed-perf
    /// so the device never overheats in a pocket while keeping manual mode active.
    pub fn pause_fixed_perf_for_screen_off(&mut self) {
        if self.snapshot.fixed_perf_applied {
            let _ = run_cmd(
                "cmd",
                &["power", "set-fixed-performance-mode-enabled", "false"],
                self.dry_run,
            );
            self.snapshot.fixed_perf_applied = false;
            println!("[screen] Manual override + Screen OFF -> paused PowerHAL fixed-perf");
        }
    }

    /// Re-enables PowerHAL fixed-perf when waking back into an active manual Gaming session.
    pub fn resume_fixed_perf_after_screen_on(&mut self) {
        if self.mode == ProfileMode::Gaming
            && !self.snapshot.fixed_perf_applied
            && !self.snapshot.active_rule_lite
            && !self.thermal_backed_off
            && self.config.fixed_perf_mode
            && self.device.effective_sdk() >= 30
            && run_cmd(
                "cmd",
                &["power", "set-fixed-performance-mode-enabled", "true"],
                self.dry_run,
            )
            .is_ok()
        {
            self.snapshot.fixed_perf_applied = true;
            println!("[screen] Manual override + Screen ON -> resumed PowerHAL fixed-perf");
        }
    }

    fn restore_gaming_only(&mut self) {
        let api = self.device.effective_sdk();

        // Always unsuspend any apps frozen during gaming so they launch cleanly
        self.freezer.unfreeze_all(self.dry_run);
        self.notify_audio_game_state(false, None);

        if let Some(pkg) = self.snapshot.intervention_pkg.take() {
            if api >= 33 {
                let _ = run_cmd("cmd", &["game", "reset", &pkg], self.dry_run);
            }
        }

        if let Some(pkg) = self.snapshot.active_package.take() {
            if api >= 31 {
                let _ = run_cmd("cmd", &["game", "mode", "standard", &pkg], self.dry_run);
            }
        }

        if self.snapshot.dnd_enabled_by_us {
            let _ = run_cmd("cmd", &["notification", "set_dnd", "off"], self.dry_run);
            self.snapshot.dnd_enabled_by_us = false;
        }

        if self.snapshot.netpolicy_restricted_by_us {
            let _ = run_cmd("cmd", &["netpolicy", "set", "restrict-background", "false"], self.dry_run);
            if !self.dry_run {
                let _ = fs::remove_file(NETPOLICY_BACKUP_FILE);
            }
            self.snapshot.netpolicy_restricted_by_us = false;
        }

        if self.snapshot.fixed_perf_applied {
            let _ = run_cmd(
                "cmd",
                &["power", "set-fixed-performance-mode-enabled", "false"],
                self.dry_run,
            );
            self.snapshot.fixed_perf_applied = false;
        }

        if self.snapshot.long_press_captured {
            restore_opt_setting(
                "secure",
                "long_press_timeout",
                self.snapshot.long_press_timeout.take(),
                self.dry_run,
            );
            self.snapshot.long_press_captured = false;
        }

        if self.snapshot.anim_captured {
            restore_opt_setting(
                "global",
                "window_animation_scale",
                self.snapshot.window_anim.take(),
                self.dry_run,
            );
            restore_opt_setting(
                "global",
                "transition_animation_scale",
                self.snapshot.transition_anim.take(),
                self.dry_run,
            );
            restore_opt_setting(
                "global",
                "animator_duration_scale",
                self.snapshot.animator_scale.take(),
                self.dry_run,
            );
            self.snapshot.anim_captured = false;
        }

        self.snapshot.active_rule_lite = false;
        self.thermal_backed_off = false;
        self.thermal_stage = 0;
        self.last_fps = None;
        self.last_jank_pct = None;
        self.last_p95_ms = None;
        self.last_frame_source = None;
    }

    fn apply_game_intervention_cmd(&self, package: &str, rule: &AppRule) -> bool {
        let effective_fps = rule.fps.or_else(|| {
            if self.config.force_refresh_rate && self.display.max_hz > 60 {
                Some(self.display.max_hz)
            } else {
                None
            }
        });
        if effective_fps.is_none() && rule.downscale.is_none() {
            return false;
        }
        let mut owned_args: Vec<String> = vec![
            "game".to_string(),
            "set".to_string(),
            "--mode".to_string(),
            "performance".to_string(),
        ];
        if let Some(fps) = effective_fps {
            let clamped = fps.min(self.display.max_hz.max(60));
            owned_args.push("--fps".to_string());
            owned_args.push(clamped.to_string());
        }
        if let Some(ratio) = rule.downscale {
            if (0.3..=1.0).contains(&ratio) {
                owned_args.push("--downscale".to_string());
                owned_args.push(format!("{:.2}", ratio));
            }
        }
        owned_args.push(package.to_string());

        let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();
        match run_cmd("cmd", &arg_refs, self.dry_run) {
            Ok(_) => {
                println!("[profile:Gaming] Game intervention applied for {}", package);
                true
            }
            Err(e) => {
                println!("[warn] Game intervention skipped: {}", e);
                false
            }
        }
    }

    fn apply_game_intervention(&mut self, package: &str, rule: &AppRule) {
        if self.apply_game_intervention_cmd(package, rule) {
            // Only mark for automatic reset on exit if it was a temporary auto-FPS intervention;
            // explicit per-game user downscale/fps settings persist until removed.
            if rule.fps.is_none() && rule.downscale.is_none() {
                self.snapshot.intervention_pkg = Some(package.to_string());
            }
        }
    }

    /// Two-stage Smart Thermal Guard:
    /// - Stage 1 (`cutoff - 2°C`, default 43°C, or thermal level >= 2): disables PowerHAL fixed-perf (Lite).
    /// - Stage 2 (`cutoff + 1°C`, default 46°C, or thermal level >= backoff): steps down display Hz (120->90/60Hz)
    ///   to prevent sudden OEM hard throttling from 60fps down to 25fps.
    /// - Recovery (`cutoff - 4°C`, default 41°C, and level <= 1): cleanly restores Hz and PowerHAL.
    pub fn handle_thermal_guard(&mut self, thermal_level: Option<u32>, battery_temp_c: Option<f32>) {
        if !self.config.thermal_guard || self.mode != ProfileMode::Gaming {
            return;
        }
        if thermal_level.is_none() && battery_temp_c.is_none() {
            return;
        }
        let cutoff = self.config.battery_temp_cutoff_c;
        let stage2_hot = thermal_level
            .map(|l| l >= self.config.thermal_backoff_level)
            .unwrap_or(false)
            || battery_temp_c.map(|t| t >= cutoff + 1.0).unwrap_or(false);
        let stage1_hot = stage2_hot
            || thermal_level.map(|l| l >= 2).unwrap_or(false)
            || battery_temp_c.map(|t| t >= cutoff - 2.0).unwrap_or(false);

        if stage2_hot && self.thermal_stage < 2 {
            println!(
                "[thermal] Stage 2 hit (level={:?}, bat={:?}°C >= {:.1}°C): Lite + Hz step-down",
                thermal_level,
                battery_temp_c,
                cutoff + 1.0
            );
            if self.snapshot.fixed_perf_applied {
                let _ = run_cmd(
                    "cmd",
                    &["power", "set-fixed-performance-mode-enabled", "false"],
                    self.dry_run,
                );
                self.snapshot.fixed_perf_applied = false;
            }
            if self.config.force_refresh_rate && self.display.max_hz > 60 {
                let step_hz = self.display.best_step_down_hz();
                self.display.force_refresh_target(step_hz, self.dry_run);
            }
            self.thermal_stage = 2;
            self.thermal_backed_off = true;
        } else if stage1_hot && self.thermal_stage == 0 {
            println!(
                "[thermal] Stage 1 hit (level={:?}, bat={:?}°C >= {:.1}°C): backing off PowerHAL -> Lite",
                thermal_level,
                battery_temp_c,
                cutoff - 2.0
            );
            if self.snapshot.fixed_perf_applied {
                let _ = run_cmd(
                    "cmd",
                    &["power", "set-fixed-performance-mode-enabled", "false"],
                    self.dry_run,
                );
                self.snapshot.fixed_perf_applied = false;
            }
            self.thermal_stage = 1;
            self.thermal_backed_off = true;
        } else if self.thermal_stage > 0 {
            let level_cool = thermal_level.map(|l| l <= 1).unwrap_or(true);
            let temp_cool = battery_temp_c
                .map(|t| t <= cutoff - 4.0)
                .unwrap_or(true);
            if level_cool && temp_cool {
                println!(
                    "[thermal] Cooled down (level={:?}, bat={:?}°C), restoring full Gaming profile",
                    thermal_level, battery_temp_c
                );
                if self.thermal_stage >= 2 && self.config.force_refresh_rate {
                    let target_hz = self
                        .snapshot
                        .active_package
                        .as_deref()
                        .and_then(|p| self.config.app_rules.get(p))
                        .and_then(|r| r.fps)
                        .unwrap_or(self.display.max_hz);
                    self.display.force_refresh_target(target_hz, self.dry_run);
                }
                if !self.snapshot.active_rule_lite
                    && self.config.fixed_perf_mode
                    && self.device.effective_sdk() >= 30
                    && run_cmd(
                        "cmd",
                        &["power", "set-fixed-performance-mode-enabled", "true"],
                        self.dry_run,
                    )
                    .is_ok()
                {
                    self.snapshot.fixed_perf_applied = true;
                }
                self.thermal_stage = 0;
                self.thermal_backed_off = false;
            }
        }
    }

    /// Reads real 3D frame-time & FPS telemetry for the active game:
    /// 1) Primary: `dumpsys SurfaceFlinger --latency <layer>` (works for Vulkan & OpenGL ES SurfaceView games)
    /// 2) Fallback: `dumpsys gfxinfo <pkg>` (works for 2D HWUI games/apps)
    pub fn refresh_gfxinfo_telemetry(&mut self) {
        if self.dry_run || self.mode != ProfileMode::Gaming {
            self.last_fps = None;
            self.last_jank_pct = None;
            self.last_p95_ms = None;
            self.last_frame_source = None;
            return;
        }
        let pkg = match self.snapshot.active_package.as_deref() {
            Some(p) => p.to_string(),
            None => {
                self.last_fps = None;
                self.last_jank_pct = None;
                self.last_p95_ms = None;
                self.last_frame_source = None;
                return;
            }
        };

        if let Some((fps, jank, p95)) = probe_surfaceflinger_latency(&pkg) {
            self.last_fps = Some(fps);
            self.last_jank_pct = Some(jank);
            self.last_p95_ms = Some(p95);
            self.last_frame_source = Some("SF");
            return;
        }

        let out = match run_cmd("dumpsys", &["gfxinfo", &pkg], false) {
            Ok(s) => s,
            Err(_) => return,
        };
        let mut total_frames: u64 = 0;
        let mut jank: Option<f32> = None;
        let mut p95: Option<u32> = None;
        for line in out.lines() {
            let t = line.trim();
            if total_frames == 0 && t.starts_with("Total frames rendered:") {
                if let Some(rest) = t.strip_prefix("Total frames rendered:") {
                    total_frames = rest.trim().parse::<u64>().unwrap_or(0);
                }
            } else if jank.is_none() && t.starts_with("Janky frames:") {
                if let (Some(l), Some(r)) = (t.find('('), t.find("%)")) {
                    if r > l + 1 {
                        jank = t[l + 1..r].trim().parse::<f32>().ok();
                    }
                }
            } else if p95.is_none() && t.starts_with("95th percentile:") {
                if let Some(rest) = t.strip_prefix("95th percentile:") {
                    let num = rest.trim().trim_end_matches("ms").trim();
                    p95 = num.parse::<u32>().ok();
                }
            }
            if total_frames > 0 && jank.is_some() && p95.is_some() {
                break;
            }
        }
        if total_frames > 0 {
            self.last_fps = None;
            self.last_jank_pct = jank;
            self.last_p95_ms = p95;
            self.last_frame_source = Some("HWUI");
        } else {
            self.last_fps = None;
            self.last_jank_pct = None;
            self.last_p95_ms = None;
            self.last_frame_source = None;
        }
    }
}

fn restore_opt_setting(ns: &str, key: &str, val: Option<String>, dry_run: bool) {
    match val {
        Some(v) => {
            let _ = settings_put(ns, key, &v, dry_run);
        }
        None => {
            let _ = settings_delete(ns, key, dry_run);
        }
    }
}

/// Zero-fork `/proc/meminfo` check returning `Some((avail_mb, total_mb))` only when
/// available RAM is genuinely tight (< 1536 MB or < 25% of total RAM).
fn low_ram_pressure_mb() -> Option<(u64, u64)> {
    let content = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total_kb: u64 = 0;
    let mut avail_kb: u64 = 0;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next()?.parse().ok()?;
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next()?.parse().ok()?;
        }
        if total_kb > 0 && avail_kb > 0 {
            break;
        }
    }
    if total_kb == 0 {
        return None;
    }
    let avail_mb = avail_kb / 1024;
    let total_mb = total_kb / 1024;
    if avail_mb < 1536 || avail_mb.saturating_mul(100) < total_mb.saturating_mul(25) {
        Some((avail_mb, total_mb))
    } else {
        None
    }
}

/// Lists installed third-party packages for `--user 0` (restored for driver pool & WebUI).
pub fn list_installed_third_party_pkgs(dry_run: bool) -> HashSet<String> {
    let mut set = HashSet::new();
    if dry_run {
        return set;
    }
    if let Ok(out) = run_cmd("pm", &["list", "packages", "-3", "--user", "0"], false) {
        for line in out.lines() {
            if let Some(pkg) = line.trim().strip_prefix("package:") {
                let clean = pkg.trim();
                if !clean.is_empty() && clean.contains('.') {
                    set.insert(clean.to_string());
                }
            }
        }
    }
    set
}

fn load_or_create_setting_backup(
    backup_file: &str,
    ns: &str,
    key: &str,
    dry_run: bool,
) -> Option<String> {
    if !dry_run && Path::new(backup_file).exists() {
        let raw = fs::read_to_string(backup_file).unwrap_or_default();
        let trimmed = raw.trim();
        return if trimmed.is_empty() || trimmed == NULL_SENTINEL {
            None
        } else {
            Some(trimmed.to_string())
        };
    }
    let current = settings_get(ns, key);
    if !dry_run {
        if let Some(parent) = Path::new(backup_file).parent() {
            let _ = fs::create_dir_all(parent);
        }
        let to_store = current.as_deref().unwrap_or(NULL_SENTINEL);
        let _ = fs::write(backup_file, to_store);
    }
    current
}

fn restore_setting_from_backup(backup_file: &str, ns: &str, key: &str, dry_run: bool) {
    if dry_run {
        return;
    }
    if !Path::new(backup_file).exists() {
        return;
    }
    let raw = fs::read_to_string(backup_file).unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == NULL_SENTINEL {
        let _ = settings_delete(ns, key, false);
    } else {
        let _ = settings_put(ns, key, trimmed, false);
    }
    let _ = fs::remove_file(backup_file);
}

fn load_or_create_driver_backup(dry_run: bool) -> Option<String> {
    load_or_create_setting_backup(
        DRIVER_BACKUP_FILE,
        "global",
        "updatable_driver_production_opt_in_apps",
        dry_run,
    )
}

fn restore_driver_opt_in_from_backup(dry_run: bool) {
    restore_setting_from_backup(
        DRIVER_BACKUP_FILE,
        "global",
        "updatable_driver_production_opt_in_apps",
        dry_run,
    );
}

fn restore_angle_from_backup(dry_run: bool) {
    restore_setting_from_backup(
        ANGLE_PKGS_BACKUP_FILE,
        "global",
        "angle_gl_driver_selection_pkgs",
        dry_run,
    );
    restore_setting_from_backup(
        ANGLE_VALS_BACKUP_FILE,
        "global",
        "angle_gl_driver_selection_values",
        dry_run,
    );
}

/// Sends a non-destructive `RUNNING_LOW` memory trim hint to up to 8 running background
/// third-party apps before launching a game so caches release smoothly without cold-kill stutters.
fn trim_background_apps_memory(
    active_game: Option<&str>,
    exclude: &[String],
    running: &[String],
    dry_run: bool,
) {
    if dry_run {
        return;
    }
    let exclude_set: HashSet<&str> = exclude.iter().map(String::as_str).collect();
    let mut trimmed = 0usize;
    for pkg in running {
        if trimmed >= 8 {
            break;
        }
        if Some(pkg.as_str()) == active_game
            || AppFreezer::is_protected(&pkg)
            || exclude_set.contains(pkg.as_str())
        {
            continue;
        }
        let _ = run_cmd("am", &["send-trim-memory", &pkg, "RUNNING_LOW"], false);
        trimmed += 1;
    }
}

/// Probes real 3D Vulkan/OpenGL ES frame pacing via `dumpsys SurfaceFlinger --latency <layer>`.
/// Returns `Some((avg_fps, jank_pct, p95_ms))` when >= 5 valid consecutive frames are present.
fn probe_surfaceflinger_latency(pkg: &str) -> Option<(u32, f32, u32)> {
    let layers_out = run_cmd("dumpsys", &["SurfaceFlinger", "--list"], false).ok()?;
    let mut primary_layers: Vec<String> = Vec::new();
    let mut fallback_layers: Vec<String> = Vec::new();
    for line in layers_out.lines() {
        let l = line.trim();
        if !l.contains(pkg) {
            continue;
        }
        if l.contains("SurfaceView") || l.contains("BLAST") {
            if !l.starts_with("Background for ") {
                primary_layers.push(l.to_string());
            } else {
                fallback_layers.push(l.to_string());
            }
        } else {
            fallback_layers.push(l.to_string());
        }
    }
    primary_layers.extend(fallback_layers);
    for layer in primary_layers.into_iter().take(6) {
        if let Some(res) = probe_single_sf_layer(&layer) {
            return Some(res);
        }
    }
    None
}

fn probe_single_sf_layer(layer: &str) -> Option<(u32, f32, u32)> {
    let latency_out = run_cmd("dumpsys", &["SurfaceFlinger", "--latency", layer], false).ok()?;
    let mut lines = latency_out.lines();
    let refresh_ns = lines.next()?.trim().parse::<u64>().ok()?;
    if refresh_ns == 0 {
        return None;
    }
    let refresh_ms = (refresh_ns as f64 / 1_000_000.0).clamp(4.0, 34.0);
    let jank_threshold_ms = (refresh_ms * 1.5).max(12.5);

    let mut present_ts: Vec<u64> = Vec::new();
    for line in lines {
        let mut cols = line.split_whitespace();
        let _desired = cols.next();
        let actual = match cols.next().and_then(|s| s.parse::<u64>().ok()) {
            Some(v) => v,
            None => continue,
        };
        if actual == 0 || actual >= i64::MAX as u64 {
            continue;
        }
        present_ts.push(actual);
    }

    if present_ts.len() < 6 {
        return None;
    }

    let mut deltas_ms: Vec<f64> = Vec::new();
    for win in present_ts.windows(2) {
        if win[1] > win[0] {
            let dt = (win[1] - win[0]) as f64 / 1_000_000.0;
            if dt > 0.5 && dt < 250.0 {
                deltas_ms.push(dt);
            }
        }
    }

    if deltas_ms.len() < 5 {
        return None;
    }

    let sum_ms: f64 = deltas_ms.iter().sum();
    let avg_dt = sum_ms / deltas_ms.len() as f64;
    if avg_dt <= 0.1 {
        return None;
    }
    let avg_fps = (1000.0 / avg_dt).round().clamp(1.0, 240.0) as u32;

    let janky_count = deltas_ms.iter().filter(|&&d| d > jank_threshold_ms).count();
    let jank_pct = ((janky_count as f64 * 100.0) / deltas_ms.len() as f64) as f32;

    deltas_ms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p95_idx = ((deltas_ms.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(deltas_ms.len() - 1);
    let p95_ms = deltas_ms[p95_idx].round().clamp(1.0, 999.0) as u32;

    Some((avg_fps, jank_pct, p95_ms))
}
