use crate::config::Config;
use crate::profiles::{Optimizer, ProfileMode};
use crate::shell::{run_cmd, settings_get};
use crate::signals;
use crate::soc::{is_battery_saver_enabled, read_battery_telemetry, read_thermal_status};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

enum DaemonEvent {
    ForegroundApp(String),
    ScreenState(bool),
}

/// Event-driven daemon watching foreground activity switches AND screen-on/off via `logcat -b events`.
/// Supports live hot-reload of `app_profiles.conf`, accurate Keyguard lockscreen detection + unlock
/// recovery, auto-reconnect on `logd` reset, and full rollback on SIGTERM/SIGINT.
pub fn run_daemon(
    optimizer: Arc<Mutex<Optimizer>>,
    config_path: Option<PathBuf>,
) -> Result<(), String> {
    let (watched, mut debounce_ms) = optimizer
        .lock()
        .map(|o| (o.config.app_rules.len(), o.config.app_debounce_ms))
        .unwrap_or((0, 2000));

    println!(
        "[daemon] Watching {} app profile(s) + screen state (debounce={}ms, Android 13-17 Shizuku)...",
        watched, debounce_ms
    );

    if !is_device_locked() {
        if let Some(pkg) = detect_current_foreground_package() {
            if let Ok(mut opt) = optimizer.lock() {
                apply_rule_for_package(&mut opt, &pkg);
            }
        }
    }

    let mut redmagic_switch_state: Option<bool> = read_redmagic_switch();
    if let Some(sw_on) = redmagic_switch_state {
        println!(
            "[redmagic] Hardware Game Switch detected (active={})",
            sw_on
        );
        if sw_on {
            if let Ok(mut opt) = optimizer.lock() {
                opt.manual_override = true;
                opt.apply_gaming(None, None);
            }
        }
    }

    let mut debounce = Duration::from_millis(debounce_ms);
    let guard_interval = Duration::from_secs(15);
    let config_poll_interval = Duration::from_secs(2);
    let unlock_poll_interval = Duration::from_secs(1);
    let mut pending_pkg: Option<(String, Instant)> = None;
    let mut awaiting_unlock = false;
    let mut last_unlock_poll = Instant::now();
    let mut last_guard = Instant::now();
    let mut last_config_poll = Instant::now();
    let mut last_cfg_mtime: Option<SystemTime> = config_path
        .as_ref()
        .and_then(|p| fs::metadata(p).ok()?.modified().ok());

    'outer: while !signals::is_shutdown_requested() {
        let mut child = match Command::new("logcat")
            .args([
                "-b",
                "events",
                "-T",
                "1",
                "-v",
                "brief",
                "-s",
                "wm_set_resumed_activity",
                "wm_on_top_resumed_gained_called",
                "am_resumed_activity",
                "am_focused_activity",
                "power_screen_state",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[daemon] failed to spawn logcat ({}), retrying in 2s...", e);
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };

        let (tx, rx) = mpsc::channel::<DaemonEvent>();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line_res in reader.lines() {
                match line_res {
                    Ok(line) => {
                        if let Some(screen_on) = parse_screen_state_line(&line) {
                            if tx.send(DaemonEvent::ScreenState(screen_on)).is_err() {
                                break;
                            }
                        } else if let Some(pkg) = parse_package_from_event_line(&line) {
                            if tx.send(DaemonEvent::ForegroundApp(pkg)).is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        loop {
            if signals::is_shutdown_requested() {
                let _ = child.kill();
                let _ = child.wait();
                break 'outer;
            }

            let wait = if let Some((_, ts)) = &pending_pkg {
                debounce
                    .saturating_sub(ts.elapsed())
                    .min(Duration::from_millis(250))
            } else if awaiting_unlock {
                Duration::from_millis(400)
            } else {
                Duration::from_millis(500)
            };

            match rx.recv_timeout(wait) {
                Ok(DaemonEvent::ScreenState(is_on)) => {
                    pending_pkg = None;
                    if let Ok(mut opt) = optimizer.lock() {
                        opt.screen_on = is_on;
                        if !opt.manual_override {
                            if !is_on {
                                awaiting_unlock = false;
                                println!("[screen] Screen OFF -> applying SCREEN_OFF_PROFILE");
                                match opt.config.screen_off_profile {
                                    ProfileMode::Powersaver => opt.apply_powersaver(None),
                                    ProfileMode::Balanced => opt.apply_balanced(),
                                    ProfileMode::Gaming => {}
                                }
                            } else if is_device_locked() {
                                awaiting_unlock = true;
                                last_unlock_poll = Instant::now();
                                println!("[screen] Screen ON (lockscreen) -> waiting for unlock");
                            } else {
                                awaiting_unlock = false;
                                println!("[screen] Screen ON -> restoring active app profile");
                                if let Some(pkg) = detect_current_foreground_package() {
                                    apply_rule_for_package(&mut opt, &pkg);
                                } else {
                                    opt.apply_balanced();
                                }
                            }
                        } else if !is_on {
                            opt.pause_fixed_perf_for_screen_off();
                        } else {
                            opt.resume_fixed_perf_after_screen_on();
                        }
                    }
                }
                Ok(DaemonEvent::ForegroundApp(pkg)) => {
                    if !is_transient_overlay(&pkg) {
                        if awaiting_unlock && is_device_locked() {
                            continue;
                        }
                        awaiting_unlock = false;
                        if debounce_ms == 0 {
                            if let Ok(mut opt) = optimizer.lock() {
                                if opt.screen_on && !opt.manual_override {
                                    apply_rule_for_package(&mut opt, &pkg);
                                }
                            }
                        } else {
                            pending_pkg = Some((pkg, Instant::now()));
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if !signals::is_shutdown_requested() {
                        println!("[daemon] logcat stream disconnected, reconnecting in 1s...");
                        thread::sleep(Duration::from_secs(1));
                    }
                    break;
                }
            }

            // If woken on lockscreen, poll Keyguard once/sec so unlocking directly back into
            // an already-resumed game restores Gaming immediately even without a new wm_* event.
            if awaiting_unlock && last_unlock_poll.elapsed() >= unlock_poll_interval {
                last_unlock_poll = Instant::now();
                if !is_device_locked() {
                    awaiting_unlock = false;
                    println!("[screen] Unlocked -> restoring active app profile");
                    if let Ok(mut opt) = optimizer.lock() {
                        if opt.screen_on && !opt.manual_override {
                            if let Some(pkg) = detect_current_foreground_package() {
                                apply_rule_for_package(&mut opt, &pkg);
                            } else {
                                opt.apply_balanced();
                            }
                        }
                    }
                }
            }

            if let Some((pkg, ts)) = &pending_pkg {
                if ts.elapsed() >= debounce {
                    let target = pkg.clone();
                    pending_pkg = None;
                    if let Ok(mut opt) = optimizer.lock() {
                        if opt.screen_on && !opt.manual_override {
                            apply_rule_for_package(&mut opt, &target);
                        }
                    }
                }
            }

            // Hot-reload app_profiles.conf every 2s so external edits apply promptly
            if last_config_poll.elapsed() >= config_poll_interval {
                last_config_poll = Instant::now();
                if let Some(ref cfg_path) = config_path {
                    if let Ok(meta) = fs::metadata(cfg_path) {
                        if let Ok(mtime) = meta.modified() {
                            if last_cfg_mtime != Some(mtime) {
                                last_cfg_mtime = Some(mtime);
                                let is_self_write = optimizer
                                    .lock()
                                    .map(|o| o.last_self_write_mtime == Some(mtime))
                                    .unwrap_or(false);
                                if !is_self_write {
                                    if let Ok(new_cfg) = Config::load_from_file(cfg_path) {
                                        debounce_ms = new_cfg.app_debounce_ms;
                                        debounce = Duration::from_millis(debounce_ms);
                                        if let Ok(mut opt) = optimizer.lock() {
                                            println!(
                                                "[config] Hot-reloaded {:?} ({} rules, debounce={}ms)",
                                                cfg_path,
                                                new_cfg.app_rules.len(),
                                                debounce_ms
                                            );
                                            let prev_active_pkg = opt.snapshot.active_package.clone();
                                            let prev_profile = prev_active_pkg
                                                .as_deref()
                                                .and_then(|p| opt.config.app_rules.get(p))
                                                .map(|r| r.profile);
                                            opt.config = new_cfg;
                                            opt.sync_snapdragon_game_driver_pool();
                                            opt.sync_angle_driver_pool();
                                            if opt.screen_on && !opt.manual_override {
                                                if let Some(ref active_pkg) = prev_active_pkg {
                                                    let new_profile = opt
                                                        .config
                                                        .app_rules
                                                        .get(active_pkg)
                                                        .map(|r| r.profile);
                                                    if new_profile != prev_profile {
                                                        println!(
                                                            "[config] Active rule changed for {} ({:?} -> {:?}), re-applying",
                                                            active_pkg, prev_profile, new_profile
                                                        );
                                                        if prev_profile == Some(ProfileMode::Gaming)
                                                            || prev_profile == Some(ProfileMode::Powersaver)
                                                        {
                                                            opt.apply_balanced();
                                                        } else {
                                                            opt.snapshot.active_package = None;
                                                        }
                                                        apply_rule_for_package(&mut opt, active_pkg);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if last_guard.elapsed() >= guard_interval {
                if let Some(prev_sw) = redmagic_switch_state {
                    if let Some(cur_sw) = read_redmagic_switch() {
                        if cur_sw != prev_sw {
                            redmagic_switch_state = Some(cur_sw);
                            if let Ok(mut opt) = optimizer.lock() {
                                if cur_sw {
                                    println!("[redmagic] Hardware Game Switch ON -> Gaming");
                                    opt.manual_override = true;
                                    opt.apply_gaming(None, None);
                                } else {
                                    println!("[redmagic] Hardware Game Switch OFF -> Balanced");
                                    opt.manual_override = false;
                                    opt.apply_balanced();
                                }
                            }
                        }
                    }
                }
                if let Ok(mut opt) = optimizer.lock() {
                    run_periodic_guards(&mut opt);
                }
                last_guard = Instant::now();
            }
        }
    }

    println!("[daemon] Shutdown signal received, restoring balanced state...");
    if let Ok(mut opt) = optimizer.lock() {
        opt.manual_override = false;
        opt.shutdown_cleanup();
    }
    Ok(())
}

fn run_periodic_guards(opt: &mut Optimizer) {
    if !opt.screen_on {
        return;
    }
    let bat = read_battery_telemetry();
    let thermal = read_thermal_status();
    let saver_on = is_battery_saver_enabled();
    let bat_temp = bat.as_ref().and_then(|b| b.temp_c);
    let bat_level = bat.as_ref().map(|b| b.level);
    opt.update_telemetry_cache(thermal, bat, saver_on);

    if opt.mode == ProfileMode::Gaming {
        opt.handle_thermal_guard(thermal, bat_temp);
        opt.refresh_gfxinfo_telemetry();
        return;
    }

    if opt.manual_override {
        return;
    }

    let low_bat = bat_level
        .map(|lvl| lvl <= opt.config.powersaver_battery_pct)
        .unwrap_or(false);

    if saver_on || low_bat {
        opt.apply_powersaver(None);
    } else if opt.mode == ProfileMode::Powersaver && opt.snapshot.active_package.is_none() {
        opt.apply_balanced();
    }
}

fn apply_rule_for_package(optimizer: &mut Optimizer, pkg: &str) {
    if optimizer.snapshot.active_package.as_deref() == Some(pkg) {
        return;
    }

    if let Some(rule) = optimizer.config.app_rules.get(pkg).cloned() {
        match rule.profile {
            ProfileMode::Gaming => {
                if optimizer.mode == ProfileMode::Gaming {
                    optimizer.reset_active_game_only();
                } else if optimizer.snapshot.active_package.is_some() {
                    optimizer.apply_balanced();
                }
                optimizer.apply_gaming(Some(pkg), Some(&rule));
            }
            ProfileMode::Powersaver => {
                optimizer.apply_powersaver(Some(pkg));
            }
            ProfileMode::Balanced => {
                optimizer.apply_balanced();
            }
        }
    } else if optimizer.mode != optimizer.config.default_profile
        || optimizer.snapshot.active_package.is_some()
    {
        match optimizer.config.default_profile {
            ProfileMode::Balanced => optimizer.apply_balanced(),
            ProfileMode::Powersaver => optimizer.apply_powersaver(None),
            ProfileMode::Gaming => optimizer.apply_gaming(None, None),
        }
    }
}

/// Ignores short system/auth/billing/call overlays so they don't exit Gaming mode
/// or cause freeze/unfreeze thrashing mid-game.
fn is_transient_overlay(pkg: &str) -> bool {
    matches!(
        pkg,
        "com.android.systemui"
            | "com.google.android.inputmethod.latin"
            | "com.touchtype.swiftkey"
            | "ru.yandex.androidkeyboard"
            | "com.samsung.android.honeyboard"
            | "com.baidu.input"
            | "com.sohu.inputmethod.sogou"
            | "com.android.permissioncontroller"
            | "com.google.android.permissioncontroller"
            | "com.google.android.gms"
            | "com.google.android.play.games"
            | "com.android.vending"
            | "com.android.incallui"
            | "com.google.android.dialer"
            | "cn.nubia.gamelauncher"
            | "cn.nubia.gameassist"
            | "com.vivo.gamecube"
            | "com.vivo.game"
            | "com.miui.securitycenter"
            | "com.oplus.games"
            | "com.coloros.gamespace"
            | "com.samsung.android.game.gametools"
            | "com.asus.gamewidget"
            | "com.blackshark.sharkspace"
            | "com.zui.game.service"
    )
}

/// Reads the REDMAGIC / Nubia physical red game switch (`gcs_need_kill_game_launcher`:
/// "0" = ON, "1" = OFF). Returns `None` on non-REDMAGIC devices so polling is skipped.
fn read_redmagic_switch() -> Option<bool> {
    match settings_get("global", "gcs_need_kill_game_launcher").as_deref() {
        Some("0") => Some(true),
        Some("1") => Some(false),
        _ => None,
    }
}

/// Checks if Android Keyguard/Lockscreen is currently showing without false positives from
/// StatusBar or NavigationBar (`showing=true` is only trusted inside `KeyguardServiceDelegate`).
fn is_device_locked() -> bool {
    if let Ok(out) = run_cmd("dumpsys", &["window", "policy"], false) {
        let mut in_keyguard_block = false;
        let mut keyguard_indent: usize = 0;

        for line in out.lines() {
            let trimmed = line.trim();
            if trimmed.contains("mShowingLockscreen=true")
                || trimmed.contains("mDreamingLockscreen=true")
                || trimmed.contains("isStatusBarKeyguard=true")
            {
                return true;
            }
            let indent = line.len().saturating_sub(line.trim_start().len());
            if trimmed.starts_with("KeyguardServiceDelegate")
                || trimmed.starts_with("mKeyguardDelegate")
            {
                in_keyguard_block = true;
                keyguard_indent = indent;
                continue;
            }
            if in_keyguard_block {
                if !trimmed.is_empty() && indent <= keyguard_indent {
                    in_keyguard_block = false;
                } else if trimmed.contains("showing=true") {
                    return true;
                }
            }
        }
    }
    false
}

fn parse_screen_state_line(line: &str) -> Option<bool> {
    if !line.contains("power_screen_state") {
        return None;
    }
    let start = line.find('[')?;
    let rest = &line[start + 1..];
    let first = rest.split(',').next()?.trim();
    match first {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

pub fn parse_package_from_event_line(line: &str) -> Option<String> {
    let start = line.find('[')?;
    let end = line.rfind(']')?;
    if end <= start {
        return None;
    }
    let inner = &line[start + 1..end];
    for field in inner.split(',') {
        let token = field.trim();
        if let Some((pkg, _activity)) = token.split_once('/') {
            if is_valid_package_name(pkg) {
                return Some(pkg.to_string());
            }
        }
    }
    None
}

fn is_valid_package_name(s: &str) -> bool {
    !s.is_empty()
        && s.contains('.')
        && !s.contains(' ')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

fn extract_pkg_from_activity_line(line: &str) -> Option<String> {
    for word in line.split_whitespace() {
        if let Some((pkg, _)) = word.split_once('/') {
            let clean = pkg.trim_matches(|c: char| {
                !c.is_ascii_alphanumeric() && c != '.' && c != '_'
            });
            if is_valid_package_name(clean) {
                return Some(clean.to_string());
            }
        }
    }
    None
}

fn detect_current_foreground_package() -> Option<String> {
    let out = run_cmd("dumpsys", &["activity", "activities"], false).ok()?;
    // Pass 1: prefer topResumedActivity (accurate in split-screen / PiP / multi-display)
    for line in out.lines() {
        if line.contains("topResumedActivity") {
            if let Some(pkg) = extract_pkg_from_activity_line(line) {
                return Some(pkg);
            }
        }
    }
    // Pass 2: fallback to mResumedActivity / ResumedActivity:
    for line in out.lines() {
        if line.contains("mResumedActivity") || line.contains("ResumedActivity:") {
            if let Some(pkg) = extract_pkg_from_activity_line(line) {
                return Some(pkg);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_screen_state_line() {
        assert_eq!(parse_screen_state_line("I/power_screen_state( 123): [0,2,0,0,10]"), Some(false));
        assert_eq!(parse_screen_state_line("I/power_screen_state( 123): [1,0,0,0,15]"), Some(true));
        assert_eq!(parse_screen_state_line("I/am_focused_activity( 123): [0,com.foo/.Bar]"), None);
    }

    #[test]
    fn test_parse_package_from_event_line() {
        assert_eq!(
            parse_package_from_event_line("I/wm_set_resumed_activity( 100): [0,com.tencent.ig/com.epicgames.ue4.GameActivity,realStart]"),
            Some("com.tencent.ig".to_string())
        );
        assert_eq!(
            parse_package_from_event_line("I/wm_on_top_resumed_gained_called( 100): [12345,com.miHoYo.GenshinImpact/.MainActivity,topWhenResuming]"),
            Some("com.miHoYo.GenshinImpact".to_string())
        );
        assert_eq!(parse_package_from_event_line("malformed line"), None);
    }

    #[test]
    fn test_is_valid_package_name() {
        assert!(is_valid_package_name("com.tencent.ig"));
        assert!(is_valid_package_name("org.ppsspp.ppsspp_gold"));
        assert!(!is_valid_package_name("invalid"));
        assert!(!is_valid_package_name("com.bad pkg"));
        assert!(!is_valid_package_name(""));
    }
}
