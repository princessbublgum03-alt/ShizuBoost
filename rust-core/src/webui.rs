use crate::config::{AppRule, Config};
use crate::freezer::AppFreezer;
use crate::profiles::{list_installed_third_party_pkgs, Optimizer, ProfileMode};
use crate::soc::{
    is_battery_saver_enabled, read_battery_telemetry, read_thermal_status, thermal_label, SocVendor,
};
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

static CONFIG_IO_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static LAST_STATS_JSON: OnceLock<Mutex<String>> = OnceLock::new();

fn config_io_lock() -> &'static Mutex<()> {
    CONFIG_IO_LOCK.get_or_init(|| Mutex::new(()))
}

fn last_stats_cache() -> &'static Mutex<String> {
    LAST_STATS_JSON.get_or_init(|| Mutex::new(String::new()))
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

const MAX_CONCURRENT_CONNS: usize = 8;

/// Launches an offline Apple HIG + Google Material 3 minimalist dashboard on 127.0.0.1:<port>
/// with seamless `?embedded=1` APK mode, 1-tap Game Library + instant per-game optimization,
/// automatic Hail background app freezing + exclusions, live config toggles,
/// connection cap, full HTTP header read, socket timeouts, non-blocking Mutex snapshot,
/// and X-ShizuBoost CSRF protection.
pub fn spawn_webui_server(
    optimizer: Arc<Mutex<Optimizer>>,
    port: u16,
    config_path: Option<PathBuf>,
    session_token: Option<String>,
) {
    let addr = format!("127.0.0.1:{}", port);
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[webui] Failed to bind {}: {}", addr, e);
            return;
        }
    };
    println!("[webui] Minimalist Apple/Google UI running at http://{}", addr);

    let active_conns = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            if active_conns.load(Ordering::Relaxed) >= MAX_CONCURRENT_CONNS {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 31\r\nConnection: close\r\n\r\n{\\"ok\\":false,\\"error\\":\\"busy_max\\"}",
                );
                drop(stream);
                continue;
            }
            active_conns.fetch_add(1, Ordering::Relaxed);
            let opt = Arc::clone(&optimizer);
            let cfg_p = config_path.clone();
            let tok = session_token.clone();
            let counter = Arc::clone(&active_conns);
            thread::spawn(move || {
                handle_client(stream, opt, cfg_p.as_deref(), tok.as_deref());
                counter.fetch_sub(1, Ordering::Relaxed);
            });
        }
    });
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let mut header_end: Option<usize> = None;
    let mut content_len: usize = 0;

    while buf.len() < 70000 {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let hdr_str = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdr_str.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0).min(60000);
                                }
                            }
                        }
                    }
                }
                if let Some(hend) = header_end {
                    if buf.len() >= hend + content_len {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    if buf.is_empty() {
        return None;
    }
    let hend = header_end.unwrap_or(buf.len());
    let headers = String::from_utf8_lossy(&buf[..hend]).into_owned();
    let body_end = (hend + content_len).min(buf.len());
    let body = if hend < body_end {
        String::from_utf8_lossy(&buf[hend..body_end]).into_owned()
    } else {
        String::new()
    };
    Some((headers, body))
}

fn handle_client(
    mut stream: TcpStream,
    optimizer: Arc<Mutex<Optimizer>>,
    config_path: Option<&Path>,
    session_token: Option<&str>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let (req, req_body) = match read_http_request(&mut stream) {
        Some(r) => r,
        None => return,
    };
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or("/");

    if method == "POST" && !has_valid_auth(&req, session_token) {
        send_response(
            &mut stream,
            "403 Forbidden",
            "text/plain",
            "Unauthorized or missing X-ShizuBoost header",
        );
        return;
    }

    if method == "POST" {
        if let Some(rest) = path.strip_prefix("/api/toggle/") {
            if let Some((key, val_str)) = rest.split_once('/') {
                let enabled = val_str == "1" || val_str == "true";
                let ok = apply_live_toggle(&optimizer, config_path, key, enabled);
                let body = if ok {
                    r#"{"ok":true}"#
                } else {
                    r#"{"ok":false,"error":"unknown_key"}"#
                };
                send_response(&mut stream, "200 OK", "application/json", body);
                return;
            }
        }
        if let Some(raw_pkg) = path.strip_prefix("/api/games/add/") {
            let pkg = percent_decode(raw_pkg);
            let body = add_and_optimize_game(&optimizer, config_path, &pkg);
            send_response(&mut stream, "200 OK", "application/json", &body);
            return;
        }
        if let Some(raw_pkg) = path.strip_prefix("/api/games/remove/") {
            let pkg = percent_decode(raw_pkg);
            let ok = remove_game_rule(&optimizer, config_path, &pkg);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if path == "/api/config/import" {
            let ok = import_config_backup(&optimizer, config_path, &req_body);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false,"error":"invalid_config"}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if let Some(raw_renderer) = path.strip_prefix("/api/renderer/") {
            let renderer = percent_decode(raw_renderer);
            let ok = apply_live_renderer(&optimizer, config_path, &renderer);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false,"error":"invalid_renderer"}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if let Some(rest) = path.strip_prefix("/api/games/tune/") {
            let mut segs = rest.split('/');
            if let (Some(raw_pkg), Some(ds_str), Some(fps_str)) =
                (segs.next(), segs.next(), segs.next())
            {
                let pkg = percent_decode(raw_pkg);
                let ds_pct = ds_str.parse::<u32>().unwrap_or(100);
                let fps_val = fps_str.parse::<u32>().unwrap_or(0);
                let audio_str = percent_decode(segs.next().unwrap_or("auto"));
                let driver_str = percent_decode(segs.next().unwrap_or("default"));
                let ok = tune_game_rule(
                    &optimizer,
                    config_path,
                    &pkg,
                    ds_pct,
                    fps_val,
                    &audio_str,
                    &driver_str,
                );
                let body = if ok {
                    r#"{"ok":true}"#
                } else {
                    r#"{"ok":false}"#
                };
                send_response(&mut stream, "200 OK", "application/json", body);
                return;
            }
        }
        if let Some(raw_pkg) = path.strip_prefix("/api/games/launch/") {
            let pkg = percent_decode(raw_pkg);
            let ok = launch_and_boost_game(&optimizer, &pkg);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if let Some(raw_pkg) = path.strip_prefix("/api/freeze-exclude/add/") {
            let pkg = percent_decode(raw_pkg);
            let ok = modify_section_list(&optimizer, config_path, &pkg, true, true);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false,"error":"invalid"}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if let Some(raw_pkg) = path.strip_prefix("/api/freeze-exclude/remove/") {
            let pkg = percent_decode(raw_pkg);
            let ok = modify_section_list(&optimizer, config_path, &pkg, false, true);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if let Some(raw_pkg) = path.strip_prefix("/api/freeze-list/add/") {
            let pkg = percent_decode(raw_pkg);
            let ok = modify_section_list(&optimizer, config_path, &pkg, true, false);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false,"error":"invalid_or_protected"}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if let Some(raw_pkg) = path.strip_prefix("/api/freeze-list/remove/") {
            let pkg = percent_decode(raw_pkg);
            let ok = modify_section_list(&optimizer, config_path, &pkg, false, false);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
    }

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            send_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                DASHBOARD_HTML,
            );
        }
        ("GET", "/manifest.json") => {
            send_response(
                &mut stream,
                "200 OK",
                "application/manifest+json; charset=utf-8",
                MANIFEST_JSON,
            );
        }
        ("GET", "/icon.svg") => {
            send_response(&mut stream, "200 OK", "image/svg+xml", APP_ICON_SVG);
        }
        ("GET", "/api/stats") => {
            let json = build_stats_json(&optimizer);
            send_response(&mut stream, "200 OK", "application/json", &json);
        }
        ("GET", "/api/config/export") => {
            let content = config_path
                .and_then(|p| fs::read_to_string(p).ok())
                .unwrap_or_default();
            send_response(&mut stream, "200 OK", "text/plain; charset=utf-8", &content);
        }
        ("GET", "/api/installed-apps") => {
            let json = build_installed_apps_json(&optimizer);
            send_response(&mut stream, "200 OK", "application/json", &json);
        }
        ("POST", "/api/profile/gaming") => {
            if let Ok(mut opt) = optimizer.lock() {
                opt.manual_override = true;
                opt.apply_gaming(None, None);
            }
            send_response(
                &mut stream,
                "200 OK",
                "application/json",
                r#"{"ok":true,"mode":"Gaming"}"#,
            );
        }
        ("POST", "/api/profile/balanced") => {
            if let Ok(mut opt) = optimizer.lock() {
                opt.manual_override = false;
                opt.apply_balanced();
            }
            send_response(
                &mut stream,
                "200 OK",
                "application/json",
                r#"{"ok":true,"mode":"Balanced"}"#,
            );
        }
        ("POST", "/api/profile/powersaver") => {
            if let Ok(mut opt) = optimizer.lock() {
                opt.manual_override = true;
                opt.apply_powersaver(None);
            }
            send_response(
                &mut stream,
                "200 OK",
                "application/json",
                r#"{"ok":true,"mode":"Powersaver"}"#,
            );
        }
        ("POST", "/api/unfreeze") => {
            if let Ok(mut opt) = optimizer.lock() {
                let dry_run = opt.dry_run;
                opt.freezer.recover_leftover_frozen(dry_run);
            }
            send_response(
                &mut stream,
                "200 OK",
                "application/json",
                r#"{"ok":true,"unfrozen":true}"#,
            );
        }
        ("POST", "/api/art/cleanup") => {
            let (queued, cleaned) = if let Ok(opt) = optimizer.lock() {
                opt.run_art_maintenance()
            } else {
                (0, false)
            };
            let body = format!(r#"{{"ok":true,"queued":{},"cleaned":{}}}"#, queued, cleaned);
            send_response(&mut stream, "200 OK", "application/json", &body);
        }
        ("POST", "/api/clean") => {
            if let Ok(mut opt) = optimizer.lock() {
                let dry_run = opt.dry_run;
                opt.manual_override = false;
                opt.freezer.recover_leftover_frozen(dry_run);
                opt.apply_balanced();
            }
            send_response(
                &mut stream,
                "200 OK",
                "application/json",
                r#"{"ok":true,"cleaned":true}"#,
            );
        }
        _ => {
            send_response(&mut stream, "404 Not Found", "text/plain", "Not Found");
        }
    }
}

fn is_valid_pkg(pkg: &str) -> bool {
    let clean = pkg.trim();
    !clean.is_empty()
        && clean.contains('.')
        && clean
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

fn add_and_optimize_game(
    optimizer: &Arc<Mutex<Optimizer>>,
    config_path: Option<&Path>,
    raw_pkg: &str,
) -> String {
    let pkg = raw_pkg.trim();
    if !is_valid_pkg(pkg) || AppFreezer::is_protected(pkg) {
        return r#"{"ok":false,"error":"invalid_or_protected"}"#.to_string();
    }

    let steps = {
        let mut opt = match optimizer.lock() {
            Ok(g) => g,
            Err(_) => return r#"{"ok":false,"error":"lock"}"#.to_string(),
        };
        let rule = AppRule::gaming_default();
        opt.config.app_rules.insert(pkg.to_string(), rule);
        opt.config.freeze_during_game.retain(|p| p != pkg);
        opt.optimize_added_game(pkg)
    };

    if let Some(path) = config_path {
        persist_game_rule(path, pkg, true);
        record_self_write_mtime(optimizer, path);
    }

    let steps_json = steps
        .iter()
        .map(|s| format!("\"{}\"", s))
        .collect::<Vec<_>>()
        .join(",");
    format!(r#"{{"ok":true,"optimized":true,"steps":[{}]}}"#, steps_json)
}

fn is_plausible_config(content: &str) -> bool {
    const KNOWN_SECTIONS: &[&str] = &[
        "[general]",
        "[games]",
        "[apps]",
        "[freeze_during_game]",
        "[freeze]",
        "[freeze_exclude]",
        "[idle_background]",
    ];
    const KNOWN_KEYS: &[&str] = &[
        "default_profile",
        "screen_off_profile",
        "app_debounce_ms",
        "lite_mode",
        "dnd_on_game",
        "gms_gaming_idle",
        "oem_coop_mode",
        "snapdragon_game_driver",
        "auto_freeze_bg",
        "battery_temp_cutoff_c",
        "battery_temp_cutoff",
        "fixed_perf_mode",
        "cancel_bg_dexopt",
        "thermal_guard",
        "thermal_backoff_level",
        "disable_animations",
        "renderer",
        "force_refresh_rate",
        "battery_saver_60hz",
        "powersaver_battery_pct",
        "native_notifications",
        "webui_port",
    ];
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_lowercase();
        if KNOWN_SECTIONS.contains(&lower.as_str()) {
            return true;
        }
        if let Some((k, _)) = line.split_once('=') {
            let key = k.trim();
            if KNOWN_KEYS.contains(&key.to_lowercase().as_str()) || is_valid_pkg(key) {
                return true;
            }
        }
    }
    false
}

fn import_config_backup(
    optimizer: &Arc<Mutex<Optimizer>>,
    config_path: Option<&Path>,
    raw_content: &str,
) -> bool {
    let trimmed = raw_content.trim();
    if trimmed.is_empty() || trimmed.len() > 60000 || !is_plausible_config(trimmed) {
        return false;
    }
    let mut parsed = Config::parse(trimmed);
    if let Some(path) = config_path {
        if let Some(parent) = path.parent() {
            let gl = parent.join("gamelist.txt");
            if gl.exists() {
                parsed.merge_gamelist(&gl);
            }
        }
        let _io_guard = config_io_lock().lock().ok();
        atomic_write(path, &format!("{}\n", trimmed));
        record_self_write_mtime(optimizer, path);
    }
    if let Ok(mut opt) = optimizer.lock() {
        opt.config = parsed;
        opt.sync_snapdragon_game_driver_pool();
        opt.sync_angle_driver_pool();
        return true;
    }
    false
}

fn tune_game_rule(
    optimizer: &Arc<Mutex<Optimizer>>,
    config_path: Option<&Path>,
    raw_pkg: &str,
    downscale_pct: u32,
    fps_val: u32,
    audio_str: &str,
    driver_str: &str,
) -> bool {
    let pkg = raw_pkg.trim();
    if !is_valid_pkg(pkg) || AppFreezer::is_protected(pkg) {
        return false;
    }

    let downscale = if (50..100).contains(&downscale_pct) {
        Some(downscale_pct as f32 / 100.0)
    } else {
        None
    };
    let fps = if (30..=240).contains(&fps_val) {
        Some(fps_val)
    } else {
        None
    };
    let audio_preset = match audio_str.trim().to_lowercase().as_str() {
        "footsteps" => Some("footsteps".to_string()),
        "bass" => Some("bass".to_string()),
        "clarity" => Some("clarity".to_string()),
        "off" => Some("off".to_string()),
        _ => None,
    };
    let gl_driver = match driver_str.trim().to_lowercase().as_str() {
        "angle" => Some("angle".to_string()),
        "native" => Some("native".to_string()),
        _ => None,
    };

    let updated_rule = {
        let mut opt = match optimizer.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let entry = opt
            .config
            .app_rules
            .entry(pkg.to_string())
            .or_insert_with(AppRule::gaming_default);
        entry.profile = ProfileMode::Gaming;
        entry.downscale = downscale;
        entry.fps = fps;
        entry.audio_preset = audio_preset;
        entry.gl_driver = gl_driver;
        let cloned = entry.clone();
        opt.tune_game_intervention(pkg, &cloned);
        cloned
    };

    if let Some(path) = config_path {
        persist_game_rule_full(path, pkg, Some(&updated_rule));
        record_self_write_mtime(optimizer, path);
    }
    true
}

fn remove_game_rule(
    optimizer: &Arc<Mutex<Optimizer>>,
    config_path: Option<&Path>,
    raw_pkg: &str,
) -> bool {
    let pkg = raw_pkg.trim();
    if !is_valid_pkg(pkg) {
        return false;
    }

    if let Ok(mut opt) = optimizer.lock() {
        opt.config.app_rules.remove(pkg);
        opt.reset_removed_game(pkg);
    } else {
        return false;
    }

    if let Some(path) = config_path {
        persist_game_rule(path, pkg, false);
        record_self_write_mtime(optimizer, path);
    }
    true
}

fn launch_and_boost_game(optimizer: &Arc<Mutex<Optimizer>>, raw_pkg: &str) -> bool {
    let pkg = raw_pkg.trim();
    if !is_valid_pkg(pkg) {
        return false;
    }
    if let Ok(mut opt) = optimizer.lock() {
        let rule = opt
            .config
            .app_rules
            .get(pkg)
            .cloned()
            .unwrap_or_else(AppRule::gaming_default);
        let dry_run = opt.dry_run;
        opt.manual_override = false;
        opt.apply_gaming(Some(pkg), Some(&rule));
        opt.freezer.safe_launch(pkg, dry_run);
        true
    } else {
        false
    }
}

fn build_installed_apps_json(optimizer: &Arc<Mutex<Optimizer>>) -> String {
    let (dry_run, gaming_rules, exclude_set) = {
        let opt = match optimizer.lock() {
            Ok(g) => g,
            Err(_) => return r#"{"apps":[]}"#.to_string(),
        };
        let games: std::collections::HashMap<String, (u32, u32, String, String)> = opt
            .config
            .app_rules
            .iter()
            .filter(|(_, r)| r.profile == ProfileMode::Gaming)
            .map(|(k, r)| {
                let ds = r.downscale.map(|d| (d * 100.0).round() as u32).unwrap_or(100);
                let fps = r.fps.unwrap_or(0);
                let audio = r.audio_preset.clone().unwrap_or_else(|| "auto".to_string());
                let drv = r.gl_driver.clone().unwrap_or_else(|| "default".to_string());
                (k.clone(), (ds, fps, audio, drv))
            })
            .collect();
        let excl: HashSet<String> = opt.config.freeze_exclude.iter().cloned().collect();
        (opt.dry_run, games, excl)
    };

    let installed = list_installed_third_party_pkgs(dry_run);
    let mut list: Vec<String> = installed
        .into_iter()
        .filter(|p| !AppFreezer::is_protected(p))
        .collect();
    list.sort_unstable();

    let items: Vec<String> = list
        .iter()
        .map(|p| {
            let (is_game, ds, fps, audio, drv) = match gaming_rules.get(p) {
                Some((d, f, a, g)) => (true, *d, *f, a.as_str(), g.as_str()),
                None => (false, 100, 0, "auto", "default"),
            };
            format!(
                r#"{{"pkg":"{}","is_game":{},"excluded":{},"downscale":{},"fps":{},"audio":"{}","driver":"{}"}}"#,
                escape_json(p),
                is_game,
                exclude_set.contains(p),
                ds,
                fps,
                escape_json(audio),
                escape_json(drv)
            )
        })
        .collect();
    format!(r#"{{"apps":[{}]}}"#, items.join(","))
}

fn apply_live_toggle(
    optimizer: &Arc<Mutex<Optimizer>>,
    config_path: Option<&Path>,
    key: &str,
    enabled: bool,
) -> bool {
    let mut updated = true;
    if let Ok(mut opt) = optimizer.lock() {
        match key {
            "auto_freeze_bg" => opt.config.auto_freeze_bg = enabled,
            "lite_mode" => opt.config.lite_mode = enabled,
            "dnd_on_game" => opt.config.dnd_on_game = enabled,
            "gms_gaming_idle" => opt.config.gms_gaming_idle = enabled,
            "oem_coop_mode" => opt.config.oem_coop_mode = enabled,
            "snapdragon_game_driver" => {
                opt.config.snapdragon_game_driver = enabled;
                opt.sync_snapdragon_game_driver_pool();
            }
            "thermal_guard" => opt.config.thermal_guard = enabled,
            "disable_animations" => opt.config.disable_animations = enabled,
            "force_refresh_rate" => opt.config.force_refresh_rate = enabled,
            "battery_saver_60hz" => opt.config.battery_saver_60hz = enabled,
            _ => updated = false,
        }
    } else {
        return false;
    }

    if updated {
        if let Some(path) = config_path {
            persist_bool_key(path, key, enabled);
            record_self_write_mtime(optimizer, path);
        }
    }
    updated
}

fn apply_live_renderer(
    optimizer: &Arc<Mutex<Optimizer>>,
    config_path: Option<&Path>,
    raw_renderer: &str,
) -> bool {
    let norm = raw_renderer.trim().to_lowercase();
    let ok = if let Ok(mut opt) = optimizer.lock() {
        opt.apply_hwui_renderer(&norm)
    } else {
        return false;
    };
    if ok {
        if let Some(path) = config_path {
            persist_string_key(path, "renderer", &norm);
            record_self_write_mtime(optimizer, path);
        }
    }
    ok
}

fn persist_string_key(path: &Path, key: &str, val: &str) {
    let _io_guard = config_io_lock().lock().ok();
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut found = false;
    let mut out_lines: Vec<String> = Vec::new();

    for line in content.lines() {
        let stripped = line.trim();
        if !stripped.starts_with('#') {
            if let Some((k, _)) = stripped.split_once('=') {
                if k.trim().eq_ignore_ascii_case(key) {
                    out_lines.push(format!("{}={}", key, val));
                    found = true;
                    continue;
                }
            }
        }
        out_lines.push(line.to_string());
    }
    if !found {
        let insert_idx = out_lines
            .iter()
            .position(|l| l.trim().eq_ignore_ascii_case("[general]"))
            .map(|i| i + 1)
            .unwrap_or(0);
        out_lines.insert(insert_idx, format!("{}={}", key, val));
    }
    atomic_write(path, &format!("{}\n", out_lines.join("\n")));
}

fn persist_bool_key(path: &Path, key: &str, enabled: bool) {
    let _io_guard = config_io_lock().lock().ok();
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return,
    };
    let val = if enabled { "true" } else { "false" };
    let mut found = false;
    let mut out_lines: Vec<String> = Vec::new();

    for line in content.lines() {
        let stripped = line.trim();
        if !stripped.starts_with('#') {
            if let Some((k, _)) = stripped.split_once('=') {
                if k.trim().eq_ignore_ascii_case(key) {
                    out_lines.push(format!("{}={}", key, val));
                    found = true;
                    continue;
                }
            }
        }
        out_lines.push(line.to_string());
    }
    if !found {
        let insert_idx = out_lines
            .iter()
            .position(|l| l.trim().eq_ignore_ascii_case("[general]"))
            .map(|i| i + 1)
            .unwrap_or(0);
        out_lines.insert(insert_idx, format!("{}={}", key, val));
    }
    atomic_write(path, &format!("{}\n", out_lines.join("\n")));
}

fn format_game_rule_line(pkg: &str, rule: &AppRule) -> String {
    let mut parts = vec!["performance".to_string()];
    if let Some(fps) = rule.fps {
        parts.push(format!("fps={}", fps));
    }
    if let Some(ds) = rule.downscale {
        parts.push(format!("downscale={:.2}", ds));
    }
    if rule.touch_game {
        parts.push("touch=game".to_string());
    }
    if let Some(lite) = rule.lite_mode {
        parts.push(format!("lite={}", if lite { 1 } else { 0 }));
    }
    if let Some(ref audio) = rule.audio_preset {
        parts.push(format!("audio={}", audio));
    }
    if let Some(ref drv) = rule.gl_driver {
        parts.push(format!("driver={}", drv));
    }
    format!("{}={}", pkg, parts.join(";"))
}

fn persist_game_rule(path: &Path, pkg: &str, add: bool) {
    let default_rule = AppRule::gaming_default();
    persist_game_rule_full(path, pkg, if add { Some(&default_rule) } else { None });
}

fn persist_game_rule_full(path: &Path, pkg: &str, rule: Option<&AppRule>) {
    let _io_guard = config_io_lock().lock().ok();
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return,
    };
    let add = rule.is_some();
    let rule_line = rule.map(|r| format_game_rule_line(pkg, r));
    let mut out_lines: Vec<String> = Vec::new();
    let mut replaced = false;
    let mut section = String::from("general");

    for line in content.lines() {
        let stripped = line.trim();
        if stripped.starts_with('[') && stripped.ends_with(']') {
            section = stripped[1..stripped.len() - 1].trim().to_lowercase();
            out_lines.push(line.to_string());
            continue;
        }
        if !stripped.starts_with('#') {
            if let Some((k, _)) = stripped.split_once('=') {
                if k.trim() == pkg {
                    if let Some(ref rl) = rule_line {
                        if !replaced {
                            out_lines.push(rl.clone());
                            replaced = true;
                        }
                    }
                    continue;
                }
            } else if matches!(section.as_str(), "games" | "apps") && stripped == pkg {
                continue;
            }
        }
        out_lines.push(line.to_string());
    }

    if let Some(rl) = rule_line {
        if !replaced {
            let insert_idx = out_lines
                .iter()
                .position(|l| {
                    let t = l.trim();
                    t.starts_with('[') && t.ends_with(']')
                })
                .unwrap_or(out_lines.len());
            out_lines.insert(insert_idx, rl);
        }
    }
    atomic_write(path, &format!("{}\n", out_lines.join("\n")));

    // Also keep sibling gamelist.txt in sync if present (so removal persists across restarts)
    if let Some(parent) = path.parent() {
        let gl_path = parent.join("gamelist.txt");
        if let Ok(gl) = fs::read_to_string(&gl_path) {
            let mut lines: Vec<String> = gl
                .lines()
                .filter(|l| l.split('#').next().unwrap_or("").trim() != pkg)
                .map(str::to_string)
                .collect();
            if add {
                lines.push(pkg.to_string());
            }
            atomic_write(&gl_path, &format!("{}\n", lines.join("\n")));
        }
    }
}

fn modify_section_list(
    optimizer: &Arc<Mutex<Optimizer>>,
    config_path: Option<&Path>,
    pkg: &str,
    add: bool,
    is_exclude: bool,
) -> bool {
    let clean = pkg.trim();
    if !is_valid_pkg(clean) {
        return false;
    }
    if !is_exclude && add && AppFreezer::is_protected(clean) {
        return false;
    }

    let updated_list: Vec<String> = {
        let mut opt = match optimizer.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let target = if is_exclude {
            &mut opt.config.freeze_exclude
        } else {
            &mut opt.config.freeze_during_game
        };
        if add {
            if !target.iter().any(|p| p == clean) {
                target.push(clean.to_string());
            }
        } else {
            target.retain(|p| p != clean);
        }
        let cloned = target.clone();
        if (!is_exclude && !add) || (is_exclude && add) {
            let dry_run = opt.dry_run;
            opt.freezer.unfreeze_pkg(clean, dry_run);
        }
        cloned
    };

    if let Some(path) = config_path {
        let section_name = if is_exclude {
            "[freeze_exclude]"
        } else {
            "[freeze_during_game]"
        };
        persist_section_list(path, section_name, &updated_list);
        record_self_write_mtime(optimizer, path);
    }
    true
}

fn persist_section_list(path: &Path, section_header: &str, pkgs: &[String]) {
    let _io_guard = config_io_lock().lock().ok();
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_target = false;
    let mut wrote_section = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_target {
                in_target = false;
            }
            if trimmed.eq_ignore_ascii_case(section_header) {
                in_target = true;
                wrote_section = true;
                out_lines.push(section_header.to_string());
                for p in pkgs {
                    out_lines.push(p.clone());
                }
                continue;
            }
        }
        if in_target {
            if trimmed.starts_with('#') {
                out_lines.push(line.to_string());
            }
            continue;
        }
        out_lines.push(line.to_string());
    }

    if !wrote_section {
        out_lines.push(String::new());
        out_lines.push(section_header.to_string());
        for p in pkgs {
            out_lines.push(p.clone());
        }
    }
    atomic_write(path, &format!("{}\n", out_lines.join("\n")));
}

fn record_self_write_mtime(optimizer: &Arc<Mutex<Optimizer>>, path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        if let Ok(mtime) = meta.modified() {
            if let Ok(mut opt) = optimizer.lock() {
                opt.last_self_write_mtime = Some(mtime);
            }
        }
    }
}

fn atomic_write(path: &Path, data: &str) {
    let tmp = path.with_extension("conf.tmp");
    if fs::write(&tmp, data).is_ok() {
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::write(path, data);
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn has_valid_auth(req: &str, expected_token: Option<&str>) -> bool {
    let mut has_csrf = false;
    let mut token_ok = expected_token.is_none();
    for line in req.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("x-shizuboost") && val == "1" {
                has_csrf = true;
            }
            if let Some(expected) = expected_token {
                if key.eq_ignore_ascii_case("x-shizuboost-token") && constant_time_eq(val, expected) {
                    token_ok = true;
                }
            }
        }
    }
    has_csrf && token_ok
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(a), Some(b)) = (h1, h2) {
                out.push(((a << 4) | b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Snapshots Optimizer fields and drops the Mutex BEFORE invoking external `dumpsys` commands,
/// preventing lock contention with the daemon event loop.
pub fn build_stats_json(optimizer: &Arc<Mutex<Optimizer>>) -> String {
    let (
        mode_str,
        manual_override,
        token_required,
        auto_freeze_bg,
        lite_mode,
        dnd_on_game,
        gms_gaming_idle,
        oem_coop_mode,
        snapdragon_driver,
        is_qualcomm,
        has_gpu_driver,
        angle_supported,
        renderer,
        thermal_guard,
        disable_animations,
        force_refresh_rate,
        battery_saver_60hz,
        temp_cutoff,
        thermal_backed_off,
        thermal_stage,
        last_fps,
        jank_pct,
        p95_ms,
        frame_src,
        active_pkg,
        privilege,
        soc_vendor,
        soc_model,
        gpu_model,
        topology,
        kernel,
        android_label,
        max_hz,
        rules_count,
        frozen_count,
        freeze_exclude,
        cached_telemetry,
    ) = {
        let opt = match optimizer.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                if let Ok(cached) = last_stats_cache().lock() {
                    if !cached.is_empty() {
                        return cached.clone();
                    }
                }
                return r#"{"ok":false,"error":"busy"}"#.to_string();
            }
            Err(_) => return r#"{"error":"lock"}"#.to_string(),
        };
        let cached_telemetry = opt
            .cached_telemetry_at
            .filter(|ts| ts.elapsed() < Duration::from_secs(12))
            .map(|_| {
                (
                    opt.cached_thermal_level,
                    opt.cached_battery.clone(),
                    opt.cached_battery_saver,
                )
            });
        let mode_str = match opt.mode {
            ProfileMode::Gaming => "Gaming",
            ProfileMode::Balanced => "Balanced",
            ProfileMode::Powersaver => "Powersaver",
        };
        (
            mode_str,
            opt.manual_override,
            opt.session_token.is_some(),
            opt.config.auto_freeze_bg,
            opt.snapshot.active_rule_lite || opt.config.lite_mode,
            opt.config.dnd_on_game,
            opt.config.gms_gaming_idle,
            opt.config.oem_coop_mode,
            opt.config.snapdragon_game_driver,
            opt.device.vendor == SocVendor::Qualcomm,
            opt.supports_updatable_driver(),
            opt.device.angle_supported,
            opt.config.renderer.clone(),
            opt.config.thermal_guard,
            opt.config.disable_animations,
            opt.config.force_refresh_rate,
            opt.config.battery_saver_60hz,
            opt.config.battery_temp_cutoff_c,
            opt.thermal_backed_off,
            opt.thermal_stage,
            opt.last_fps,
            opt.last_jank_pct,
            opt.last_p95_ms,
            opt.last_frame_source,
            opt.snapshot
                .active_package
                .clone()
                .unwrap_or_else(|| "None".to_string()),
            opt.device.privilege.to_string(),
            opt.device.vendor.to_string(),
            opt.device.soc_model.clone(),
            opt.device.gpu_model.clone(),
            opt.device.cpu_topology.clone(),
            opt.device.kernel_version.clone(),
            opt.device.android_label(),
            opt.display.max_hz,
            opt.config.app_rules.len(),
            opt.freezer.frozen_count(),
            opt.config.freeze_exclude.clone(),
            cached_telemetry,
        )
    }; // Mutex released here before slow dumpsys calls

    let (thermal, bat, saver) = match cached_telemetry {
        Some((t, b, s)) => (t.unwrap_or(0), b, s),
        None => {
            let t_opt = read_thermal_status();
            let b_opt = read_battery_telemetry();
            let s_val = is_battery_saver_enabled();
            if let Ok(mut opt) = optimizer.try_lock() {
                opt.update_telemetry_cache(t_opt, b_opt.clone(), s_val);
            }
            (t_opt.unwrap_or(0), b_opt, s_val)
        }
    };
    let (battery, temp_json, charging) = match bat {
        Some(b) => (
            b.level,
            b.temp_c
                .map(|t| format!("{:.1}", t))
                .unwrap_or_else(|| "null".to_string()),
            b.charging,
        ),
        None => (0, "null".to_string(), false),
    };
    let fps_json = last_fps.map(|f| f.to_string()).unwrap_or_else(|| "null".to_string());
    let jank_json = jank_pct.map(|j| format!("{:.1}", j)).unwrap_or_else(|| "null".to_string());
    let p95_json = p95_ms.map(|m| m.to_string()).unwrap_or_else(|| "null".to_string());
    let frame_src_json = frame_src
        .map(|s| format!("\"{}\"", escape_json(s)))
        .unwrap_or_else(|| "null".to_string());
    let freeze_exclude_json: String = format!(
        "[{}]",
        freeze_exclude
            .iter()
            .map(|p| format!("\"{}\"", escape_json(p)))
            .collect::<Vec<_>>()
            .join(",")
    );

    let out = format!(
        r#"{{"pid":{},"mode":"{}","manual_override":{},"token_required":{},"auto_freeze_bg":{},"lite_mode":{},"dnd_on_game":{},"gms_gaming_idle":{},"oem_coop_mode":{},"snapdragon_game_driver":{},"is_qualcomm":{},"has_gpu_driver":{},"angle_supported":{},"renderer":"{}","thermal_guard":{},"disable_animations":{},"force_refresh_rate":{},"battery_saver_60hz":{},"temp_cutoff":{:.1},"thermal_backed_off":{},"thermal_stage":{},"fps":{},"jank_pct":{},"p95_ms":{},"frame_src":{},"active_pkg":"{}","privilege":"{}","soc_vendor":"{}","soc_model":"{}","gpu_model":"{}","topology":"{}","kernel":"{}","android":"{}","max_hz":{},"thermal_level":{},"thermal_label":"{}","battery":{},"temp_c":{},"charging":{},"battery_saver":{},"rules_count":{},"frozen_count":{},"freeze_exclude":{}}}"#,
        std::process::id(),
        escape_json(mode_str),
        manual_override,
        token_required,
        auto_freeze_bg,
        lite_mode,
        dnd_on_game,
        gms_gaming_idle,
        oem_coop_mode,
        snapdragon_driver,
        is_qualcomm,
        has_gpu_driver,
        angle_supported,
        escape_json(&renderer),
        thermal_guard,
        disable_animations,
        force_refresh_rate,
        battery_saver_60hz,
        temp_cutoff,
        thermal_backed_off,
        thermal_stage,
        fps_json,
        jank_json,
        p95_json,
        frame_src_json,
        escape_json(&active_pkg),
        escape_json(&privilege),
        escape_json(&soc_vendor),
        escape_json(&soc_model),
        escape_json(&gpu_model),
        escape_json(&topology),
        escape_json(&kernel),
        escape_json(&android_label),
        max_hz,
        thermal,
        thermal_label(thermal),
        battery,
        temp_json,
        charging,
        saver,
        rules_count,
        frozen_count,
        freeze_exclude_json
    );
    if let Ok(mut cached) = last_stats_cache().lock() {
        *cached = out.clone();
    }
    out
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn send_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
        status,
        content_type,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
}

const MANIFEST_JSON: &str = r##"{
  "name": "ShizuBoost",
  "short_name": "ShizuBoost",
  "start_url": "/",
  "display": "standalone",
  "background_color": "#000000",
  "theme_color": "#000000",
  "icons": [
    {
      "src": "/icon.svg",
      "sizes": "any",
      "type": "image/svg+xml",
      "purpose": "any maskable"
    }
  ]
}"##;

const APP_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128">
  <defs>
    <linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#0A84FF"/>
      <stop offset="100%" stop-color="#5E5CE6"/>
    </linearGradient>
  </defs>
  <rect width="128" height="128" rx="30" fill="url(#g)"/>
  <path d="M71 24L38 70h22l-5 34 35-48H68l3-32z" fill="#FFFFFF"/>
</svg>"##;

const DASHBOARD_HTML: &str = r##"<!doctype html>
<html lang="ru">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<meta name="theme-color" content="#000000" id="meta-theme">
<link rel="manifest" href="/manifest.json">
<link rel="icon" href="/icon.svg" type="image/svg+xml">
<title>ShizuBoost</title>
<style>
  :root {
    --bg: #f3f5f8;
    --card: #ffffff;
    --card-solid: #ffffff;
    --surface: #e8edf4;
    --surface-hover: #dde5f0;
    --hairline: #dce3ec;
    --hairline-strong: #c8d3e2;
    --text: #0f172a;
    --sub: #526075;
    --accent: #0284c7;
    --accent-soft: rgba(2, 132, 199, 0.12);
    --green: #059669;
    --green-soft: rgba(5, 150, 105, 0.13);
    --amber: #d97706;
    --amber-soft: rgba(217, 119, 6, 0.14);
    --red: #dc2626;
    --red-soft: rgba(220, 38, 38, 0.12);
    --shadow: 0 2px 10px rgba(15, 23, 42, 0.05);
    --nav-bg: rgba(255, 255, 255, 0.90);
    --mono: ui-monospace, "SF Mono", "JetBrains Mono", Menlo, Consolas, monospace;
    --sans: "Inter", -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, system-ui, sans-serif;
  }
  @media (prefers-color-scheme: dark) {
    :root:not([data-theme="light"]) {
      --bg: #080a0e;
      --card: #10141b;
      --card-solid: #141923;
      --surface: #171d27;
      --surface-hover: #1e2633;
      --hairline: #222b3a;
      --hairline-strong: #2e3a4e;
      --text: #f1f5f9;
      --sub: #7e8b9e;
      --accent: #38bdf8;
      --accent-soft: rgba(56, 189, 248, 0.14);
      --green: #10b981;
      --green-soft: rgba(16, 185, 129, 0.14);
      --amber: #f59e0b;
      --amber-soft: rgba(245, 158, 11, 0.15);
      --red: #ef4444;
      --red-soft: rgba(239, 68, 68, 0.15);
      --shadow: 0 8px 24px rgba(0, 0, 0, 0.42);
      --nav-bg: rgba(16, 20, 27, 0.92);
    }
  }
  :root[data-theme="dark"] {
    --bg: #080a0e;
    --card: #10141b;
    --card-solid: #141923;
    --surface: #171d27;
    --surface-hover: #1e2633;
    --hairline: #222b3a;
    --hairline-strong: #2e3a4e;
    --text: #f1f5f9;
    --sub: #7e8b9e;
    --accent: #38bdf8;
    --accent-soft: rgba(56, 189, 248, 0.14);
    --green: #10b981;
    --green-soft: rgba(16, 185, 129, 0.14);
    --amber: #f59e0b;
    --amber-soft: rgba(245, 158, 11, 0.15);
    --red: #ef4444;
    --red-soft: rgba(239, 68, 68, 0.15);
    --shadow: 0 8px 24px rgba(0, 0, 0, 0.42);
    --nav-bg: rgba(16, 20, 27, 0.92);
  }

  * { box-sizing: border-box; -webkit-tap-highlight-color: transparent; }
  html, body { overscroll-behavior-y: none; }
  body {
    margin: 0;
    min-height: 100vh;
    min-height: 100dvh;
    background:
      radial-gradient(ellipse 80% 45% at 15% -5%, rgba(2, 132, 199, 0.08), transparent 60%),
      radial-gradient(ellipse 70% 40% at 88% 8%, rgba(5, 150, 105, 0.05), transparent 55%),
      var(--bg);
    color: var(--text);
    font-family: var(--sans);
    -webkit-font-smoothing: antialiased;
    padding: 14px clamp(12px, 3.5vw, 22px) 104px;
  }
  @media (prefers-color-scheme: dark) {
    :root:not([data-theme="light"]) body {
      background:
        radial-gradient(ellipse 80% 45% at 15% -5%, rgba(56, 189, 248, 0.10), transparent 55%),
        radial-gradient(ellipse 70% 40% at 88% 10%, rgba(16, 185, 129, 0.07), transparent 52%),
        var(--bg);
    }
  }
  :root[data-theme="dark"] body {
    background:
      radial-gradient(ellipse 80% 45% at 15% -5%, rgba(56, 189, 248, 0.10), transparent 55%),
      radial-gradient(ellipse 70% 40% at 88% 10%, rgba(16, 185, 129, 0.07), transparent 52%),
      var(--bg);
  }
  body.embedded { padding-top: 6px; }
  .wrap { max-width: 600px; margin: 0 auto; }
  button, select, input, label { touch-action: manipulation; }

  /* Standalone Header (hidden inside APK via ?embedded=1) */
  .topbar {
    display: flex; align-items: center; justify-content: space-between;
    padding: 6px 2px 16px; border-bottom: 1px solid var(--hairline); margin-bottom: 14px;
  }
  body.embedded .topbar { display: none; }
  .brand { display: flex; align-items: center; gap: 10px; }
  .brand-icon {
    width: 30px; height: 30px; border-radius: 8px;
    background: linear-gradient(135deg, #0ea5e9, #10b981);
    display: grid; place-items: center; color: #fff;
  }
  .brand h1 { margin: 0; font-size: 16px; font-weight: 800; letter-spacing: 0.08em; text-transform: uppercase; }
  .status-pill {
    display: inline-flex; align-items: center; gap: 7px;
    font-family: var(--mono); font-size: 11px; font-weight: 600;
    padding: 5px 10px; border-radius: 8px;
    background: var(--card); border: 1px solid var(--hairline); color: var(--sub);
  }
  .dot {
    width: 7px; height: 7px; border-radius: 50%;
    background: var(--green); box-shadow: 0 0 9px var(--green);
    animation: pulseDot 2.4s ease-in-out infinite;
  }
  .dot.warn { background: var(--amber); box-shadow: 0 0 9px var(--amber); animation: none; }
  @keyframes pulseDot {
    0%, 100% { opacity: 1; transform: scale(1); }
    50% { opacity: 0.65; transform: scale(0.92); }
  }

  /* Views */
  .view { display: none; animation: fadeIn 0.16s ease-out; }
  .view.active { display: block; }
  @keyframes fadeIn { from { opacity: 0; transform: translateY(3px); } to { opacity: 1; transform: translateY(0); } }

  /* Hero Control Deck */
  .hero {
    position: relative;
    background: var(--card);
    border: 1px solid var(--hairline);
    border-radius: 20px;
    padding: 20px 18px 18px;
    box-shadow: var(--shadow), inset 0 1px 0 rgba(255, 255, 255, 0.06);
    margin-bottom: 14px;
    overflow: hidden;
    transition: border-color 0.3s ease, box-shadow 0.3s ease;
  }
  .hero::before {
    content: "";
    position: absolute; top: 0; left: 0; right: 0; height: 2.5px;
    background: linear-gradient(90deg, var(--accent), transparent 88%);
    transition: background 0.35s ease;
  }
  .hero[data-mode="gaming"] {
    border-color: rgba(245, 158, 11, 0.32);
    box-shadow: var(--shadow), 0 0 0 1px rgba(245, 158, 11, 0.08), inset 0 1px 0 rgba(255, 255, 255, 0.07);
  }
  .hero[data-mode="gaming"]::before {
    background: linear-gradient(90deg, #f59e0b, #ef4444 65%, transparent);
  }
  .hero[data-mode="powersaver"] {
    border-color: rgba(16, 185, 129, 0.30);
    box-shadow: var(--shadow), 0 0 0 1px rgba(16, 185, 129, 0.08), inset 0 1px 0 rgba(255, 255, 255, 0.07);
  }
  .hero[data-mode="powersaver"]::before {
    background: linear-gradient(90deg, #10b981, #38bdf8 65%, transparent);
  }
  .hero-top { display: flex; align-items: center; justify-content: space-between; margin-bottom: 10px; gap: 8px; }
  .eyebrow {
    font-family: var(--mono); font-size: 10.5px; font-weight: 700;
    color: var(--sub); text-transform: uppercase; letter-spacing: 0.1em;
  }
  .badges { display: flex; gap: 5px; flex-wrap: wrap; justify-content: flex-end; }
  .chip {
    font-family: var(--mono); font-size: 10px; font-weight: 700;
    padding: 3px 8px; border-radius: 6px;
    background: var(--accent-soft); color: var(--accent);
    border: 1px solid rgba(56, 189, 248, 0.22);
    letter-spacing: 0.03em;
  }
  .chip.ok { background: var(--green-soft); color: var(--green); border-color: rgba(16, 185, 129, 0.24); }
  .chip.warn { background: var(--amber-soft); color: var(--amber); border-color: rgba(245, 158, 11, 0.28); }
  .hero-mode {
    font-size: 28px; font-weight: 800; letter-spacing: -0.03em; line-height: 1.08; margin: 0 0 5px;
  }
  .hero[data-mode="gaming"] .hero-mode {
    background: linear-gradient(90deg, #f59e0b, #ef4444);
    -webkit-background-clip: text;
    background-clip: text;
    color: transparent;
  }
  .hero[data-mode="powersaver"] .hero-mode {
    background: linear-gradient(90deg, #10b981, #38bdf8);
    -webkit-background-clip: text;
    background-clip: text;
    color: transparent;
  }
  .hero-sub {
    font-family: var(--mono); font-size: 12px; color: var(--sub);
    white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
  }

  /* Precision Segmented Control */
  .segmented {
    position: relative; display: grid; grid-template-columns: repeat(3, 1fr);
    padding: 3px; border-radius: 11px;
    background: var(--surface); border: 1px solid var(--hairline);
    margin-top: 15px;
  }
  .seg-thumb {
    position: absolute; top: 3px; left: 3px; bottom: 3px;
    width: calc((100% - 6px) / 3);
    border-radius: 9px; background: var(--card-solid);
    border: 1px solid var(--hairline-strong);
    box-shadow: 0 3px 10px rgba(0, 0, 0, 0.20), inset 0 1px 0 rgba(255, 255, 255, 0.06);
    transition: transform 0.24s cubic-bezier(0.22, 1, 0.36, 1);
    pointer-events: none;
  }
  .seg-btn {
    position: relative; z-index: 1; border: 0; background: transparent;
    padding: 9px 4px; color: var(--sub); font-size: 12.5px; font-weight: 700;
    cursor: pointer; transition: color 0.18s ease; letter-spacing: 0.01em;
  }
  .seg-btn.active { color: var(--text); }

  /* Live Thermal & Frame Sparkline Monitor */
  .tele-monitor {
    background: var(--card);
    border: 1px solid var(--hairline);
    border-radius: 14px;
    padding: 13px 15px;
    box-shadow: var(--shadow);
    margin-bottom: 12px;
  }
  .tele-head {
    display: flex; align-items: center; justify-content: space-between; gap: 8px; margin-bottom: 8px;
  }
  .tele-title {
    font-family: var(--mono); font-size: 10.5px; font-weight: 700;
    color: var(--sub); text-transform: uppercase; letter-spacing: 0.09em;
  }
  .tele-readout {
    font-family: var(--mono); font-size: 12px; font-weight: 700; color: var(--accent);
    font-variant-numeric: tabular-nums;
  }
  .spark-wrap {
    width: 100%; height: 48px; border-radius: 8px;
    background: var(--surface); border: 1px solid var(--hairline);
    overflow: hidden; position: relative;
  }
  .spark-wrap svg { width: 100%; height: 100%; display: block; }
  .sys-strip {
    display: grid; grid-template-columns: repeat(3, 1fr); gap: 8px;
    margin-top: 10px; padding-top: 10px; border-top: 1px solid var(--hairline);
  }
  .sys-kv { min-width: 0; }
  .sys-k { font-family: var(--mono); font-size: 9.5px; color: var(--sub); text-transform: uppercase; letter-spacing: 0.06em; }
  .sys-v {
    font-family: var(--mono); font-size: 11.5px; font-weight: 700; color: var(--text);
    white-space: nowrap; overflow: hidden; text-overflow: ellipsis; margin-top: 2px;
  }

  /* Telemetry Grid */
  .grid { display: grid; grid-template-columns: 1fr 1fr; gap: 10px; margin-bottom: 12px; }
  .metric {
    background: var(--card); border: 1px solid var(--hairline);
    border-radius: 16px; padding: 14px 15px;
    box-shadow: var(--shadow), inset 0 1px 0 rgba(255, 255, 255, 0.04);
    contain: layout style;
    transition: transform 0.16s ease, border-color 0.2s ease;
  }
  .metric:active { transform: scale(0.985); }
  .metric-head { display: flex; align-items: center; justify-content: space-between; margin-bottom: 6px; color: var(--sub); }
  .metric-label { font-family: var(--mono); font-size: 10.5px; font-weight: 700; text-transform: uppercase; letter-spacing: 0.06em; }
  .metric-val {
    font-family: var(--mono); font-size: 17px; font-weight: 700; letter-spacing: -0.02em;
    font-variant-numeric: tabular-nums; margin-bottom: 2px;
    white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
  }
  .metric-sub { font-size: 11.5px; color: var(--sub); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .bar { height: 4px; border-radius: 4px; background: var(--surface); margin-top: 9px; overflow: hidden; }
  .bar-fill { height: 100%; width: 0%; border-radius: 4px; background: var(--green); transition: width 0.35s ease, background 0.3s ease; }

  /* Structural Grouped Panels */
  .sec-title {
    font-family: var(--mono); font-size: 10.5px; font-weight: 700; color: var(--sub);
    text-transform: uppercase; letter-spacing: 0.09em;
    padding: 8px 4px 7px;
  }
  .group {
    background: var(--card); border: 1px solid var(--hairline);
    border-radius: 16px; overflow: hidden;
    box-shadow: var(--shadow), inset 0 1px 0 rgba(255, 255, 255, 0.04);
    margin-bottom: 14px; contain: layout style;
  }
  .row {
    display: flex; align-items: center; justify-content: space-between;
    padding: 13px 15px; gap: 12px;
  }
  .row + .row { border-top: 1px solid var(--hairline); }
  .row-main { min-width: 0; flex: 1; }
  .row-title { font-size: 13.5px; font-weight: 600; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .row-desc { font-size: 11.5px; color: var(--sub); margin-top: 3px; white-space: normal; line-height: 1.38; }
  .row-actions { display: flex; align-items: center; gap: 7px; flex-shrink: 0; }
  .pill-btn {
    border: 1px solid rgba(56, 189, 248, 0.25); border-radius: 9px; padding: 7px 13px;
    font-size: 12.5px; font-weight: 700; cursor: pointer;
    background: var(--accent-soft); color: var(--accent); white-space: nowrap;
    transition: transform 0.14s ease, background 0.15s ease;
  }
  .pill-btn.ok { background: var(--green-soft); color: var(--green); border-color: rgba(16, 185, 129, 0.28); }
  .pill-btn.danger { background: var(--red-soft); color: var(--red); border-color: rgba(239, 68, 68, 0.28); }
  .pill-btn:active { transform: scale(0.95); }

  /* Precision Toggle Switch */
  .switch { position: relative; width: 44px; height: 25px; flex-shrink: 0; }
  .switch input { opacity: 0; width: 0; height: 0; }
  .slider {
    position: absolute; inset: 0; cursor: pointer;
    background: var(--surface); border: 1px solid var(--hairline-strong);
    border-radius: 999px; transition: background 0.2s ease, border-color 0.2s ease;
  }
  .slider::before {
    content: ""; position: absolute; left: 2px; top: 2px;
    width: 19px; height: 19px; border-radius: 50%;
    background: var(--text); opacity: 0.72;
    transition: transform 0.2s cubic-bezier(0.22, 1, 0.36, 1), background 0.2s ease, opacity 0.2s ease;
  }
  .switch input:checked + .slider { background: var(--green); border-color: var(--green); }
  .switch input:checked + .slider::before { transform: translateX(19px); background: #fff; opacity: 1; }

  /* Inputs & Quick Chips */
  .add-row { display: flex; gap: 8px; padding: 11px 13px; }
  .add-row input {
    flex: 1; min-width: 0; border: 1px solid var(--hairline-strong);
    border-radius: 9px; padding: 9px 12px;
    background: var(--surface); color: var(--text);
    font-family: var(--mono); font-size: 12.5px; outline: none;
  }
  .add-row input:focus, .tune-sel:focus {
    border-color: var(--accent);
    box-shadow: 0 0 0 3px var(--accent-soft);
  }
  .quick-chips { display: flex; flex-wrap: wrap; gap: 6px; padding: 0 2px 12px; }
  .q-chip {
    border: 1px solid var(--hairline); background: var(--card); color: var(--text);
    border-radius: 8px; padding: 6px 11px; font-family: var(--mono); font-size: 11px; font-weight: 600;
    cursor: pointer; transition: all 0.14s ease;
  }
  .q-chip.added { background: var(--green-soft); color: var(--green); border-color: rgba(16, 185, 129, 0.3); }
  .q-chip:active { transform: scale(0.95); }
  .rm-btn {
    width: 28px; height: 28px; border-radius: 8px; border: 1px solid rgba(239, 68, 68, 0.25);
    background: var(--red-soft); color: var(--red);
    font-size: 15px; font-weight: 700; cursor: pointer; display: grid; place-items: center;
    transition: transform 0.14s ease, background 0.15s ease;
  }
  .rm-btn:active { transform: scale(0.92); }
  .game-card {
    padding: 13px 15px;
    content-visibility: auto;
    contain-intrinsic-size: auto 92px;
  }
  .game-card + .game-card { border-top: 1px solid var(--hairline); }
  .game-top { display: flex; align-items: center; justify-content: space-between; gap: 10px; }
  .tune-row { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 6px; margin-top: 9px; }
  .tune-sel {
    width: 100%; min-width: 0; border: 1px solid var(--hairline-strong); border-radius: 8px;
    background: var(--surface); color: var(--text);
    font-family: var(--mono); font-size: 11px; font-weight: 600; padding: 6px 7px; outline: none;
  }
  .game-tag {
    display: inline-block; margin-left: 6px; padding: 2px 6px; border-radius: 5px;
    font-family: var(--mono); font-size: 9.5px; font-weight: 700;
    background: var(--accent-soft); color: var(--accent); vertical-align: middle;
  }

  /* Precision Floating Carbon Dock */
  .tabbar {
    position: fixed; left: 50%;
    bottom: max(12px, env(safe-area-inset-bottom));
    transform: translateX(-50%);
    width: min(calc(100% - 24px), 560px);
    display: grid; grid-template-columns: repeat(3, 1fr);
    padding: 6px; border-radius: 20px;
    background: var(--nav-bg);
    border: 1px solid var(--hairline-strong);
    box-shadow: 0 16px 38px rgba(0, 0, 0, 0.32), inset 0 1px 0 rgba(255, 255, 255, 0.06);
    backdrop-filter: blur(20px); -webkit-backdrop-filter: blur(20px);
    z-index: 20;
  }
  .tab-btn {
    position: relative; border: 0; background: transparent; color: var(--sub);
    padding: 8px 4px; border-radius: 11px;
    display: flex; flex-direction: column; align-items: center; gap: 3px;
    font-size: 10.5px; font-weight: 700; letter-spacing: 0.02em; cursor: pointer;
    transition: all 0.18s ease;
  }
  .tab-btn:active { transform: scale(0.95); }
  .tab-btn.active { background: var(--accent-soft); color: var(--accent); }
  .tab-btn.active svg { transform: translateY(-1px); }
  .tab-btn svg { transition: transform 0.18s ease; }
  .tab-btn.active::after {
    content: ""; position: absolute; top: 0; left: 30%; right: 30%; height: 2.5px;
    border-radius: 99px; background: var(--accent);
    box-shadow: 0 0 8px var(--accent);
  }

  /* Toast */
  .toast {
    position: fixed; left: 50%; bottom: 84px;
    transform: translate(-50%, 14px); opacity: 0; pointer-events: none;
    background: var(--card-solid); color: var(--text);
    border: 1px solid var(--hairline-strong);
    font-size: 12.5px; font-weight: 600; padding: 9px 15px; border-radius: 10px;
    box-shadow: 0 12px 32px rgba(0, 0, 0, 0.42), inset 0 1px 0 rgba(255, 255, 255, 0.08);
    backdrop-filter: blur(16px); -webkit-backdrop-filter: blur(16px);
    transition: all 0.22s cubic-bezier(0.2, 0.8, 0.2, 1); z-index: 30;
    white-space: nowrap; max-width: calc(100vw - 32px); overflow: hidden; text-overflow: ellipsis;
  }
  .toast.show { opacity: 1; transform: translate(-50%, 0); }
  .audio-grid { display: grid; grid-template-columns: repeat(4, 1fr); gap: 6px; padding: 12px 14px 10px; }
  .audio-btn {
    appearance: none; border: 1px solid var(--hairline-strong); background: var(--surface);
    color: var(--text); border-radius: 9px; padding: 9px 4px;
    font-size: 11.5px; font-weight: 700; cursor: pointer; transition: all .15s ease; text-align: center;
  }
  .audio-btn.active { background: var(--accent); border-color: var(--accent); color: #ffffff; box-shadow: 0 4px 12px var(--accent-soft); }
  @media (prefers-color-scheme: dark) {
    :root:not([data-theme="light"]) .audio-btn.active { color: #080a0e; }
  }
  :root[data-theme="dark"] .audio-btn.active,
  :root[data-theme="bubblegum"] .audio-btn.active { color: #080a0e; }
  button:focus-visible, select:focus-visible, input:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  @media (prefers-reduced-motion: reduce) {
    *, *::before, *::after {
      animation-duration: 0.01ms !important;
      animation-iteration-count: 1 !important;
      transition-duration: 0.01ms !important;
    }
  }

  @media (max-width: 380px) {
    .grid { gap: 8px; }
    .metric { padding: 11px 12px; }
    .metric-val { font-size: 15px; }
    .audio-grid { grid-template-columns: repeat(2, 1fr); }
  }

  /* ==================== THEME 3: CANDY LAB (PRINCESS BUBBLEGUM EDITION — STRICT PRO) ==================== */
  :root[data-theme="bubblegum"] {
    --bg: #0d0911;
    --card: #16101c;
    --card-solid: #1b1422;
    --surface: #21182a;
    --surface-hover: #2a1f36;
    --hairline: #2e223a;
    --hairline-strong: #3f2f4f;
    --text: #faf5f9;
    --sub: #a58eb0;
    --accent: #f472b6;
    --accent-soft: rgba(244, 114, 182, 0.15);
    --green: #2dd4bf;
    --green-soft: rgba(45, 212, 191, 0.14);
    --amber: #fbbf24;
    --amber-soft: rgba(251, 191, 36, 0.15);
    --red: #fb7185;
    --red-soft: rgba(251, 113, 133, 0.15);
    --shadow: 0 8px 24px rgba(6, 3, 10, 0.52);
    --nav-bg: rgba(22, 16, 28, 0.92);
  }
  :root[data-theme="bubblegum"] body {
    background:
      radial-gradient(ellipse at 15% 0%, rgba(244, 114, 182, 0.08), transparent 45%),
      radial-gradient(ellipse at 85% 12%, rgba(45, 212, 191, 0.06), transparent 40%),
      #0d0911;
  }
  :root[data-theme="bubblegum"] .hero::before {
    background: linear-gradient(90deg, #f472b6, #fbbf24 52%, #2dd4bf);
  }
  :root[data-theme="bubblegum"] .hero[data-mode="gaming"]::before {
    background: linear-gradient(90deg, #fb7185, #f472b6 60%, #fbbf24);
  }
  :root[data-theme="bubblegum"] .hero[data-mode="powersaver"]::before {
    background: linear-gradient(90deg, #2dd4bf, #a78bfa 65%, transparent);
  }
  :root[data-theme="bubblegum"] .brand-icon {
    background: linear-gradient(135deg, #ec4899, #fbbf24);
  }
  :root[data-theme="bubblegum"] .chip {
    border-color: rgba(244, 114, 182, 0.28);
  }
  :root[data-theme="bubblegum"] .pill-btn {
    border-color: rgba(244, 114, 182, 0.30);
  }
  :root[data-theme="bubblegum"] .spark-wrap {
    background: #130e19;
    border-color: rgba(45, 212, 191, 0.24);
  }

  /* Theme Selector Row */
  .theme-grid { display: grid; grid-template-columns: repeat(4, 1fr); gap: 6px; padding: 11px 13px; }
  .theme-btn {
    appearance: none; border: 1px solid var(--hairline-strong); background: var(--surface);
    color: var(--text); border-radius: 9px; padding: 9px 4px;
    font-size: 11.5px; font-weight: 700; cursor: pointer; transition: all .15s ease; text-align: center;
  }
  .theme-btn.active { background: var(--accent); border-color: var(--accent); color: #080a0e; }
  @media (max-width: 380px) { .theme-grid { grid-template-columns: repeat(2, 1fr); } }
</style>
</head>
<body>
  <div class="wrap">
    <header class="topbar">
      <div class="brand">
        <div class="brand-icon"><svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor"><path d="M13 2L4 14h6l-1 8 9-12h-6l1-8z"/></svg></div>
        <h1>ShizuBoost</h1>
      </div>
      <div class="status-pill"><span class="dot" id="dot"></span><span id="priv">Shizuku</span></div>
    </header>

    <!-- TAB 1: OVERVIEW -->
    <main class="view active" id="view-home">
      <section class="hero" id="hero-card" data-mode="balanced">
        <div class="hero-top">
          <span class="eyebrow" data-i18n="eyebrow_profile">Профиль</span>
          <div class="badges">
            <span class="chip" id="auto-chip">Auto</span>
            <span class="chip ok" id="freeze-chip" style="display:none">Автозаморозка</span>
            <span class="chip ok" id="driver-chip" style="display:none">GPU Driver</span>
            <span class="chip ok" id="lite-chip" style="display:none">Lite</span>
            <span class="chip warn" id="therm-chip" style="display:none">Thermal Guard</span>
          </div>
        </div>
        <div class="hero-mode" id="mode">Balanced</div>
        <div class="hero-sub" id="pkg">Ожидание запуска игры</div>
        <div class="hero-sub" id="gfx-stat" style="display:none;margin-top:4px;color:var(--accent)"></div>

        <div class="segmented" role="tablist">
          <div class="seg-thumb" id="seg-thumb"></div>
          <button class="seg-btn" id="btn-gaming" onclick="setMode('gaming')">Performance</button>
          <button class="seg-btn active" id="btn-balanced" onclick="setMode('balanced')">Balanced</button>
          <button class="seg-btn" id="btn-powersaver" onclick="setMode('powersaver')">Powersave</button>
        </div>
      </section>

      <section class="grid">
        <div class="metric">
          <div class="metric-head">
            <span class="metric-label" data-i18n="m_cpu">Процессор</span>
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="4" y="4" width="16" height="16" rx="3"/><rect x="9" y="9" width="6" height="6"/></svg>
          </div>
          <div class="metric-val" id="soc">—</div>
          <div class="metric-sub" id="topo">—</div>
        </div>

        <div class="metric">
          <div class="metric-head">
            <span class="metric-label" data-i18n="m_bat">Батарея</span>
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="2" y="7" width="18" height="10" rx="2"/><path d="M22 11v2"/></svg>
          </div>
          <div class="metric-val" id="bat">—</div>
          <div class="metric-sub" id="temp">—</div>
          <div class="bar"><div class="bar-fill" id="bat-bar"></div></div>
        </div>

        <div class="metric">
          <div class="metric-head">
            <span class="metric-label" data-i18n="m_disp">Экран и нагрев</span>
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M12 2v4M12 18v4M4.93 4.93l2.83 2.83M16.24 16.24l2.83 2.83M2 12h4M18 12h4"/></svg>
          </div>
          <div class="metric-val" id="hz">—</div>
          <div class="metric-sub" id="thermal">—</div>
        </div>

        <div class="metric">
          <div class="metric-head">
            <span class="metric-label" data-i18n="m_sys">Система</span>
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="5" y="2" width="14" height="20" rx="3"/><path d="M12 18h.01"/></svg>
          </div>
          <div class="metric-val" id="android">—</div>
          <div class="metric-sub" id="games">—</div>
        </div>
      </section>

      <!-- Live Thermal Sparkline & Engine Diagnostics -->
      <section class="tele-monitor" aria-label="Live Telemetry">
        <div class="tele-head">
          <span class="tele-title">Thermal Telemetry (Live)</span>
          <span class="tele-readout" id="spark-readout">—°C</span>
        </div>
        <div class="spark-wrap">
          <svg id="temp-sparkline" viewBox="0 0 300 48" preserveAspectRatio="none">
            <defs>
              <linearGradient id="sparkGrad" x1="0" y1="0" x2="0" y2="1">
                <stop offset="0%" stop-color="#38bdf8" stop-opacity="0.32"/>
                <stop offset="100%" stop-color="#38bdf8" stop-opacity="0.0"/>
              </linearGradient>
            </defs>
            <path id="spark-area" d="" fill="url(#sparkGrad)"/>
            <polyline id="spark-line" points="" fill="none" stroke="#38bdf8" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>
          </svg>
        </div>
        <div class="sys-strip">
          <div class="sys-kv"><div class="sys-k">DAEMON PID</div><div class="sys-v" id="sys-pid">—</div></div>
          <div class="sys-kv"><div class="sys-k">KERNEL</div><div class="sys-v" id="sys-kernel">—</div></div>
          <div class="sys-kv"><div class="sys-k">THERMAL</div><div class="sys-v" id="sys-stage">STAGE 0</div></div>
        </div>
      </section>
    </main>

    <!-- TAB 2: GAMES + INSTANT OPTIMIZATION -->
    <main class="view" id="view-games">
      <div class="sec-title" data-i18n="sec_add_game">Добавить и оптимизировать игру</div>
      <section class="group">
        <div class="add-row">
          <input id="game-input" type="text" placeholder="Поиск приложения или com.example.game" oninput="debouncedRenderGamesUI()" autocapitalize="none" autocorrect="off">
          <button class="pill-btn" onclick="addGameFromInput()" data-i18n="btn_add">Добавить</button>
        </div>
        <div class="row">
          <div class="row-main">
            <div class="row-desc" data-i18n="add_game_desc">При добавлении сразу применяются GameManager, ART speed-profile, Adreno Driver, а при запуске — автозаморозка фона</div>
          </div>
        </div>
      </section>

      <div class="sec-title"><span data-i18n="sec_my_games">Мои игры</span> (<span id="my-games-count">0</span>)</div>
      <section class="group" id="my-games-box">
        <div class="row"><div class="row-desc" data-i18n="games_loading">Загрузка установленных игр...</div></div>
      </section>

      <div class="sec-title" data-i18n="sec_other_apps">Установленные приложения</div>
      <section class="group" id="other-apps-box">
        <div class="row"><div class="row-desc" data-i18n="apps_loading">Загрузка списка приложений...</div></div>
      </section>
    </main>

    <!-- TAB 3: LIVE SETTINGS + AUTO-FREEZE -->
    <main class="view" id="view-settings">
      <div class="sec-title" data-i18n="sec_theme">Тема оформления / Theme</div>
      <section class="group">
        <div class="theme-grid">
          <button class="theme-btn" id="th-auto" onclick="setTheme('auto')">Auto</button>
          <button class="theme-btn" id="th-dark" onclick="setTheme('dark')">Carbon</button>
          <button class="theme-btn" id="th-light" onclick="setTheme('light')">Lab</button>
          <button class="theme-btn" id="th-bubblegum" onclick="setTheme('bubblegum')">Candy Lab</button>
        </div>
      </section>

      <div class="sec-title" data-i18n="sec_lang">Язык / Language</div>
      <section class="group">
        <div class="row">
          <div class="row-main">
            <div class="row-title" data-i18n="lang_title">Язык интерфейса</div>
            <div class="row-desc" data-i18n="lang_desc">Автоопределение (RU / EN / 中文 / हिन्दी)</div>
          </div>
          <select class="tune-sel" id="lang-select" onchange="changeLanguage(this.value)" style="max-width:155px">
            <option value="auto">Auto</option>
            <option value="ru">Русский</option>
            <option value="en">English</option>
            <option value="es">Español</option>
            <option value="pt">Português</option>
            <option value="id">Indonesia</option>
            <option value="tr">Türkçe</option>
            <option value="zh">简体中文</option>
            <option value="hi">हिन्दी</option>
          </select>
        </div>
      </section>

      <div class="sec-title" data-i18n="sec_freeze">Автозаморозка фона (Hail Suspend)</div>
      <section class="group">
        <div class="row">
          <div class="row-main">
            <div class="row-title" data-i18n="freeze_title">Автозаморозка в играх</div>
            <div class="row-desc" id="frozen-desc" data-i18n="freeze_desc">Автоматически усыпляет фоновые приложения при запуске игры</div>
          </div>
          <label class="switch"><input type="checkbox" id="sw-auto_freeze_bg" onchange="toggleOpt('auto_freeze_bg', this.checked)"><span class="slider"></span></label>
        </div>
        <div class="row">
          <div class="row-main">
            <div class="row-title"><span data-i18n="frozen_now">Сейчас заморожено</span>: <span id="frozen-num">0</span></div>
            <div class="row-desc" data-i18n="frozen_sub">Размораживаются сами при выходе из игры</div>
          </div>
          <button class="pill-btn" onclick="unfreezeAll()" data-i18n="btn_unfreeze">Разморозить</button>
        </div>
      </section>

      <div class="sec-title" data-i18n="sec_excl">Исключения (не замораживать)</div>
      <div class="quick-chips" id="exclude-chips"></div>
      <section class="group">
        <div class="add-row">
          <input id="exclude-input" type="text" placeholder="com.example.messenger" autocapitalize="none" autocorrect="off">
          <button class="pill-btn" onclick="addExcludeFromInput()" data-i18n="btn_excl">Исключить</button>
        </div>
      </section>

      <div id="audio-section" style="display:none">
        <div class="sec-title" data-i18n="sec_audio">Игровой звук (0 мс • 10-band EQ + MBC)</div>
        <section class="group">
          <div class="audio-grid">
            <button class="audio-btn" id="audio-off" onclick="setAudioPreset('off')" data-i18n="aud_off">Выкл</button>
            <button class="audio-btn" id="audio-footsteps" onclick="setAudioPreset('footsteps')" data-i18n="aud_footsteps">Шутеры</button>
            <button class="audio-btn" id="audio-bass" onclick="setAudioPreset('bass')" data-i18n="aud_bass">Бас</button>
            <button class="audio-btn" id="audio-clarity" onclick="setAudioPreset('clarity')" data-i18n="aud_clarity">Чистый</button>
          </div>
          <div class="row">
            <div class="row-main">
              <div class="row-title" id="audio-engine">Статус: Выкл</div>
              <div class="row-desc" id="audio-desc">Системный звук без обработки (сервис остановлен)</div>
            </div>
          </div>
          <div class="row">
            <div class="row-main">
              <div class="row-title" data-i18n="aud_game_only">Только в играх (Авто)</div>
              <div class="row-desc" data-i18n="aud_game_only_desc">Включать DSP по сигналу Shizuku только в игре, чтобы музыка оставалась чистой</div>
            </div>
            <label class="switch"><input type="checkbox" id="sw-audio-game-only" onchange="toggleAudioGameOnly(this.checked)"><span class="slider"></span></label>
          </div>
        </section>
      </div>

      <div id="overlay-section" style="display:none">
        <div class="sec-title" data-i18n="sec_overlay">Игровой оверлей (RedMagic HUD и Прицел)</div>
        <section class="group">
          <div class="row" id="ov-perm-row" style="display:none">
            <div class="row-main">
              <div class="row-title" data-i18n="ov_perm_t">Разрешение поверх окон</div>
              <div class="row-desc" data-i18n="ov_perm_d">Требуется для показа прицела и мини-HUD поверх игр</div>
            </div>
            <button class="pill-btn" onclick="requestOverlayPerm()" data-i18n="ov_perm_btn">Выдать</button>
          </div>
          <div class="row">
            <div class="row-main">
              <div class="row-title" data-i18n="ov_cross_t">Прицел по центру экрана</div>
              <div class="row-desc" data-i18n="ov_cross_d">Визуальное перекрестие (не затрагивает тач и память игры)</div>
            </div>
            <label class="switch"><input type="checkbox" id="sw-ov-crosshair" onchange="saveOverlay()"><span class="slider"></span></label>
          </div>
          <div class="row" id="ov-style-row" style="display:block;padding-top:8px">
            <div class="tune-row" style="margin-top:0">
              <select class="tune-sel" id="ov-style" onchange="saveOverlay()">
                <option value="cross" data-i18n="ov_s_cross">Крест</option>
                <option value="dot" data-i18n="ov_s_dot">Точка</option>
                <option value="circle_dot" data-i18n="ov_s_circle">Круг+точка</option>
              </select>
              <select class="tune-sel" id="ov-color" onchange="saveOverlay()">
                <option value="green" data-i18n="ov_c_green">Зелёный</option>
                <option value="red" data-i18n="ov_c_red">Красный</option>
                <option value="cyan" data-i18n="ov_c_cyan">Голубой</option>
                <option value="yellow" data-i18n="ov_c_yellow">Жёлтый</option>
              </select>
              <select class="tune-sel" id="ov-size" onchange="saveOverlay()">
                <option value="small" data-i18n="ov_sz_s">Малый</option>
                <option value="medium" data-i18n="ov_sz_m">Средний</option>
                <option value="large" data-i18n="ov_sz_l">Крупный</option>
              </select>
            </div>
          </div>
          <div class="row">
            <div class="row-main">
              <div class="row-title" data-i18n="ov_hud_t">Плавающий мини-HUD</div>
              <div class="row-desc" data-i18n="ov_hud_d">Компактная плашка в углу: режим, °C, Гц и Jank%</div>
            </div>
            <label class="switch"><input type="checkbox" id="sw-ov-hud" onchange="saveOverlay()"><span class="slider"></span></label>
          </div>
          <div class="row">
            <div class="row-main">
              <div class="row-title" data-i18n="ov_game_t">Только в играх (Авто)</div>
              <div class="row-desc" data-i18n="ov_game_d">Прятать прицел и HUD на рабочем столе и в приложениях</div>
            </div>
            <label class="switch"><input type="checkbox" id="sw-ov-gameonly" onchange="saveOverlay()"><span class="slider"></span></label>
          </div>
        </section>
      </div>

      <div class="sec-title" data-i18n="sec_opt">Оптимизация (сохраняется на лету)</div>
      <section class="group">
        <div class="row" id="bat-opt-row" style="display:none">
          <div class="row-main"><div class="row-title" data-i18n="bat_opt_t">Исключение из оптимизации батареи</div><div class="row-desc" data-i18n="bat_opt_d">Чтобы прошивка не закрывала звук и оверлей в фоне</div></div>
          <button class="pill-btn" onclick="requestBatteryOpt()" data-i18n="bat_opt_btn">Настроить</button>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title" data-i18n="opt_coop_t">OEM Co-op (в паре с Game Space)</div><div class="row-desc" data-i18n="opt_coop_d">Отдаёт Гц/PowerHAL/GameManager встроенному бустеру (RedMagic, iQOO, Xiaomi), оставляя заморозку, сеть, RAM и звук</div></div>
          <label class="switch"><input type="checkbox" id="sw-oem_coop_mode" onchange="toggleOpt('oem_coop_mode', this.checked)"><span class="slider"></span></label>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title">Lite Mode</div><div class="row-desc" data-i18n="opt_lite">Без жёсткого PowerHAL для меньшего нагрева</div></div>
          <label class="switch"><input type="checkbox" id="sw-lite_mode" onchange="toggleOpt('lite_mode', this.checked)"><span class="slider"></span></label>
        </div>
        <div class="row" id="row-snapdragon">
          <div class="row-main"><div class="row-title">GPU Production Driver</div><div class="row-desc" data-i18n="opt_driver">Обновляемый драйвер GPU (Adreno / Mali / Xclipse)</div></div>
          <label class="switch"><input type="checkbox" id="sw-snapdragon_game_driver" onchange="toggleOpt('snapdragon_game_driver', this.checked)"><span class="slider"></span></label>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title">HWUI 2D Renderer</div><div class="row-desc" data-i18n="opt_hwui">Рендерер интерфейса ОС (Auto / SkiaVK / SkiaGL)</div></div>
          <select class="tune-sel" id="sel-renderer" style="max-width:120px;flex:0 0 auto" onchange="setHwuiRenderer(this.value)">
            <option value="auto">Auto</option>
            <option value="skiavk">SkiaVK</option>
            <option value="skiagl">SkiaGL</option>
          </select>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title">ART Deep Compile &amp; Cleanup</div><div class="row-desc" data-i18n="opt_art_d">AOT-компиляция игр (--full / --secondary-dex) и очистка кэша ART</div></div>
          <button class="pill-btn" onclick="runArtMaintenance()" data-i18n="btn_run">Запустить</button>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title" data-i18n="opt_dnd_t">Игровой «Не беспокоить»</div><div class="row-desc" data-i18n="opt_dnd_d">Включать DND во время игры (не сбивает ваш DND)</div></div>
          <label class="switch"><input type="checkbox" id="sw-dnd_on_game" onchange="toggleOpt('dnd_on_game', this.checked)"><span class="slider"></span></label>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title" data-i18n="opt_gms_t">GMS Gaming Idle</div><div class="row-desc" data-i18n="opt_gms_d">Мягко усыплять фоновые задачи Google Play Services в играх (пуши работают)</div></div>
          <label class="switch"><input type="checkbox" id="sw-gms_gaming_idle" onchange="toggleOpt('gms_gaming_idle', this.checked)"><span class="slider"></span></label>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title">Thermal Guard</div><div class="row-desc" id="cutoff-desc">Защита от перегрева (порог 45.0°C)</div></div>
          <label class="switch"><input type="checkbox" id="sw-thermal_guard" onchange="toggleOpt('thermal_guard', this.checked)"><span class="slider"></span></label>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title" data-i18n="opt_hz_t">Макс. герцовка в играх</div><div class="row-desc" data-i18n="opt_hz_d">С откатом LTPO через settings delete</div></div>
          <label class="switch"><input type="checkbox" id="sw-force_refresh_rate" onchange="toggleOpt('force_refresh_rate', this.checked)"><span class="slider"></span></label>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title" data-i18n="opt_60_t">60 Гц в Powersave</div><div class="row-desc" data-i18n="opt_60_d">Снижать частоту экрана в режиме экономии</div></div>
          <label class="switch"><input type="checkbox" id="sw-battery_saver_60hz" onchange="toggleOpt('battery_saver_60hz', this.checked)"><span class="slider"></span></label>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title" data-i18n="opt_anim_t">Отключать анимации</div><div class="row-desc" data-i18n="opt_anim_d">Убирать системные анимации во время игры</div></div>
          <label class="switch"><input type="checkbox" id="sw-disable_animations" onchange="toggleOpt('disable_animations', this.checked)"><span class="slider"></span></label>
        </div>
      </section>

      <div class="sec-title">GPU Driver Advisor (Emulators)</div>
      <section class="group" id="driver-advisor-card">
        <div class="row">
          <div class="row-main">
            <div class="row-title" id="adv-gpu-title" data-i18n="adv_gpu_detect">GPU: определение...</div>
            <div class="row-desc" id="adv-gpu-sub" data-i18n="adv_gpu_sub">Подбор кастомных Vulkan-драйверов AdrenoTools под ваш чип</div>
          </div>
          <span class="chip ok" id="adv-tier-chip">AUTO</span>
        </div>
        <div id="adv-driver-list"></div>
        <div class="row">
          <div class="row-desc" data-i18n="adv_note">Кастомные .so драйверы (Turnip / PanVK / RADV) подключаются внутри эмуляторов (Eden, Citron, Dolphin, PPSSPP, ARMSX2, Vita3K, Winlator). Для обычных игр используйте ANGLE и GPU Production Driver выше.</div>
        </div>
      </section>

      <div class="sec-title" data-i18n="sec_backup">Бэкап профиля (Экспорт / Импорт)</div>
      <section class="group">
        <div class="row">
          <div class="row-main">
            <div class="row-title" data-i18n="backup_t">Резервная копия настроек</div>
            <div class="row-desc" data-i18n="backup_d">Игры, Downscale/FPS, аудио-пресеты и исключения</div>
          </div>
          <div class="row-actions">
            <button class="pill-btn" onclick="openBackupBox()" data-i18n="btn_export">Экспорт</button>
            <button class="pill-btn" onclick="document.getElementById('backup-file').click()" data-i18n="btn_import">Импорт</button>
            <input type="file" id="backup-file" accept=".conf,.txt" style="display:none" onchange="importBackupFile(this)">
          </div>
        </div>
        <div id="backup-box" style="display:none;padding:0 14px 14px">
          <textarea id="backup-text" rows="6" style="width:100%;box-sizing:border-box;border-radius:12px;border:1px solid var(--hairline);background:var(--surface);color:var(--text);padding:10px;font-family:monospace;font-size:11px"></textarea>
          <div style="display:flex;gap:8px;margin-top:8px">
            <button class="pill-btn" onclick="copyBackupText()" data-i18n="btn_copy">Копировать</button>
            <button class="pill-btn ok" onclick="applyBackupText()" data-i18n="btn_apply_text">Применить текст</button>
            <button class="pill-btn" onclick="document.getElementById('backup-box').style.display='none'" data-i18n="btn_hide">Скрыть</button>
          </div>
        </div>
      </section>

      <section class="group">
        <div class="row">
          <div class="row-main"><div class="row-title" data-i18n="reset_t">Сбросить все твики</div><div class="row-desc" data-i18n="reset_d">Вернуть Auto, герцовку, PowerHAL и разморозить всё</div></div>
          <button class="pill-btn danger" onclick="cleanTweaks()" data-i18n="btn_reset">Сбросить</button>
        </div>
      </section>
    </main>
  </div>

  <!-- Floating Bottom Tab Bar -->
  <nav class="tabbar" aria-label="Navigation">
    <button class="tab-btn active" id="tab-home" onclick="switchTab('home')">
      <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M13 2L4 14h6l-1 8 9-12h-6l1-8z"/></svg>
      <span data-i18n="tab_home">Обзор</span>
    </button>
    <button class="tab-btn" id="tab-games" onclick="switchTab('games')">
      <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="2" y="6" width="20" height="12" rx="4"/><path d="M6 12h4M8 10v4M15 11h.01M18 13h.01"/></svg>
      <span data-i18n="tab_games">Игры</span>
    </button>
    <button class="tab-btn" id="tab-settings" onclick="switchTab('settings')">
      <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>
      <span data-i18n="tab_settings">Настройки</span>
    </button>
  </nav>

  <div class="toast" id="toast"></div>

<script>
function postHeaders() {
  const h = { 'X-ShizuBoost': '1' };
  try {
    if (window.ShizuAuth && typeof window.ShizuAuth.getToken === 'function') {
      const tok = window.ShizuAuth.getToken();
      if (tok) h['X-ShizuBoost-Token'] = tok;
    }
  } catch (e) {}
  return h;
}
async function apiPost(url, body) {
  try {
    const opts = { method: 'POST', headers: postHeaders() };
    if (body !== undefined) opts.body = body;
    const r = await fetch(url, opts);
    if (!r.ok) return { ok: false, status: r.status };
    return await r.json();
  } catch (e) {
    return { ok: false, error: 'network' };
  }
}

const I18N = {"ru":{"sec_theme":"Тема оформления","sec_lang":"Язык / Language","lang_title":"Язык интерфейса","lang_desc":"Автоопределение (8 языков)","eyebrow_profile":"Профиль","m_cpu":"Процессор","m_bat":"Батарея","m_disp":"Экран и нагрев","m_sys":"Система","sec_add_game":"Добавить и оптимизировать игру","btn_add":"Добавить","add_game_desc":"При добавлении сразу применяются GameManager, ART speed-profile, Adreno Driver, а при запуске — автозаморозка фона","sec_my_games":"Мои игры","sec_other_apps":"Установленные приложения","games_loading":"Загрузка установленных игр...","apps_loading":"Загрузка списка приложений...","no_games_yet":"Пока нет добавленных установленных игр — выберите ниже","nothing_found":"Ничего не найдено","shown_60_pre":"Показано 60 из ","shown_60_post":" — используйте поиск выше","sec_freeze":"Автозаморозка фона (Hail Suspend)","freeze_title":"Автозаморозка в играх","freeze_desc":"Автоматически усыпляет фоновые приложения при запуске игры","frozen_now":"Сейчас заморожено","frozen_sub":"Размораживаются сами при выходе из игры","btn_unfreeze":"Разморозить","sec_excl":"Исключения (не замораживать)","btn_excl":"Исключить","sec_audio":"Игровой звук (0 мс • 10-band EQ + MBC)","aud_off":"Выкл","aud_footsteps":"Шутеры","aud_bass":"Бас","aud_clarity":"Чистый","aud_game_only":"Только в играх (Авто)","aud_game_only_desc":"Включать DSP по сигналу Shizuku только в игре, чтобы музыка оставалась чистой","sec_opt":"Оптимизация (сохраняется на лету)","opt_lite":"Без жёсткого PowerHAL для меньшего нагрева","opt_driver":"Обновляемый драйвер GPU (Adreno / Mali / Xclipse)","opt_hwui":"Рендерер интерфейса ОС (Auto / SkiaVK / SkiaGL)","opt_art_d":"AOT-компиляция игр (--full / --secondary-dex) и очистка кэша ART","btn_run":"Запустить","opt_dnd_t":"Игровой «Не беспокоить»","opt_dnd_d":"Включать DND во время игры (не сбивает ваш DND)","opt_gms_t":"GMS Gaming Idle","opt_gms_d":"Мягко усыплять фоновые задачи Google Play Services в играх (пуши работают)","opt_hz_t":"Макс. герцовка в играх","opt_hz_d":"С откатом LTPO через settings delete","opt_60_t":"60 Гц в Powersave","opt_60_d":"Снижать частоту экрана в режиме экономии","opt_anim_t":"Отключать анимации","opt_anim_d":"Убирать системные анимации во время игры","sec_backup":"Бэкап профиля (Экспорт / Импорт)","backup_t":"Резервная копия настроек","backup_d":"Игры, Downscale/FPS, аудио-пресеты и исключения","btn_export":"Экспорт","btn_import":"Импорт","reset_t":"Сбросить все твики","reset_d":"Вернуть Auto, герцовку, PowerHAL и разморозить всё","btn_reset":"Сбросить","tab_home":"Обзор","tab_games":"Игры","tab_settings":"Настройки","waiting_game":"Ожидание запуска игры","games_in_db":"игр в базе","heat":"Нагрев","hz_unit":"Гц","search_ph":"Поиск приложения или com.example.game","boost_btn":"▶ Буст","opt_btn":"+ Оптимизировать","game_tag":"Игра","saved_toast":"Настройка сохранена","lang_toast":"Язык обновлён","sec_overlay":"Игровой оверлей (RedMagic HUD и Прицел)","ov_perm_t":"Разрешение поверх окон","ov_perm_d":"Требуется для показа прицела и мини-HUD поверх игр","ov_perm_btn":"Выдать","ov_cross_t":"Прицел по центру экрана","ov_cross_d":"Визуальное перекрестие (не затрагивает тач и память игры)","ov_s_cross":"Крест","ov_s_dot":"Точка","ov_s_circle":"Круг+точка","ov_c_green":"Зелёный","ov_c_red":"Красный","ov_c_cyan":"Голубой","ov_c_yellow":"Жёлтый","ov_sz_s":"Малый","ov_sz_m":"Средний","ov_sz_l":"Крупный","ov_hud_t":"Плавающий мини-HUD","ov_hud_d":"Компактная плашка в углу: режим, °C, Гц и Jank%","ov_game_t":"Только в играх (Авто)","ov_game_d":"Прятать прицел и HUD на рабочем столе и в приложениях","render_lbl":"Рендер","aud_auto_lbl":"Звук: Общий","aud_off_lbl":"Звук: Выкл","aud_st_off":"Статус: Выкл","aud_st_unsup":"Статус: Не поддерживается HAL","aud_st_ctrl":"Статус: Перехвачено OEM (Dolby/Dirac)","aud_st_wait":"Ожидание игры","aud_st_active":"Активен","aud_d_off":"Системный звук без обработки (сервис остановлен)","aud_d_footsteps":"10-band EQ + 3-band MBC: вытягивает тихие шаги (2.8–8 кГц), сжимает взрывы","aud_d_bass":"Плотный бас + headroom -2.5 дБ и brickwall-лимитер без хрипа","aud_d_clarity":"Чистая середина, разборчивый голос и мягкая динамика","aud_d_wait":"Пресет включится сам при запуске игры (музыка сейчас не трогается)","aud_d_unsup":"Прошивка заблокировала глобальные эффекты session 0","aud_d_ctrl":"Отключите встроенный Dolby/эквалайзер прошивки, чтобы отдать контроль","t_aud_off":"Игровой звук выключен","t_aud_applying":"Применяю: ","t_aud_err":"Ошибка аудио-движка","t_aud_hal_toast":"HAL заблокировал session 0 на этом устройстве","t_aud_game_on":"Звук: авто-включение только в играх","t_aud_game_off":"Звук: работает постоянно","gfx_prefix":"Фреймтайм","gfx_p95":"95p кадр","gfx_ms":"мс","ov_saved":"Оверлей обновлён","ov_need_perm":"Сначала выдайте разрешение «Поверх других окон»","btn_copy":"Копировать","btn_apply_text":"Применить текст","btn_hide":"Скрыть","t_net_err":"Ошибка связи с демоном","t_apply_fail":"Не удалось применить","t_art_start":"Запуск ART Deep Compile...","t_art_fail":"Ошибка ART","t_game_added":"Игра добавлена и оптимизирована","t_game_invalid":"Некорректный или системный пакет","t_game_removed":"Игра удалена из оптимизации","t_game_boost":"Буст + автозаморозка фона...","t_pick_game":"Выберите игру из списка или введите package","t_excl_added":"Добавлено в исключения","t_excl_invalid":"Некорректный пакет","t_excl_removed":"Удалено из исключений","t_unfrozen":"Все приложения разморожены","t_reset_done":"Твики сброшены, авторежим активен","t_backup_loaded":"Профиль загружен для бэкапа","t_backup_err":"Ошибка экспорта","t_copied":"Конфиг скопирован в буфер","t_copy_manual":"Скопируйте текст вручную","t_import_ok":"Бэкап применён и сохранён","t_import_err":"Ошибка импорта конфига","t_hwui_fail":"Не удалось переключить (нет HW Vulkan)","frozen_chip_pre":"Заморожено: ","autofreeze_lbl":"Автозаморозка","temp_na":"Температура: N/A","temp_cutoff_pre":" / порог ","cutoff_desc_pre":"Защита от перегрева (порог ","t_theme_auto":"Тема: Авто","t_theme_dark":"Тема: Carbon","t_theme_light":"Тема: Lab","t_theme_candy":"Тема: Candy Lab","t_theme_upd":"Тема обновлена","adv_gpu_detect":"GPU: определение...","adv_gpu_sub":"Подбор кастомных Vulkan-драйверов AdrenoTools под ваш чип","adv_note":"Кастомные .so драйверы (Turnip / PanVK / RADV) подключаются внутри эмуляторов (Eden, Citron, Dolphin, PPSSPP, ARMSX2, Vita3K, Winlator). Для обычных игр используйте ANGLE и GPU Production Driver выше.","adv_sub_sys":"Используйте системный драйвер + ANGLE (Vulkan)","adv_sub_adreno":"Поддерживаются кастомные Mesa Turnip и Qualcomm AdrenoTools драйверы","adv_sub_xclipse":"AMD RDNA GPU — поддерживается Mesa RADV Xclipse (Vulkan)","adv_sub_mali":"Поддерживаются PanVK / malisx2 поверх стокового kbase (/dev/mali0) без root","adv_no_custom":"Для этого GPU кастомные AdrenoTools-драйверы не требуются — используйте ANGLE (Vulkan) в карточке игры.","adv_d_turnip_boost":"Спец-сборка Mesa Turnip с бустом FPS (+15..49%) для Eden, Citron, Dolphin","adv_d_turnip":"Open-source Vulkan драйвер для Adreno 6xx / 7xx (Eden, Dolphin, PPSSPP, Vita3K, Winlator)","adv_d_radv":"Кастомный Vulkan драйвер для Samsung Xclipse 920 / 530 / 940 (Exynos 2200 / 1480 / 2400)","adv_d_malisx2":"Быстрый Vulkan драйвер для ARMSX2 (PS2), Dolphin, Eden и Vita3K-Plus","adv_d_panvk":"Сборки Mesa PanVK Vulkan 1.4 для Mali Bifrost, Valhall и Immortalis","opt_coop_t":"OEM Co-op (в паре с Game Space)","opt_coop_d":"Отдаёт Гц/PowerHAL/GameManager встроенному бустеру (RedMagic, iQOO, Xiaomi), оставляя заморозку, сеть, RAM и звук","bat_opt_t":"Исключение из оптимизации батареи","bat_opt_d":"Чтобы прошивка не закрывала звук и оверлей в фоне","bat_opt_btn":"Настроить"},"en":{"sec_theme":"Appearance / Theme","sec_lang":"Language","lang_title":"Interface Language","lang_desc":"Auto-detect (8 languages)","eyebrow_profile":"Profile","m_cpu":"Processor","m_bat":"Battery","m_disp":"Display & Thermal","m_sys":"System","sec_add_game":"Add & Optimize Game","btn_add":"Add","add_game_desc":"Instantly applies GameManager, ART speed-profile, Adreno Driver, and background auto-freeze on launch","sec_my_games":"My Games","sec_other_apps":"Installed Apps","games_loading":"Loading installed games...","apps_loading":"Loading apps list...","no_games_yet":"No installed games added yet — pick one below","nothing_found":"Nothing found","shown_60_pre":"Showing 60 of ","shown_60_post":" — use search above","sec_freeze":"Background Auto-Freeze (Hail Suspend)","freeze_title":"Auto-Freeze in Games","freeze_desc":"Automatically suspends background apps when a game starts","frozen_now":"Currently frozen","frozen_sub":"Automatically unfrozen when you exit the game","btn_unfreeze":"Unfreeze","sec_excl":"Exclusions (never freeze)","btn_excl":"Exclude","sec_audio":"Gaming Audio (0 ms • 10-band EQ + MBC)","aud_off":"Off","aud_footsteps":"Shooters","aud_bass":"Bass","aud_clarity":"Clear","aud_game_only":"Games Only (Auto)","aud_game_only_desc":"Enable DSP via Shizuku only inside games so music stays untouched","sec_opt":"Optimization (live hot-reload)","opt_lite":"Skip aggressive PowerHAL for lower heat","opt_driver":"Updatable GPU Production Driver (Adreno / Mali / Xclipse)","opt_hwui":"System 2D UI Renderer (Auto / SkiaVK / SkiaGL)","opt_art_d":"AOT game compilation (--full / --secondary-dex) & ART cache cleanup","btn_run":"Run","opt_dnd_t":"Gaming Do Not Disturb","opt_dnd_d":"Enable DND during games without overriding your DND","opt_gms_t":"GMS Gaming Idle","opt_gms_d":"Gently idle Google Play Services background jobs while gaming (keeps notifications)","opt_hz_t":"Max Refresh Rate in Games","opt_hz_d":"Clean LTPO rollback via settings delete","opt_60_t":"60 Hz in Powersave","opt_60_d":"Lower screen refresh rate in battery saver","opt_anim_t":"Disable Animations","opt_anim_d":"Turn off system animations while gaming","sec_backup":"Profile Backup (Export / Import)","backup_t":"Settings Backup","backup_d":"Games, Downscale/FPS, audio presets & exclusions","btn_export":"Export","btn_import":"Import","reset_t":"Reset All Tweaks","reset_d":"Restore Auto, refresh rate, PowerHAL & unfreeze all","btn_reset":"Reset","tab_home":"Overview","tab_games":"Games","tab_settings":"Settings","waiting_game":"Waiting for a game","games_in_db":"games in DB","heat":"Thermal","hz_unit":"Hz","search_ph":"Search app or com.example.game","boost_btn":"▶ Boost","opt_btn":"+ Optimize","game_tag":"Game","saved_toast":"Setting saved","lang_toast":"Language updated","sec_overlay":"Gaming Overlay (RedMagic HUD & Crosshair)","ov_perm_t":"Overlay Permission","ov_perm_d":"Required to display Crosshair and Mini-HUD over games","ov_perm_btn":"Grant","ov_cross_t":"Center Screen Crosshair","ov_cross_d":"Visual reticle overlay (zero touch or game memory impact)","ov_s_cross":"Cross","ov_s_dot":"Dot","ov_s_circle":"Circle+Dot","ov_c_green":"Green","ov_c_red":"Red","ov_c_cyan":"Cyan","ov_c_yellow":"Yellow","ov_sz_s":"Small","ov_sz_m":"Medium","ov_sz_l":"Large","ov_hud_t":"Floating Mini-HUD","ov_hud_d":"Compact corner pill: mode, °C, Hz & Jank%","ov_game_t":"Games Only (Auto)","ov_game_d":"Hide crosshair and HUD on home screen and regular apps","render_lbl":"Render","aud_auto_lbl":"Audio: Global","aud_off_lbl":"Audio: Off","aud_st_off":"Status: Off","aud_st_unsup":"Status: Unsupported by HAL","aud_st_ctrl":"Status: Hijacked by OEM (Dolby/Dirac)","aud_st_wait":"Waiting for game","aud_st_active":"Active","aud_d_off":"System audio untouched (service stopped)","aud_d_footsteps":"10-band EQ + 3-band MBC: boosts quiet footsteps (2.8–8 kHz), compresses blasts","aud_d_bass":"Punchy bass + -2.5 dB headroom & brickwall limiter with zero clipping","aud_d_clarity":"Clear mids, crisp voice & balanced dynamics","aud_d_wait":"Preset activates automatically when a game launches (music stays clean)","aud_d_unsup":"Firmware blocked global session 0 audio effects","aud_d_ctrl":"Disable built-in OEM Dolby/equalizer to release audio control","t_aud_off":"Gaming audio turned off","t_aud_applying":"Applying: ","t_aud_err":"Audio engine error","t_aud_hal_toast":"HAL blocked session 0 on this device","t_aud_game_on":"Audio: auto-enable in games only","t_aud_game_off":"Audio: always active","gfx_prefix":"Frametime","gfx_p95":"95p frame","gfx_ms":"ms","ov_saved":"Overlay updated","ov_need_perm":"Grant \"Display over other apps\" permission first","btn_copy":"Copy","btn_apply_text":"Apply Text","btn_hide":"Hide","t_net_err":"Daemon connection error","t_apply_fail":"Failed to apply","t_art_start":"Starting ART Deep Compile...","t_art_fail":"ART error","t_game_added":"Game added and optimized","t_game_invalid":"Invalid or system package","t_game_removed":"Game removed from optimization","t_game_boost":"Boosting + auto-freezing background...","t_pick_game":"Pick a game from the list or enter a package name","t_excl_added":"Added to exclusions","t_excl_invalid":"Invalid package","t_excl_removed":"Removed from exclusions","t_unfrozen":"All apps unfrozen","t_reset_done":"Tweaks reset, Auto mode active","t_backup_loaded":"Profile loaded for backup","t_backup_err":"Export error","t_copied":"Config copied to clipboard","t_copy_manual":"Copy text manually","t_import_ok":"Backup applied and saved","t_import_err":"Config import error","t_hwui_fail":"Switch failed (no HW Vulkan)","frozen_chip_pre":"Frozen: ","autofreeze_lbl":"Auto-Freeze","temp_na":"Temp: N/A","temp_cutoff_pre":" / limit ","cutoff_desc_pre":"Thermal protection (limit ","t_theme_auto":"Theme: Auto","t_theme_dark":"Theme: Carbon","t_theme_light":"Theme: Lab","t_theme_candy":"Theme: Candy Lab","t_theme_upd":"Theme updated","adv_gpu_detect":"GPU: detecting...","adv_gpu_sub":"Recommended custom AdrenoTools Vulkan drivers for your SoC","adv_note":"Custom .so drivers (Turnip / PanVK / RADV) are loaded inside emulators (Eden, Citron, Dolphin, PPSSPP, ARMSX2, Vita3K, Winlator). For native Android games, use ANGLE and GPU Production Driver above.","adv_sub_sys":"Use system driver + ANGLE (Vulkan)","adv_sub_adreno":"Supports custom Mesa Turnip & Qualcomm AdrenoTools drivers","adv_sub_xclipse":"AMD RDNA GPU — supports Mesa RADV Xclipse (Vulkan)","adv_sub_mali":"Supports PanVK / malisx2 over stock kbase (/dev/mali0) without root","adv_no_custom":"No custom AdrenoTools driver needed for this GPU — use ANGLE (Vulkan) in the game card.","adv_d_turnip_boost":"Tuned Mesa Turnip build with FPS boost (+15–49%) for Eden, Citron, Dolphin","adv_d_turnip":"Open-source Vulkan driver for Adreno 6xx / 7xx (Eden, Dolphin, PPSSPP, Vita3K, Winlator)","adv_d_radv":"Custom Vulkan driver for Samsung Xclipse 920 / 530 / 940 (Exynos 2200 / 1480 / 2400)","adv_d_malisx2":"Fast Vulkan driver for ARMSX2 (PS2), Dolphin, Eden & Vita3K-Plus","adv_d_panvk":"Mesa PanVK Vulkan 1.4 builds for Mali Bifrost, Valhall & Immortalis","opt_coop_t":"OEM Co-op (Pair with Game Space)","opt_coop_d":"Defers Hz/PowerHAL/GameManager to built-in booster (RedMagic, iQOO, Xiaomi), keeping app freeze, network, RAM & audio","bat_opt_t":"Battery Optimization Exemption","bat_opt_d":"Prevents OEM firmware from killing audio & overlay in background","bat_opt_btn":"Allow"},"es":{"sec_theme":"Apariencia / Tema","sec_lang":"Idioma / Language","lang_title":"Idioma de la interfaz","lang_desc":"Detección automática (8 idiomas)","eyebrow_profile":"Perfil","m_cpu":"Procesador","m_bat":"Batería","m_disp":"Pantalla y Calor","m_sys":"Sistema","sec_add_game":"Añadir y optimizar juego","btn_add":"Añadir","add_game_desc":"Aplica al instante GameManager, ART speed-profile, Adreno Driver y auto-congelación al iniciar","sec_my_games":"Mis juegos","sec_other_apps":"Apps instaladas","games_loading":"Cargando juegos instalados...","apps_loading":"Cargando lista de apps...","no_games_yet":"Aún no hay juegos añadidos — elige abajo","nothing_found":"Sin resultados","shown_60_pre":"Mostrando 60 de ","shown_60_post":" — usa el buscador","sec_freeze":"Auto-congelación en segundo plano (Hail)","freeze_title":"Auto-congelar en juegos","freeze_desc":"Suspende automáticamente apps en segundo plano al abrir un juego","frozen_now":"Congeladas ahora","frozen_sub":"Se descongelan solas al salir del juego","btn_unfreeze":"Descongelar","sec_excl":"Exclusiones (no congelar)","btn_excl":"Excluir","sec_audio":"Audio Gaming (0 ms • EQ 10 bandas + MBC)","aud_off":"Apagado","aud_footsteps":"Shooters","aud_bass":"Graves","aud_clarity":"Claro","aud_game_only":"Solo en juegos (Auto)","aud_game_only_desc":"Activa el DSP vía Shizuku solo en juegos para no alterar la música","sec_opt":"Optimización (en vivo)","opt_lite":"Omitir PowerHAL agresivo para menos calor","opt_driver":"Driver GPU actualizable (Adreno / Mali / Xclipse)","opt_hwui":"Renderizador 2D del sistema (Auto / SkiaVK / SkiaGL)","opt_art_d":"Compilación AOT de juegos (--full / --secondary-dex) y limpieza ART","btn_run":"Ejecutar","opt_dnd_t":"No Molestar en juegos","opt_dnd_d":"Activa DND al jugar sin sobrescribir tu DND","opt_gms_t":"GMS Gaming Idle","opt_gms_d":"Pausa suavemente tareas de Google Play Services al jugar (mantiene notificaciones)","opt_hz_t":"Hz máximos en juegos","opt_hz_d":"Restauración LTPO limpia vía settings delete","opt_60_t":"60 Hz en Ahorro","opt_60_d":"Reduce la tasa de refresco en modo ahorro","opt_anim_t":"Desactivar animaciones","opt_anim_d":"Desactiva animaciones del sistema al jugar","sec_backup":"Copia de perfil (Exportar / Importar)","backup_t":"Respaldo de ajustes","backup_d":"Juegos, Downscale/FPS, audio y exclusiones","btn_export":"Exportar","btn_import":"Importar","reset_t":"Restablecer todo","reset_d":"Restaurar Auto, Hz, PowerHAL y descongelar todo","btn_reset":"Restablecer","tab_home":"Resumen","tab_games":"Juegos","tab_settings":"Ajustes","waiting_game":"Esperando un juego","games_in_db":"juegos en BD","heat":"Calor","hz_unit":"Hz","search_ph":"Buscar app o com.example.game","boost_btn":"▶ Impulsar","opt_btn":"+ Optimizar","game_tag":"Juego","saved_toast":"Ajuste guardado","lang_toast":"Idioma actualizado","sec_overlay":"Superposición Gaming (HUD y Mira)","ov_perm_t":"Permiso sobre otras apps","ov_perm_d":"Necesario para mostrar la mira y el mini-HUD sobre los juegos","ov_perm_btn":"Conceder","ov_cross_t":"Mira en el centro","ov_cross_d":"Retícula visual (sin tocar memoria ni entrada del juego)","ov_s_cross":"Cruz","ov_s_dot":"Punto","ov_s_circle":"Círculo+Punto","ov_c_green":"Verde","ov_c_red":"Rojo","ov_c_cyan":"Cian","ov_c_yellow":"Amarillo","ov_sz_s":"Pequeño","ov_sz_m":"Mediano","ov_sz_l":"Grande","ov_hud_t":"Mini-HUD flotante","ov_hud_d":"Barra compacta: modo, °C, Hz y Jank%","ov_game_t":"Solo en juegos (Auto)","ov_game_d":"Oculta la mira y el HUD fuera de los juegos","render_lbl":"Render","aud_auto_lbl":"Audio: Global","aud_off_lbl":"Audio: Apagado","aud_st_off":"Estado: Apagado","aud_st_unsup":"Estado: No soportado por HAL","aud_st_ctrl":"Estado: Tomado por OEM (Dolby/Dirac)","aud_st_wait":"Esperando juego","aud_st_active":"Activo","aud_d_off":"Audio del sistema sin procesar (servicio detenido)","aud_d_footsteps":"EQ 10 bandas + MBC: realza pasos suaves (2.8–8 kHz) y comprime explosiones","aud_d_bass":"Graves potentes + headroom -2.5 dB y limitador sin distorsión","aud_d_clarity":"Medios claros, voz nítida y dinámica equilibrada","aud_d_wait":"Se activa automáticamente al abrir un juego (música intacta)","aud_d_unsup":"El firmware bloqueó los efectos globales de sesión 0","aud_d_ctrl":"Desactiva el Dolby/ecualizador integrado del sistema para liberar control","t_aud_off":"Audio gaming desactivado","t_aud_applying":"Aplicando: ","t_aud_err":"Error del motor de audio","t_aud_hal_toast":"HAL bloqueó la sesión 0 en este dispositivo","t_aud_game_on":"Audio: activación automática solo en juegos","t_aud_game_off":"Audio: siempre activo","gfx_prefix":"Frametime","gfx_p95":"95p","gfx_ms":"ms","ov_saved":"Superposición actualizada","ov_need_perm":"Concede primero el permiso «Mostrar sobre otras apps»","btn_copy":"Copiar","btn_apply_text":"Aplicar texto","btn_hide":"Ocultar","t_net_err":"Error de conexión con el demonio","t_apply_fail":"No se pudo aplicar","t_art_start":"Iniciando ART Deep Compile...","t_art_fail":"Error de ART","t_game_added":"Juego añadido y optimizado","t_game_invalid":"Paquete inválido o de sistema","t_game_removed":"Juego quitado de optimización","t_game_boost":"Impulsando + congelando fondo...","t_pick_game":"Elige un juego de la lista o escribe el paquete","t_excl_added":"Añadido a exclusiones","t_excl_invalid":"Paquete inválido","t_excl_removed":"Quitado de exclusiones","t_unfrozen":"Todas las apps descongeladas","t_reset_done":"Ajustes restablecidos, modo Auto activo","t_backup_loaded":"Perfil cargado para respaldo","t_backup_err":"Error al exportar","t_copied":"Configuración copiada","t_copy_manual":"Copia el texto manualmente","t_import_ok":"Respaldo aplicado y guardado","t_import_err":"Error al importar configuración","t_hwui_fail":"No se pudo cambiar (sin HW Vulkan)","frozen_chip_pre":"Congeladas: ","autofreeze_lbl":"Auto-Congelar","temp_na":"Temp: N/A","temp_cutoff_pre":" / límite ","cutoff_desc_pre":"Protección térmica (límite ","t_theme_auto":"Tema: Auto","t_theme_dark":"Tema: Carbon","t_theme_light":"Tema: Lab","t_theme_candy":"Tema: Candy Lab","t_theme_upd":"Tema actualizado","adv_gpu_detect":"GPU: detectando...","adv_gpu_sub":"Drivers Vulkan AdrenoTools recomendados para tu chip","adv_note":"Los drivers .so personalizados (Turnip / PanVK / RADV) se cargan dentro de emuladores (Eden, Citron, Dolphin, PPSSPP, ARMSX2, Vita3K, Winlator). Para juegos nativos usa ANGLE y el driver de producción arriba.","adv_sub_sys":"Usa el driver del sistema + ANGLE (Vulkan)","adv_sub_adreno":"Compatible con drivers Mesa Turnip y Qualcomm AdrenoTools","adv_sub_xclipse":"GPU AMD RDNA — compatible con Mesa RADV Xclipse (Vulkan)","adv_sub_mali":"Compatible con PanVK / malisx2 sobre kbase (/dev/mali0) sin root","adv_no_custom":"No se requieren drivers AdrenoTools para esta GPU — usa ANGLE (Vulkan) en la tarjeta del juego.","adv_d_turnip_boost":"Compilación Mesa Turnip con mejora de FPS (+15–49%) para Eden, Citron y Dolphin","adv_d_turnip":"Driver Vulkan open-source para Adreno 6xx / 7xx (Eden, Dolphin, PPSSPP, Vita3K, Winlator)","adv_d_radv":"Driver Vulkan para Samsung Xclipse 920 / 530 / 940 (Exynos 2200 / 1480 / 2400)","adv_d_malisx2":"Driver Vulkan rápido para ARMSX2 (PS2), Dolphin, Eden y Vita3K-Plus","adv_d_panvk":"Compilaciones Mesa PanVK Vulkan 1.4 para Mali Bifrost, Valhall e Immortalis","opt_coop_t":"OEM Co-op (junto con Game Space)","opt_coop_d":"Deja Hz/PowerHAL/GameManager al booster nativo (RedMagic, iQOO, Xiaomi) y mantiene congelación, red, RAM y audio","bat_opt_t":"Exención de optimización de batería","bat_opt_d":"Evita que el sistema cierre el audio y el overlay en segundo plano","bat_opt_btn":"Permitir"},"pt":{"sec_theme":"Aparência / Tema","sec_lang":"Idioma / Language","lang_title":"Idioma da interface","lang_desc":"Detecção automática (8 idiomas)","eyebrow_profile":"Perfil","m_cpu":"Processador","m_bat":"Bateria","m_disp":"Tela e Calor","m_sys":"Sistema","sec_add_game":"Adicionar e otimizar jogo","btn_add":"Adicionar","add_game_desc":"Aplica na hora GameManager, ART speed-profile, Adreno Driver e auto-congelamento ao abrir","sec_my_games":"Meus jogos","sec_other_apps":"Apps instalados","games_loading":"Carregando jogos instalados...","apps_loading":"Carregando lista de apps...","no_games_yet":"Nenhum jogo adicionado ainda — escolha abaixo","nothing_found":"Nada encontrado","shown_60_pre":"Mostrando 60 de ","shown_60_post":" — use a busca acima","sec_freeze":"Auto-congelamento em segundo plano (Hail)","freeze_title":"Auto-congelar em jogos","freeze_desc":"Suspende automaticamente apps em segundo plano ao iniciar um jogo","frozen_now":"Congelados agora","frozen_sub":"Descongelam sozinhos ao sair do jogo","btn_unfreeze":"Descongelar","sec_excl":"Exclusões (não congelar)","btn_excl":"Excluir","sec_audio":"Áudio Gamer (0 ms • EQ 10 bandas + MBC)","aud_off":"Desl.","aud_footsteps":"FPS","aud_bass":"Graves","aud_clarity":"Limpo","aud_game_only":"Apenas em jogos (Auto)","aud_game_only_desc":"Ativa o DSP via Shizuku só nos jogos para manter a música intacta","sec_opt":"Otimização (em tempo real)","opt_lite":"Ignorar PowerHAL agressivo para menos calor","opt_driver":"Driver GPU atualizável (Adreno / Mali / Xclipse)","opt_hwui":"Renderizador 2D do sistema (Auto / SkiaVK / SkiaGL)","opt_art_d":"Compilação AOT de jogos (--full / --secondary-dex) e limpeza ART","btn_run":"Executar","opt_dnd_t":"Não Perturbe em jogos","opt_dnd_d":"Ativa DND ao jogar sem sobrescrever o seu","opt_gms_t":"GMS Gaming Idle","opt_gms_d":"Reduz suavemente tarefas do Google Play Services ao jogar (mantém notificações)","opt_hz_t":"Hz máximos em jogos","opt_hz_d":"Restauração LTPO limpa via settings delete","opt_60_t":"60 Hz em Economia","opt_60_d":"Reduz a taxa de atualização no modo economia","opt_anim_t":"Desativar animações","opt_anim_d":"Desliga animações do sistema durante o jogo","sec_backup":"Backup de perfil (Exportar / Importar)","backup_t":"Backup das configurações","backup_d":"Jogos, Downscale/FPS, áudio e exclusões","btn_export":"Exportar","btn_import":"Importar","reset_t":"Redefinir todos os ajustes","reset_d":"Restaurar Auto, Hz, PowerHAL e descongelar tudo","btn_reset":"Redefinir","tab_home":"Início","tab_games":"Jogos","tab_settings":"Ajustes","waiting_game":"Aguardando um jogo","games_in_db":"jogos na base","heat":"Calor","hz_unit":"Hz","search_ph":"Buscar app ou com.example.game","boost_btn":"▶ Boost","opt_btn":"+ Otimizar","game_tag":"Jogo","saved_toast":"Configuração salva","lang_toast":"Idioma atualizado","sec_overlay":"Overlay Gamer (HUD e Mira)","ov_perm_t":"Permissão de sobreposição","ov_perm_d":"Necessária para exibir mira e mini-HUD sobre os jogos","ov_perm_btn":"Conceder","ov_cross_t":"Mira no centro da tela","ov_cross_d":"Retícula visual (sem afetar toque ou memória do jogo)","ov_s_cross":"Cruz","ov_s_dot":"Ponto","ov_s_circle":"Círculo+Ponto","ov_c_green":"Verde","ov_c_red":"Vermelho","ov_c_cyan":"Ciano","ov_c_yellow":"Amarelo","ov_sz_s":"Pequeno","ov_sz_m":"Médio","ov_sz_l":"Grande","ov_hud_t":"Mini-HUD flutuante","ov_hud_d":"Painel compacto no canto: modo, °C, Hz e Jank%","ov_game_t":"Apenas em jogos (Auto)","ov_game_d":"Oculta mira e HUD fora dos jogos","render_lbl":"Render","aud_auto_lbl":"Áudio: Global","aud_off_lbl":"Áudio: Desl.","aud_st_off":"Status: Desligado","aud_st_unsup":"Status: Não suportado pelo HAL","aud_st_ctrl":"Status: Controlado pelo OEM (Dolby/Dirac)","aud_st_wait":"Aguardando jogo","aud_st_active":"Ativo","aud_d_off":"Áudio do sistema sem processamento (serviço parado)","aud_d_footsteps":"EQ 10 bandas + MBC: realça passos baixos (2.8–8 kHz) e comprime explosões","aud_d_bass":"Graves fortes + headroom -2.5 dB e limitador sem distorção","aud_d_clarity":"Médios limpos, voz nítida e dinâmica equilibrada","aud_d_wait":"Ativa automaticamente ao abrir um jogo (música intacta)","aud_d_unsup":"Firmware bloqueou efeitos globais da sessão 0","aud_d_ctrl":"Desative o Dolby/equalizador nativo para liberar o controle","t_aud_off":"Áudio gamer desligado","t_aud_applying":"Aplicando: ","t_aud_err":"Erro no motor de áudio","t_aud_hal_toast":"HAL bloqueou a sessão 0 neste aparelho","t_aud_game_on":"Áudio: ativação automática só em jogos","t_aud_game_off":"Áudio: sempre ativo","gfx_prefix":"Frametime","gfx_p95":"95p","gfx_ms":"ms","ov_saved":"Overlay atualizado","ov_need_perm":"Conceda primeiro a permissão «Sobrepor a outros apps»","btn_copy":"Copiar","btn_apply_text":"Aplicar texto","btn_hide":"Ocultar","t_net_err":"Erro de conexão com o daemon","t_apply_fail":"Falha ao aplicar","t_art_start":"Iniciando ART Deep Compile...","t_art_fail":"Erro de ART","t_game_added":"Jogo adicionado e otimizado","t_game_invalid":"Pacote inválido ou do sistema","t_game_removed":"Jogo removido da otimização","t_game_boost":"Turbinando + congelando fundo...","t_pick_game":"Escolha um jogo da lista ou digite o pacote","t_excl_added":"Adicionado às exclusões","t_excl_invalid":"Pacote inválido","t_excl_removed":"Removido das exclusões","t_unfrozen":"Todos os apps descongelados","t_reset_done":"Ajustes redefinidos, modo Auto ativo","t_backup_loaded":"Perfil carregado para backup","t_backup_err":"Erro ao exportar","t_copied":"Configuração copiada","t_copy_manual":"Copie o texto manualmente","t_import_ok":"Backup aplicado e salvo","t_import_err":"Erro ao importar configuração","t_hwui_fail":"Falha ao trocar (sem HW Vulkan)","frozen_chip_pre":"Congelados: ","autofreeze_lbl":"Auto-Congelar","temp_na":"Temp: N/A","temp_cutoff_pre":" / limite ","cutoff_desc_pre":"Proteção térmica (limite ","t_theme_auto":"Tema: Auto","t_theme_dark":"Tema: Carbon","t_theme_light":"Tema: Lab","t_theme_candy":"Tema: Candy Lab","t_theme_upd":"Tema atualizado","adv_gpu_detect":"GPU: detectando...","adv_gpu_sub":"Drivers Vulkan AdrenoTools recomendados para o seu chip","adv_note":"Drivers .so customizados (Turnip / PanVK / RADV) são usados dentro de emuladores (Eden, Citron, Dolphin, PPSSPP, ARMSX2, Vita3K, Winlator). Para jogos nativos, use ANGLE e o Driver de Produção acima.","adv_sub_sys":"Use o driver do sistema + ANGLE (Vulkan)","adv_sub_adreno":"Suporta drivers Mesa Turnip e Qualcomm AdrenoTools","adv_sub_xclipse":"GPU AMD RDNA — suporta Mesa RADV Xclipse (Vulkan)","adv_sub_mali":"Suporta PanVK / malisx2 sobre kbase (/dev/mali0) sem root","adv_no_custom":"Drivers AdrenoTools não são necessários para esta GPU — use ANGLE (Vulkan) no cartão do jogo.","adv_d_turnip_boost":"Build Mesa Turnip otimizada (+15–49% FPS) para Eden, Citron e Dolphin","adv_d_turnip":"Driver Vulkan open-source para Adreno 6xx / 7xx (Eden, Dolphin, PPSSPP, Vita3K, Winlator)","adv_d_radv":"Driver Vulkan para Samsung Xclipse 920 / 530 / 940 (Exynos 2200 / 1480 / 2400)","adv_d_malisx2":"Driver Vulkan rápido para ARMSX2 (PS2), Dolphin, Eden e Vita3K-Plus","adv_d_panvk":"Builds Mesa PanVK Vulkan 1.4 para Mali Bifrost, Valhall e Immortalis","opt_coop_t":"OEM Co-op (junto com Game Space)","opt_coop_d":"Deixa Hz/PowerHAL/GameManager ao booster nativo (RedMagic, iQOO, Xiaomi), mantendo congelamento, rede, RAM e áudio","bat_opt_t":"Isenção de otimização de bateria","bat_opt_d":"Evita que o sistema feche o áudio e o overlay em segundo plano","bat_opt_btn":"Permitir"},"id":{"sec_theme":"Tampilan / Tema","sec_lang":"Bahasa / Language","lang_title":"Bahasa Antarmuka","lang_desc":"Deteksi otomatis (8 bahasa)","eyebrow_profile":"Profil","m_cpu":"Prosesor","m_bat":"Baterai","m_disp":"Layar & Suhu","m_sys":"Sistem","sec_add_game":"Tambah & Optimalkan Game","btn_add":"Tambah","add_game_desc":"Langsung menerapkan GameManager, ART speed-profile, Adreno Driver & auto-freeze latar belakang","sec_my_games":"Game Saya","sec_other_apps":"Aplikasi Terpasang","games_loading":"Memuat game terpasang...","apps_loading":"Memuat daftar aplikasi...","no_games_yet":"Belum ada game ditambahkan — pilih di bawah","nothing_found":"Tidak ditemukan","shown_60_pre":"Menampilkan 60 dari ","shown_60_post":" — gunakan pencarian","sec_freeze":"Auto-Freeze Latar Belakang (Hail)","freeze_title":"Auto-Freeze saat Main","freeze_desc":"Otomatis membekukan aplikasi latar belakang saat game berjalan","frozen_now":"Sedang dibekukan","frozen_sub":"Otomatis dicairkan kembali saat keluar game","btn_unfreeze":"Cairkan","sec_excl":"Pengecualian (jangan bekukan)","btn_excl":"Kecualikan","sec_audio":"Audio Gaming (0 ms • EQ 10-band + MBC)","aud_off":"Mati","aud_footsteps":"FPS","aud_bass":"Bass","aud_clarity":"Jernih","aud_game_only":"Hanya di Game (Otomatis)","aud_game_only_desc":"Aktifkan DSP via Shizuku hanya saat bermain agar musik tetap jernih","sec_opt":"Optimasi (langsung tersimpan)","opt_lite":"Lewati PowerHAL agresif agar lebih dingin","opt_driver":"Driver GPU Produksi (Adreno / Mali / Xclipse)","opt_hwui":"Renderer 2D Sistem (Auto / SkiaVK / SkiaGL)","opt_art_d":"Kompilasi AOT game (--full / --secondary-dex) & bersihkan cache ART","btn_run":"Jalankan","opt_dnd_t":"Mode Jangan Ganggu Game","opt_dnd_d":"Aktifkan DND saat main tanpa menimpa DND Anda","opt_gms_t":"GMS Gaming Idle","opt_gms_d":"Tidurkan tugas latar belakang Google Play Services saat main (notifikasi tetap masuk)","opt_hz_t":"Refresh Rate Maks di Game","opt_hz_d":"Pemulihan LTPO bersih lewat settings delete","opt_60_t":"60 Hz di Hemat Daya","opt_60_d":"Turunkan refresh rate saat mode hemat baterai","opt_anim_t":"Matikan Animasi","opt_anim_d":"Nonaktifkan animasi sistem selama bermain","sec_backup":"Cadangan Profil (Ekspor / Impor)","backup_t":"Cadangan Pengaturan","backup_d":"Game, Downscale/FPS, preset audio & pengecualian","btn_export":"Ekspor","btn_import":"Impor","reset_t":"Reset Semua Tweak","reset_d":"Pulihkan Auto, Hz, PowerHAL & cairkan semua app","btn_reset":"Reset","tab_home":"Ringkasan","tab_games":"Game","tab_settings":"Setelan","waiting_game":"Menunggu game dibuka","games_in_db":"game di DB","heat":"Suhu","hz_unit":"Hz","search_ph":"Cari aplikasi atau com.example.game","boost_btn":"▶ Boost","opt_btn":"+ Optimalkan","game_tag":"Game","saved_toast":"Setelan disimpan","lang_toast":"Bahasa diperbarui","sec_overlay":"Overlay Gaming (HUD & Crosshair)","ov_perm_t":"Izin Tampil di Atas App","ov_perm_d":"Diperlukan untuk menampilkan crosshair dan mini-HUD di atas game","ov_perm_btn":"Izinkan","ov_cross_t":"Crosshair Tengah Layar","ov_cross_d":"Retikel visual (tanpa menyentuh sentuhan atau memori game)","ov_s_cross":"Silang","ov_s_dot":"Titik","ov_s_circle":"Lingkaran+Titik","ov_c_green":"Hijau","ov_c_red":"Merah","ov_c_cyan":"Sian","ov_c_yellow":"Kuning","ov_sz_s":"Kecil","ov_sz_m":"Sedang","ov_sz_l":"Besar","ov_hud_t":"Mini-HUD Mengambang","ov_hud_d":"Panel ringkas di sudut: mode, °C, Hz & Jank%","ov_game_t":"Hanya di Game (Otomatis)","ov_game_d":"Sembunyikan crosshair & HUD di luar game","render_lbl":"Render","aud_auto_lbl":"Audio: Global","aud_off_lbl":"Audio: Mati","aud_st_off":"Status: Mati","aud_st_unsup":"Status: Tidak didukung HAL","aud_st_ctrl":"Status: Diambil OEM (Dolby/Dirac)","aud_st_wait":"Menunggu game","aud_st_active":"Aktif","aud_d_off":"Audio sistem asli (layanan berhenti)","aud_d_footsteps":"EQ 10-band + MBC: perjelas langkah kaki (2.8–8 kHz), redam ledakan","aud_d_bass":"Bass mantap + headroom -2.5 dB & limiter bebas pecah","aud_d_clarity":"Vokal jernih dan dinamika seimbang","aud_d_wait":"Otomatis aktif saat game dibuka (musik tetap bersih)","aud_d_unsup":"Firmware memblokir efek audio global session 0","aud_d_ctrl":"Matikan Dolby/equalizer bawaan agar kontrol kembali","t_aud_off":"Audio gaming dimatikan","t_aud_applying":"Menerapkan: ","t_aud_err":"Kesalahan mesin audio","t_aud_hal_toast":"HAL memblokir session 0 di perangkat ini","t_aud_game_on":"Audio: otomatis hanya di game","t_aud_game_off":"Audio: aktif terus-menerus","gfx_prefix":"Frametime","gfx_p95":"95p","gfx_ms":"ms","ov_saved":"Overlay diperbarui","ov_need_perm":"Berikan izin \"Tampilkan di atas aplikasi lain\" dulu","btn_copy":"Salin","btn_apply_text":"Terapkan Teks","btn_hide":"Sembunyikan","t_net_err":"Gagal terhubung ke daemon","t_apply_fail":"Gagal menerapkan","t_art_start":"Memulai ART Deep Compile...","t_art_fail":"Kesalahan ART","t_game_added":"Game ditambahkan & dioptimalkan","t_game_invalid":"Paket tidak valid atau sistem","t_game_removed":"Game dihapus dari optimasi","t_game_boost":"Boost + membekukan latar belakang...","t_pick_game":"Pilih game dari daftar atau ketik nama paket","t_excl_added":"Ditambahkan ke pengecualian","t_excl_invalid":"Paket tidak valid","t_excl_removed":"Dihapus dari pengecualian","t_unfrozen":"Semua aplikasi dicairkan","t_reset_done":"Tweak direset, mode Auto aktif","t_backup_loaded":"Profil dimuat untuk cadangan","t_backup_err":"Gagal ekspor","t_copied":"Konfig disalin ke papan klip","t_copy_manual":"Salin teks secara manual","t_import_ok":"Cadangan diterapkan & disimpan","t_import_err":"Gagal impor konfig","t_hwui_fail":"Gagal beralih (tidak ada HW Vulkan)","frozen_chip_pre":"Beku: ","autofreeze_lbl":"Auto-Freeze","temp_na":"Suhu: N/A","temp_cutoff_pre":" / batas ","cutoff_desc_pre":"Proteksi panas (batas ","t_theme_auto":"Tema: Auto","t_theme_dark":"Tema: Carbon","t_theme_light":"Tema: Lab","t_theme_candy":"Tema: Candy Lab","t_theme_upd":"Tema diperbarui","adv_gpu_detect":"GPU: mendeteksi...","adv_gpu_sub":"Rekomendasi driver Vulkan AdrenoTools untuk chipset Anda","adv_note":"Driver .so kustom (Turnip / PanVK / RADV) dipasang di dalam emulator (Eden, Citron, Dolphin, PPSSPP, ARMSX2, Vita3K, Winlator). Untuk game Android biasa, gunakan ANGLE & Driver Produksi di atas.","adv_sub_sys":"Gunakan driver sistem + ANGLE (Vulkan)","adv_sub_adreno":"Mendukung driver Mesa Turnip & Qualcomm AdrenoTools","adv_sub_xclipse":"GPU AMD RDNA — mendukung Mesa RADV Xclipse (Vulkan)","adv_sub_mali":"Mendukung PanVK / malisx2 di atas kbase (/dev/mali0) tanpa root","adv_no_custom":"GPU ini tidak memerlukan driver AdrenoTools kustom — gunakan ANGLE (Vulkan) di kartu game.","adv_d_turnip_boost":"Build khusus Mesa Turnip (+15–49% FPS) untuk Eden, Citron, Dolphin","adv_d_turnip":"Driver Vulkan open-source untuk Adreno 6xx / 7xx (Eden, Dolphin, PPSSPP, Vita3K, Winlator)","adv_d_radv":"Driver Vulkan untuk Samsung Xclipse 920 / 530 / 940 (Exynos 2200 / 1480 / 2400)","adv_d_malisx2":"Driver Vulkan cepat untuk ARMSX2 (PS2), Dolphin, Eden & Vita3K-Plus","adv_d_panvk":"Build Mesa PanVK Vulkan 1.4 untuk Mali Bifrost, Valhall & Immortalis","opt_coop_t":"OEM Co-op (Bareng Game Space)","opt_coop_d":"Serahkan Hz/PowerHAL/GameManager ke booster bawaan (RedMagic, iQOO, Xiaomi), tetap jalankan freeze, jaringan, RAM & audio","bat_opt_t":"Pengecualian Optimasi Baterai","bat_opt_d":"Mencegah sistem menutup audio & overlay di latar belakang","bat_opt_btn":"Izinkan"},"tr":{"sec_theme":"Görünüm / Tema","sec_lang":"Dil / Language","lang_title":"Arayüz Dili","lang_desc":"Otomatik algılama (8 dil)","eyebrow_profile":"Profil","m_cpu":"İşlemci","m_bat":"Pil","m_disp":"Ekran ve Isı","m_sys":"Sistem","sec_add_game":"Oyun Ekle ve Optimize Et","btn_add":"Ekle","add_game_desc":"GameManager, ART speed-profile, Adreno sürücüsü ve oyunda arka plan dondurmayı anında uygular","sec_my_games":"Oyunlarım","sec_other_apps":"Yüklü Uygulamalar","games_loading":"Yüklü oyunlar yükleniyor...","apps_loading":"Uygulama listesi yükleniyor...","no_games_yet":"Henüz oyun eklenmedi — aşağıdan seçin","nothing_found":"Sonuç bulunamadı","shown_60_pre":"Toplam ","shown_60_post":" içinden 60 gösteriliyor — arama yapın","sec_freeze":"Arka Plan Otomatik Dondurma (Hail)","freeze_title":"Oyunlarda Otomatik Dondur","freeze_desc":"Oyun açıldığında arka plan uygulamalarını otomatik uyutur","frozen_now":"Şu an dondurulan","frozen_sub":"Oyundan çıkınca otomatik çözülür","btn_unfreeze":"Çöz","sec_excl":"İstisnalar (dondurma)","btn_excl":"Hariç Tut","sec_audio":"Oyun Sesi (0 ms • 10-bant EQ + MBC)","aud_off":"Kapalı","aud_footsteps":"FPS","aud_bass":"Bas","aud_clarity":"Net","aud_game_only":"Sadece Oyunlarda (Oto)","aud_game_only_desc":"Müziği bozmamak için DSP'yi Shizuku ile sadece oyunlarda açar","sec_opt":"Optimizasyon (anlık kayıt)","opt_lite":"Daha az ısı için sert PowerHAL'ı atla","opt_driver":"Güncellenebilir GPU Sürücüsü (Adreno / Mali / Xclipse)","opt_hwui":"Sistem 2D Arayüz İşleyici (Auto / SkiaVK / SkiaGL)","opt_art_d":"Oyunlar için AOT derleme (--full / --secondary-dex) ve ART önbellek temizliği","btn_run":"Çalıştır","opt_dnd_t":"Oyun Rahatsız Etme (DND)","opt_dnd_d":"Kendi DND ayarınızı bozmadan oyunda DND açar","opt_gms_t":"GMS Oyun Bekleme","opt_gms_d":"Oyundayken Google Play Hizmetleri arka plan işlerini yumuşakça uyutur (bildirimler çalışır)","opt_hz_t":"Oyunlarda Maks. Yenileme Hızı","opt_hz_d":"settings delete ile temiz LTPO geri dönüşü","opt_60_t":"Güç Tasarrufunda 60 Hz","opt_60_d":"Pil tasarrufunda ekran yenileme hızını düşürür","opt_anim_t":"Animasyonları Kapat","opt_anim_d":"Oyun sırasında sistem animasyonlarını kapatır","sec_backup":"Profil Yedeği (Dışa / İçe Aktar)","backup_t":"Ayar Yedeği","backup_d":"Oyunlar, Downscale/FPS, ses profilleri ve istisnalar","btn_export":"Dışa Aktar","btn_import":"İçe Aktar","reset_t":"Tüm Ayarları Sıfırla","reset_d":"Auto, Hz, PowerHAL'ı geri yükle ve tümünü çöz","btn_reset":"Sıfırla","tab_home":"Özet","tab_games":"Oyunlar","tab_settings":"Ayarlar","waiting_game":"Oyun bekleniyor","games_in_db":"oyun kayıtlı","heat":"Isı","hz_unit":"Hz","search_ph":"Uygulama veya com.example.game ara","boost_btn":"▶ Boost","opt_btn":"+ Optimize Et","game_tag":"Oyun","saved_toast":"Ayar kaydedildi","lang_toast":"Dil güncellendi","sec_overlay":"Oyun Arayüzü (HUD ve Nişangâh)","ov_perm_t":"Üstte Gösterme İzni","ov_perm_d":"Oyunların üstünde nişangâh ve mini-HUD göstermek için gerekli","ov_perm_btn":"İzin Ver","ov_cross_t":"Ekran Ortası Nişangâh","ov_cross_d":"Görsel nişangâh (dokunmaya ve oyun belleğine dokunmaz)","ov_s_cross":"Artı","ov_s_dot":"Nokta","ov_s_circle":"Daire+Nokta","ov_c_green":"Yeşil","ov_c_red":"Kırmızı","ov_c_cyan":"Camgöbeği","ov_c_yellow":"Sarı","ov_sz_s":"Küçük","ov_sz_m":"Orta","ov_sz_l":"Büyük","ov_hud_t":"Yüzen Mini-HUD","ov_hud_d":"Köşede kompakt panel: mod, °C, Hz ve Jank%","ov_game_t":"Sadece Oyunlarda (Oto)","ov_game_d":"Ana ekranda ve uygulamalarda gizle","render_lbl":"İşleyici","aud_auto_lbl":"Ses: Genel","aud_off_lbl":"Ses: Kapalı","aud_st_off":"Durum: Kapalı","aud_st_unsup":"Durum: HAL desteklemiyor","aud_st_ctrl":"Durum: OEM (Dolby/Dirac) devraldı","aud_st_wait":"Oyun bekleniyor","aud_st_active":"Aktif","aud_d_off":"Sistem sesi işlenmiyor (servis durdu)","aud_d_footsteps":"10-bant EQ + MBC: ayak seslerini (2.8–8 kHz) yükseltir, patlamaları dengeler","aud_d_bass":"Güçlü bas + -2.5 dB headroom ve bozulmasız sınırlayıcı","aud_d_clarity":"Net orta frekanslar, anlaşılır ses ve dengeli dinamik","aud_d_wait":"Oyun açılınca otomatik devreye girer (müzik etkilenmez)","aud_d_unsup":"Yazılım global session 0 ses efektlerini engelledi","aud_d_ctrl":"Kontrolü vermek için yerleşik Dolby/ekolayzeri kapatın","t_aud_off":"Oyun sesi kapatıldı","t_aud_applying":"Uygulanıyor: ","t_aud_err":"Ses motoru hatası","t_aud_hal_toast":"HAL bu cihazda session 0'ı engelledi","t_aud_game_on":"Ses: sadece oyunlarda otomatik","t_aud_game_off":"Ses: her zaman aktif","gfx_prefix":"Kare süresi","gfx_p95":"95p","gfx_ms":"ms","ov_saved":"Arayüz güncellendi","ov_need_perm":"Önce \"Diğer uygulamaların üzerinde göster\" iznini verin","btn_copy":"Kopyala","btn_apply_text":"Metni Uygula","btn_hide":"Gizle","t_net_err":"Daemon bağlantı hatası","t_apply_fail":"Uygulanamadı","t_art_start":"ART Deep Compile başlatılıyor...","t_art_fail":"ART hatası","t_game_added":"Oyun eklendi ve optimize edildi","t_game_invalid":"Geçersiz veya sistem paketi","t_game_removed":"Oyun optimizasyondan çıkarıldı","t_game_boost":"Hızlandırılıyor + arka plan donduruluyor...","t_pick_game":"Listeden bir oyun seçin veya paket adını yazın","t_excl_added":"İstisnalara eklendi","t_excl_invalid":"Geçersiz paket","t_excl_removed":"İstisnalardan çıkarıldı","t_unfrozen":"Tüm uygulamalar çözüldü","t_reset_done":"Ayarlar sıfırlandı, Oto mod aktif","t_backup_loaded":"Profil yedekleme için yüklendi","t_backup_err":"Dışa aktarma hatası","t_copied":"Ayar panoya kopyalandı","t_copy_manual":"Metni elle kopyalayın","t_import_ok":"Yedek uygulandı ve kaydedildi","t_import_err":"İçe aktarma hatası","t_hwui_fail":"Değiştirilemedi (HW Vulkan yok)","frozen_chip_pre":"Dondurulan: ","autofreeze_lbl":"Oto-Dondur","temp_na":"Sıcaklık: N/A","temp_cutoff_pre":" / sınır ","cutoff_desc_pre":"Isı koruması (sınır ","t_theme_auto":"Tema: Oto","t_theme_dark":"Tema: Carbon","t_theme_light":"Tema: Lab","t_theme_candy":"Tema: Candy Lab","t_theme_upd":"Tema güncellendi","adv_gpu_detect":"GPU: algılanıyor...","adv_gpu_sub":"İşlemciniz için önerilen özel AdrenoTools Vulkan sürücüleri","adv_note":"Özel .so sürücüleri (Turnip / PanVK / RADV) emülatörlerin içinde yüklenir (Eden, Citron, Dolphin, PPSSPP, ARMSX2, Vita3K, Winlator). Normal oyunlar için yukarıdaki ANGLE ve GPU Sürücüsünü kullanın.","adv_sub_sys":"Sistem sürücüsü + ANGLE (Vulkan) kullanın","adv_sub_adreno":"Özel Mesa Turnip ve Qualcomm AdrenoTools sürücülerini destekler","adv_sub_xclipse":"AMD RDNA GPU — Mesa RADV Xclipse (Vulkan) destekler","adv_sub_mali":"Rootsuz kbase (/dev/mali0) üzerinde PanVK / malisx2 destekler","adv_no_custom":"Bu GPU için özel AdrenoTools sürücüsü gerekmez — oyun kartında ANGLE (Vulkan) kullanın.","adv_d_turnip_boost":"Eden, Citron, Dolphin için FPS artışlı (+15–49%) Mesa Turnip derlemesi","adv_d_turnip":"Adreno 6xx / 7xx için açık kaynak Vulkan sürücüsü (Eden, Dolphin, PPSSPP, Vita3K, Winlator)","adv_d_radv":"Samsung Xclipse 920 / 530 / 940 için özel Vulkan sürücüsü (Exynos 2200 / 1480 / 2400)","adv_d_malisx2":"ARMSX2 (PS2), Dolphin, Eden ve Vita3K-Plus için hızlı Vulkan sürücüsü","adv_d_panvk":"Mali Bifrost, Valhall ve Immortalis için Mesa PanVK Vulkan 1.4 derlemeleri","opt_coop_t":"OEM Co-op (Game Space ile Birlikte)","opt_coop_d":"Hz/PowerHAL/GameManager'ı yerleşik güçlendiriciye (RedMagic, iQOO, Xiaomi) bırakır; dondurma, ağ, RAM ve sesi korur","bat_opt_t":"Pil Optimizasyonu İstisnası","bat_opt_d":"Sistemin arka planda ses ve katmanı kapatmasını önler","bat_opt_btn":"İzin ver"},"zh":{"sec_theme":"外观 / 主题","sec_lang":"语言 / Language","lang_title":"界面语言","lang_desc":"自动识别（8 种语言）","eyebrow_profile":"模式","m_cpu":"处理器","m_bat":"电池","m_disp":"屏幕与温控","m_sys":"系统","sec_add_game":"添加并优化游戏","btn_add":"添加","add_game_desc":"添加后立即应用 GameManager、ART 编译、Adreno 驱动，启动游戏时自动冻结后台","sec_my_games":"我的游戏","sec_other_apps":"已安装应用","games_loading":"正在加载已安装游戏...","apps_loading":"正在加载应用列表...","no_games_yet":"尚未添加已安装的游戏 — 请在下方选择","nothing_found":"未找到匹配项","shown_60_pre":"已显示前 60 / 共 ","shown_60_post":" 项 — 请使用上方搜索","sec_freeze":"后台自动冻结 (Hail Suspend)","freeze_title":"游戏时自动冻结","freeze_desc":"进入游戏时自动暂停后台应用","frozen_now":"当前已冻结","frozen_sub":"退出游戏后自动解冻","btn_unfreeze":"全部解冻","sec_excl":"白名单（不冻结）","btn_excl":"排除","sec_audio":"游戏音效 (0ms • 10段EQ + MBC)","aud_off":"关闭","aud_footsteps":"脚步声","aud_bass":"低音","aud_clarity":"清晰","aud_game_only":"仅在游戏中开启（自动）","aud_game_only_desc":"通过 Shizuku 仅在游戏内启用 DSP，不影响听音乐","sec_opt":"性能选项（实时生效）","opt_lite":"关闭激进 PowerHAL 以降低发热","opt_driver":"可更新 GPU 正式版驱动 (Adreno / Mali / Xclipse)","opt_hwui":"系统 2D 界面渲染器 (Auto / SkiaVK / SkiaGL)","opt_art_d":"游戏 AOT 深度编译 (--full / --secondary-dex) 并清理 ART 缓存","btn_run":"运行","opt_dnd_t":"游戏免打扰","opt_dnd_d":"游戏期间开启免打扰（不覆盖原有设置）","opt_gms_t":"GMS 游戏休眠","opt_gms_d":"游戏时温和暂停 Google Play 服务后台任务（不影响推送通知）","opt_hz_t":"游戏最高刷新率","opt_hz_d":"退出后通过 settings delete 恢复 LTPO","opt_60_t":"省电模式 60Hz","opt_60_d":"省电模式下降低屏幕刷新率","opt_anim_t":"关闭系统动画","opt_anim_d":"游戏时关闭窗口与过渡动画","sec_backup":"配置备份（导出 / 导入）","backup_t":"备份设置","backup_d":"游戏列表、分辨率/帧率、音效预设与白名单","btn_export":"导出","btn_import":"导入","reset_t":"重置所有优化","reset_d":"恢复自动模式、刷新率、PowerHAL 并解冻全部应用","btn_reset":"重置","tab_home":"概览","tab_games":"游戏","tab_settings":"设置","waiting_game":"等待启动游戏","games_in_db":"款游戏","heat":"温控","hz_unit":"Hz","search_ph":"搜索应用或包名 com.example.game","boost_btn":"▶ 加速","opt_btn":"+ 优化","game_tag":"游戏","saved_toast":"设置已保存","lang_toast":"语言已更新","sec_overlay":"游戏悬浮窗 (RedMagic HUD 与准星)","ov_perm_t":"悬浮窗权限","ov_perm_d":"需要授权以在游戏上层显示准星和迷你状态栏","ov_perm_btn":"去授权","ov_cross_t":"屏幕中心准星","ov_cross_d":"纯视觉辅助准星（不修改游戏内存与触控）","ov_s_cross":"十字","ov_s_dot":"圆点","ov_s_circle":"圆环+点","ov_c_green":"绿色","ov_c_red":"红色","ov_c_cyan":"青色","ov_c_yellow":"黄色","ov_sz_s":"小","ov_sz_m":"中","ov_sz_l":"大","ov_hud_t":"迷你性能悬浮窗","ov_hud_d":"角落紧凑状态条：模式、温度 °C、刷新率与 Jank%","ov_game_t":"仅在游戏内显示（自动）","ov_game_d":"在桌面和普通应用中自动隐藏准星与 HUD","render_lbl":"渲染","aud_auto_lbl":"音效: 全局","aud_off_lbl":"音效: 关闭","aud_st_off":"状态: 已关闭","aud_st_unsup":"状态: HAL 不支持","aud_st_ctrl":"状态: 已被系统音效接管 (Dolby/Dirac)","aud_st_wait":"等待游戏","aud_st_active":"运行中","aud_d_off":"系统原声输出（服务已停止）","aud_d_footsteps":"10段EQ + 3段MBC：增强脚步声 (2.8–8kHz)，压缩爆炸声","aud_d_bass":"澎湃低音 + -2.5dB 余量与硬限幅防破音","aud_d_clarity":"清晰中频人声与均衡动态","aud_d_wait":"启动游戏时自动开启（听音乐时保持原声）","aud_d_unsup":"系统固件已拦截全局 session 0 音效","aud_d_ctrl":"请关闭系统自带的杜比/均衡器以释放音频控制权","t_aud_off":"游戏音效已关闭","t_aud_applying":"正在应用: ","t_aud_err":"音频引擎出错","t_aud_hal_toast":"此设备的 HAL 阻止了 session 0","t_aud_game_on":"音效：仅在游戏中自动开启","t_aud_game_off":"音效：保持常开","gfx_prefix":"帧时间","gfx_p95":"95分位帧","gfx_ms":"ms","ov_saved":"悬浮窗已更新","ov_need_perm":"请先授予悬浮窗权限","btn_copy":"复制","btn_apply_text":"应用文本","btn_hide":"隐藏","t_net_err":"守护进程通信失败","t_apply_fail":"应用失败","t_art_start":"正在启动 ART 深度编译...","t_art_fail":"ART 编译出错","t_game_added":"已添加并优化游戏","t_game_invalid":"无效或系统包名","t_game_removed":"已从优化列表移除","t_game_boost":"正在加速并冻结后台...","t_pick_game":"请从列表选择游戏或输入包名","t_excl_added":"已加入白名单","t_excl_invalid":"无效包名","t_excl_removed":"已移出白名单","t_unfrozen":"已解冻全部应用","t_reset_done":"已重置所有优化，恢复自动模式","t_backup_loaded":"已加载配置用于备份","t_backup_err":"导出失败","t_copied":"配置已复制到剪贴板","t_copy_manual":"请手动复制文本","t_import_ok":"备份已应用并保存","t_import_err":"导入配置失败","t_hwui_fail":"切换失败（无硬件 Vulkan）","frozen_chip_pre":"已冻结: ","autofreeze_lbl":"自动冻结","temp_na":"温度: N/A","temp_cutoff_pre":" / 阈值 ","cutoff_desc_pre":"过热保护（阈值 ","t_theme_auto":"主题: 自动","t_theme_dark":"主题: Carbon","t_theme_light":"主题: Lab","t_theme_candy":"主题: Candy Lab","t_theme_upd":"主题已更新","adv_gpu_detect":"GPU: 检测中...","adv_gpu_sub":"为您的芯片推荐自定义 AdrenoTools Vulkan 驱动","adv_note":"自定义 .so 驱动 (Turnip / PanVK / RADV) 在模拟器内加载（Eden、Citron、Dolphin、PPSSPP、ARMSX2、Vita3K、Winlator）。普通手游请使用上方 ANGLE 与正式版驱动。","adv_sub_sys":"使用系统驱动 + ANGLE (Vulkan)","adv_sub_adreno":"支持自定义 Mesa Turnip 与高通 AdrenoTools 驱动","adv_sub_xclipse":"AMD RDNA GPU — 支持 Mesa RADV Xclipse (Vulkan)","adv_sub_mali":"支持免 Root 在原生 kbase (/dev/mali0) 上运行 PanVK / malisx2","adv_no_custom":"此 GPU 无需自定义 AdrenoTools 驱动 — 请在游戏卡片中启用 ANGLE (Vulkan)。","adv_d_turnip_boost":"针对 Eden、Citron、Dolphin 优化的 Mesa Turnip (+15–49% FPS)","adv_d_turnip":"适用于 Adreno 6xx / 7xx 的开源 Vulkan 驱动 (Eden, Dolphin, PPSSPP, Vita3K, Winlator)","adv_d_radv":"适用于三星 Xclipse 920 / 530 / 940 的 Vulkan 驱动 (Exynos 2200 / 1480 / 2400)","adv_d_malisx2":"适用于 ARMSX2 (PS2)、Dolphin、Eden 与 Vita3K-Plus 的高速 Vulkan 驱动","adv_d_panvk":"适用于 Mali Bifrost、Valhall 与 Immortalis 的 Mesa PanVK Vulkan 1.4 驱动","opt_coop_t":"OEM 协同模式（配合系统游戏空间）","opt_coop_d":"将刷新率/PowerHAL/GameManager 交给系统自带加速（红魔、iQOO、小米），保留后台冻结、网络、内存与音频优化","bat_opt_t":"忽略电池优化","bat_opt_d":"防止系统在后台杀掉游戏音频与悬浮窗服务","bat_opt_btn":"去设置"},"hi":{"sec_theme":"थीम / Appearance","sec_lang":"भाषा / Language","lang_title":"इंटरफ़ेस भाषा","lang_desc":"ऑटो-डिटेक्ट (8 भाषाएँ)","eyebrow_profile":"प्रोफ़ाइल","m_cpu":"प्रोसेसर","m_bat":"बैटरी","m_disp":"डिस्प्ले और तापमान","m_sys":"सिस्टम","sec_add_game":"गेम जोड़ें और ऑप्टिमाइज़ करें","btn_add":"जोड़ें","add_game_desc":"जोड़ते ही GameManager, ART speed-profile, Adreno ड्राइवर और गेम में ऑटो-फ़्रीज़ लागू होता है","sec_my_games":"मेरे गेम्स","sec_other_apps":"इंस्टॉल किए गए ऐप्स","games_loading":"इंस्टॉल किए गए गेम्स लोड हो रहे हैं...","apps_loading":"ऐप्स सूची लोड हो रही है...","no_games_yet":"अभी कोई गेम नहीं जोड़ा गया — नीचे से चुनें","nothing_found":"कुछ नहीं मिला","shown_60_pre":"कुल ","shown_60_post":" में से 60 दिखाए गए — ऊपर खोजें","sec_freeze":"बैकग्राउंड ऑटो-फ़्रीज़ (Hail Suspend)","freeze_title":"गेम में ऑटो-फ़्रीज़","freeze_desc":"गेम शुरू होने पर बैकग्राउंड ऐप्स अपने आप रुक जाते हैं","frozen_now":"अभी फ़्रीज़ हैं","frozen_sub":"गेम बंद करने पर अपने आप अनफ़्रीज़ हो जाते हैं","btn_unfreeze":"अनफ़्रीज़","sec_excl":"अपवाद (फ़्रीज़ न करें)","btn_excl":"छोड़ें","sec_audio":"गेमिंग ऑडियो (0ms • 10-band EQ + MBC)","aud_off":"बंद","aud_footsteps":"शूटर","aud_bass":"बास","aud_clarity":"क्लियर","aud_game_only":"केवल गेम्स में (ऑटो)","aud_game_only_desc":"Shizuku द्वारा केवल गेम में DSP चालू करें ताकि संगीत साफ़ रहे","sec_opt":"ऑप्टिमाइज़ेशन (लाइव सेव)","opt_lite":"कम गर्मी के लिए हल्का PowerHAL","opt_driver":"अपडेटेबल GPU ड्राइवर (Adreno / Mali / Xclipse)","opt_hwui":"सिस्टम 2D UI रेंडरर (Auto / SkiaVK / SkiaGL)","opt_art_d":"गेम्स का AOT कंपाइलेशन (--full / --secondary-dex) व ART कैश सफ़ाई","btn_run":"चलाएँ","opt_dnd_t":"गेमिंग DND","opt_dnd_d":"गेम के दौरान DND चालू करें","opt_gms_t":"GMS गेमिंग आइडल","opt_gms_d":"गेम के दौरान Google Play Services के बैकग्राउंड कार्य धीमे करें (नोटिफ़िकेशन सुरक्षित)","opt_hz_t":"गेम में अधिकतम रिफ्रेश रेट","opt_hz_d":"settings delete से LTPO सुरक्षित वापसी","opt_60_t":"Powersave में 60 Hz","opt_60_d":"बैटरी सेवर में स्क्रीन रिफ्रेश रेट कम करें","opt_anim_t":"एनिमेशन बंद करें","opt_anim_d":"गेम खेलते समय सिस्टम एनिमेशन बंद करें","sec_backup":"प्रोफ़ाइल बैकअप (एक्सपोर्ट / इम्पोर्ट)","backup_t":"सेटिंग्स बैकअप","backup_d":"गेम्स, Downscale/FPS, ऑडियो प्रीसेट और अपवाद","btn_export":"एक्सपोर्ट","btn_import":"इम्पोर्ट","reset_t":"सभी ट्वीक्स रीसेट करें","reset_d":"Auto, रिफ्रेश रेट, PowerHAL और सभी ऐप्स बहाल करें","btn_reset":"रीसेट","tab_home":"अवलोकन","tab_games":"गेम्स","tab_settings":"सेटिंग्स","waiting_game":"गेम शुरू होने की प्रतीक्षा","games_in_db":"गेम्स","heat":"तापमान","hz_unit":"Hz","search_ph":"ऐप या com.example.game खोजें","boost_btn":"▶ बूस्ट","opt_btn":"+ ऑप्टिमाइज़","game_tag":"गेम","saved_toast":"सेटिंग सहेजी गई","lang_toast":"भाषा बदल गई","sec_overlay":"गेमिंग ओवरले (RedMagic HUD व क्रॉसहेयर)","ov_perm_t":"ओवरले अनुमति","ov_perm_d":"गेम्स के ऊपर क्रॉसहेयर और मिनी-HUD दिखाने के लिए आवश्यक","ov_perm_btn":"अनुमति दें","ov_cross_t":"स्क्रीन सेंटर क्रॉसहेयर","ov_cross_d":"केवल विज़ुअल रेटिकल (टच या गेम मेमोरी पर कोई असर नहीं)","ov_s_cross":"क्रॉस","ov_s_dot":"डॉट","ov_s_circle":"सर्कल+डॉट","ov_c_green":"हरा","ov_c_red":"लाल","ov_c_cyan":"सियान","ov_c_yellow":"पीला","ov_sz_s":"छोटा","ov_sz_m":"मध्यम","ov_sz_l":"बड़ा","ov_hud_t":"फ्लोटिंग मिनी-HUD","ov_hud_d":"कोने में छोटा पैनल: मोड, °C, Hz और Jank%","ov_game_t":"केवल गेम्स में (ऑटो)","ov_game_d":"होम स्क्रीन और अन्य ऐप्स में क्रॉसहेयर/HUD छुपाएं","render_lbl":"रेंडर","aud_auto_lbl":"ऑडियो: ग्लोबल","aud_off_lbl":"ऑडियो: बंद","aud_st_off":"स्थिति: बंद","aud_st_unsup":"स्थिति: HAL द्वारा असमर्थित","aud_st_ctrl":"स्थिति: OEM (Dolby/Dirac) द्वारा नियंत्रित","aud_st_wait":"गेम की प्रतीक्षा","aud_st_active":"सक्रिय","aud_d_off":"सिस्टम ऑडियो बिना बदलाव के (सेवा बंद)","aud_d_footsteps":"10-band EQ + 3-band MBC: धीमे फ़ुटस्टेप्स बढ़ाता है (2.8–8 kHz)","aud_d_bass":"गहरा बास + -2.5 dB हेडरूम और क्लिपिंग-फ्री लिमिटर","aud_d_clarity":"साफ़ आवाज़ और संतुलित डायनामिक्स","aud_d_wait":"गेम शुरू होने पर अपने आप चालू होगा (संगीत साफ़ रहेगा)","aud_d_unsup":"फ़र्मवेयर ने ग्लोबल session 0 ऑडियो प्रभाव ब्लॉक किए","aud_d_ctrl":"नियंत्रण वापस लेने के लिए फ़ोन का Dolby/इक्वलाइज़र बंद करें","t_aud_off":"गेमिंग ऑडियो बंद किया गया","t_aud_applying":"लागू हो रहा है: ","t_aud_err":"ऑडियो इंजन त्रुटि","t_aud_hal_toast":"इस डिवाइस पर HAL ने session 0 ब्लॉक किया","t_aud_game_on":"ऑडियो: केवल गेम्स में ऑटो","t_aud_game_off":"ऑडियो: हमेशा सक्रिय","gfx_prefix":"फ़्रेमटाइम","gfx_p95":"95p फ़्रेम","gfx_ms":"ms","ov_saved":"ओवरले अपडेट हुआ","ov_need_perm":"पहले \"Display over other apps\" अनुमति दें","btn_copy":"कॉपी करें","btn_apply_text":"टेक्स्ट लागू करें","btn_hide":"छुपाएं","t_net_err":"डेमन कनेक्शन त्रुटि","t_apply_fail":"लागू करने में विफल","t_art_start":"ART Deep Compile शुरू हो रहा है...","t_art_fail":"ART त्रुटि","t_game_added":"गेम जोड़ा और ऑप्टिमाइज़ किया गया","t_game_invalid":"अमान्य या सिस्टम पैकेज","t_game_removed":"गेम ऑप्टिमाइज़ेशन से हटाया गया","t_game_boost":"बूस्ट + बैकग्राउंड ऑटो-फ़्रीज़...","t_pick_game":"सूची से गेम चुनें या पैकेज नाम दर्ज करें","t_excl_added":"अपवाद में जोड़ा गया","t_excl_invalid":"अमान्य पैकेज","t_excl_removed":"अपवाद से हटाया गया","t_unfrozen":"सभी ऐप्स अनफ़्रीज़ हुए","t_reset_done":"ट्वीक्स रीसेट, ऑटो मोड सक्रिय","t_backup_loaded":"बैकअप के लिए प्रोफ़ाइल लोड हुई","t_backup_err":"एक्सपोर्ट त्रुटि","t_copied":"कॉन्फ़िग क्लिपबोर्ड पर कॉपी हुआ","t_copy_manual":"टेक्स्ट मैन्युअल रूप से कॉपी करें","t_import_ok":"बैकअप लागू और सहेजा गया","t_import_err":"कॉन्फ़िग इम्पोर्ट त्रुटि","t_hwui_fail":"स्विच विफल (HW Vulkan उपलब्ध नहीं)","frozen_chip_pre":"फ़्रीज़: ","autofreeze_lbl":"ऑटो-फ़्रीज़","temp_na":"तापमान: N/A","temp_cutoff_pre":" / सीमा ","cutoff_desc_pre":"ओवरहीट सुरक्षा (सीमा ","t_theme_auto":"थीम: ऑटो","t_theme_dark":"थीम: Carbon","t_theme_light":"थीम: Lab","t_theme_candy":"थीम: Candy Lab","t_theme_upd":"थीम अपडेट हुई","adv_gpu_detect":"GPU: पहचान हो रही है...","adv_gpu_sub":"आपके चिप के लिए अनुशंसित AdrenoTools Vulkan ड्राइवर","adv_note":"कस्टम .so ड्राइवर (Turnip / PanVK / RADV) एमुलेटर के अंदर उपयोग होते हैं (Eden, Citron, Dolphin, PPSSPP, ARMSX2, Vita3K, Winlator)। सामान्य गेम्स के लिए ऊपर ANGLE व GPU ड्राइवर उपयोग करें।","adv_sub_sys":"सिस्टम ड्राइवर + ANGLE (Vulkan) उपयोग करें","adv_sub_adreno":"कस्टम Mesa Turnip और Qualcomm AdrenoTools ड्राइवर समर्थित हैं","adv_sub_xclipse":"AMD RDNA GPU — Mesa RADV Xclipse (Vulkan) समर्थित है","adv_sub_mali":"बिना Root kbase (/dev/mali0) पर PanVK / malisx2 समर्थित है","adv_no_custom":"इस GPU के लिए कस्टम AdrenoTools ड्राइवर आवश्यक नहीं — गेम कार्ड में ANGLE (Vulkan) चुनें।","adv_d_turnip_boost":"Eden, Citron, Dolphin के लिए FPS बूस्ट (+15–49%) वाला Mesa Turnip बिल्ड","adv_d_turnip":"Adreno 6xx / 7xx के लिए ओपन-सोर्स Vulkan ड्राइवर (Eden, Dolphin, PPSSPP, Vita3K, Winlator)","adv_d_radv":"Samsung Xclipse 920 / 530 / 940 के लिए Vulkan ड्राइवर (Exynos 2200 / 1480 / 2400)","adv_d_malisx2":"ARMSX2 (PS2), Dolphin, Eden और Vita3K-Plus के लिए तेज़ Vulkan ड्राइवर","adv_d_panvk":"Mali Bifrost, Valhall और Immortalis के लिए Mesa PanVK Vulkan 1.4 बिल्ड्स","opt_coop_t":"OEM Co-op (Game Space के साथ)","opt_coop_d":"Hz/PowerHAL/GameManager को बिल्ट-इन बूस्टर (RedMagic, iQOO, Xiaomi) पर छोड़ता है; फ्रीज़, नेटवर्क, RAM व ऑडियो चालू रखता है","bat_opt_t":"बैटरी ऑप्टिमाइज़ेशन छूट","bat_opt_d":"बैकग्राउंड में ऑडियो और ओवरले बंद होने से रोकता है","bat_opt_btn":"अनुमति दें"}};

function detectBrowserLang() {
  const nav = (navigator.language || 'en').toLowerCase();
  if (nav.startsWith('ru') || nav.startsWith('uk') || nav.startsWith('be') || nav.startsWith('kk')) return 'ru';
  if (nav.startsWith('es')) return 'es';
  if (nav.startsWith('pt')) return 'pt';
  if (nav.startsWith('id') || nav.startsWith('in')) return 'id';
  if (nav.startsWith('tr')) return 'tr';
  if (nav.startsWith('zh')) return 'zh';
  if (nav.startsWith('hi')) return 'hi';
  return 'en';
}

function getLangSetting() {
  try {
    if (window.ShizuI18n && typeof window.ShizuI18n.getLangSetting === 'function') {
      return window.ShizuI18n.getLangSetting() || 'auto';
    }
    return localStorage.getItem('shizu_lang') || 'auto';
  } catch (e) { return 'auto'; }
}

function getActiveLang() {
  const s = getLangSetting();
  if (I18N[s]) return s;
  try {
    if (window.ShizuI18n && typeof window.ShizuI18n.getResolvedLang === 'function') {
      const r = window.ShizuI18n.getResolvedLang();
      if (I18N[r]) return r;
    }
  } catch (e) {}
  return detectBrowserLang();
}

function tr(key) {
  const lang = getActiveLang();
  return (I18N[lang] && I18N[lang][key]) || I18N.en[key] || key;
}

function applyI18n() {
  const sel = document.getElementById('lang-select');
  if (sel) sel.value = getLangSetting();
  document.querySelectorAll('[data-i18n]').forEach(el => {
    const k = el.getAttribute('data-i18n');
    if (k) el.textContent = tr(k);
  });
  const gi = document.getElementById('game-input');
  if (gi) gi.placeholder = tr('search_ph');
  lastAdvisorKey = '';
}

function changeLanguage(val) {
  try { localStorage.setItem('shizu_lang', val); } catch (e) {}
  try {
    if (window.ShizuI18n && typeof window.ShizuI18n.setLang === 'function') {
      window.ShizuI18n.setLang(val);
    }
  } catch (e) {}
  applyI18n();
  renderGamesUI();
  syncAudioUI(false);
  syncOverlayUI();
  refresh();
  showToast(tr('lang_toast'));
}

const EXCLUDE_PRESETS = [
  ['Telegram', 'org.telegram.messenger'],
  ['WhatsApp', 'com.whatsapp'],
  ['Discord', 'com.discord'],
  ['Spotify', 'com.spotify.music'],
  ['Yandex Music', 'ru.yandex.music'],
  ['VK', 'com.vkontakte.android']
];

if (new URLSearchParams(location.search).get('embedded') === '1') {
  document.body.classList.add('embedded');
}

let installedApps = [];
let appMetaMap = {};
function refreshAppMeta() {
  try {
    if (window.ShizuAppMeta && typeof window.ShizuAppMeta.getAppMetaJson === 'function') {
      appMetaMap = JSON.parse(window.ShizuAppMeta.getAppMetaJson() || '{}');
    }
  } catch (e) {}
}
refreshAppMeta();
let toastTimer = null;
function showToast(msg) {
  const el = document.getElementById('toast');
  el.textContent = msg;
  el.classList.add('show');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.remove('show'), 2400);
}

function switchTab(name) {
  try { sessionStorage.setItem('shizu_tab', name); } catch (e) {}
  ['home', 'games', 'settings'].forEach(t => {
    document.getElementById('view-' + t).classList.toggle('active', t === name);
    document.getElementById('tab-' + t).classList.toggle('active', t === name);
  });
  if (name === 'games') loadInstalledApps();
  if (name === 'settings') { syncAudioUI(false); syncOverlayUI(); }
}

function updateSegmented(modeLower) {
  const idx = modeLower === 'gaming' ? 0 : (modeLower === 'powersaver' ? 2 : 1);
  document.getElementById('seg-thumb').style.transform = 'translateX(' + (idx * 100) + '%)';
  ['gaming', 'balanced', 'powersaver'].forEach(m => {
    document.getElementById('btn-' + m).classList.toggle('active', modeLower === m);
  });
}

const GAME_LABELS = {"com.CarXTech.highWay":"CarX Highway Racing","com.activision.callofduty.shooter":"Call of Duty: Mobile","com.blitzteam.battleprime":"Battle Prime","com.blizzard.diablo.immortal":"Diablo Immortal","com.clashoftitansandroid.india":"Clash of Titans (India)","com.dts.freefiremax":"Free Fire MAX","com.dts.freefireth":"Free Fire","com.ea.game.nfs14_row":"Need for Speed: No Limits","com.ea.gp.apexlegendsmobilefps":"Apex Legends Mobile","com.ea.gp.fifamobile":"EA Sports FC Mobile (FIFA Mobile)","com.epicgames.fortnite":"Fortnite","com.epicgames.portal":"Epic Games Store","com.gamedevltd.destinywarfare":"Infinity Ops","com.gameloft.android.ANMP.GloftA8HM":"Asphalt 8: Airborne","com.gameloft.android.ANMP.GloftA9HM":"Asphalt 9: Legends","com.garena.game.codm":"Call of Duty: Mobile (Garena)","com.garena.game.df":"Delta Force Garena","com.garena.game.ffi":"Free Fire (India)","com.garena.game.kgid":"Arena of Valor (Indonesia)","com.garena.game.kgms":"Arena of Valor (Malaysia/Singapore)","com.garena.game.kgph":"Arena of Valor (Philippines)","com.garena.game.kgth":"Arena of Valor (Thailand)","com.garena.game.kgtw":"Arena of Valor (Taiwan)","com.garena.game.kgvn":"Arena of Valor (Vietnam)","com.garena.game.kgvntest":"Arena of Valor (Vietnam Test)","com.garena.game.mho":"Monster Hunter Outlanders","com.kurogame.wutheringwaves.global":"Wuthering Waves (Global)","com.levelinfinite.aov":"Arena of Valor (Global, Level Infinite)","com.levelinfinite.hotta.gp":"Tower of Fantasy","com.levelinfinite.sgameGlobal":"Arena of Valor (Global)","com.madfingergames.legends":"Madfinger Games: Shadowgun Legends","com.miraclegames.farlight84":"Farlight84","com.mobile.legends":"Mobile Legends: Bang Bang","com.mobile.legends.usa":"Mobile Legends: Bang Bang.US","com.mobilelegends.mi":"Mobile Legends: Bang Bang","com.moonton.mobilelegends.huawei":"Mobile Legends: Bang Bang (Huawei AppGallery)","com.moonton.mobilelegends.samsung":"Mobile Legends: Bang Bang (Samsung Galaxy Store)","com.moonton.mobilelegends.ymzg":"决胜巅峰","com.nekki.shadowfight":"Shadow Fight 2","com.nekki.shadowfight3":"Shadow Fight 3","com.nekki.shadowfightarena":"Shadow Fight Arena","com.netease.newspike":"Blood Strike","com.netease.yysls":"Where Winds Meet","com.ngame.allstar.eu":"Arena of Valor (Europe)","com.pearlabyss.blackdesertm":"Black Desert Mobile","com.pearlabyss.blackdesertm.gl":"Black Desert Mobile (Global)","com.pikpok.dr2.play":"Dead Rising 2","com.proxima.dfm":"Delta Force Mobile","com.proximabeta.mf.uamo":"Arena Breakout","com.pubg.imobile":"PUBG Mobile (India)","com.pubg.krmobile":"PUBG Mobile (Korea)","com.pubg.newstate":"PUBG: New State","com.rekoo.pubgm":"PUBG Mobile (Rekoo)","com.riotgames.league.wildrift":"League of Legends: Wild Rift (Global)","com.riotgames.league.wildrifttw":"League of Legends: Wild Rift (Taiwan)","com.riotgames.league.wildriftvn":"League of Legends: Wild Rift (Vietnam)","com.supercell.brawlstars":"Brawl Stars","com.supercell.clashofclans":"Clash of Clans","com.supercell.squad":"Squad Busters","com.tencent.aovindia":"Arena of Valor (India, Tencent)","com.tencent.aovjp":"Arena of Valor (Japan, Tencent)","com.tencent.ig":"PUBG Mobile (Global)","com.tencent.lolm":"League of Legends: Wild Rift (China)","com.tencent.mhadv":"Monster Hunter Outlanders","com.tencent.ngame.chty":"Arena of Valor (China, Tencent)","com.tencent.ngjp":"Arena of Valor (Japan, Tencent)","com.tencent.tmgp.gnyx":"High Energy Heroes","com.tencent.tmgp.kr.codm":"Call of Duty: Mobile (Korea)","com.tencent.tmgp.pubgmhd":"Game for Peace","com.tencent.tmgp.sgame":"Honor of Kings (China)","com.vng.codmvn":"Call of Duty: Mobile (Vietnam)","com.vng.mlbbvn":"Mobile Legends: Bang Bang VNG","com.vng.pubgmobile":"PUBG Mobile (Vietnam)","com.miHoYo.GenshinImpact":"Genshin Impact","com.miHoYo.Yuanshen":"Genshin Impact (CN)","com.miHoYo.ys.bilibili":"Genshin Impact (Bilibili)","com.HoYoverse.hkrpgoversea":"Honkai: Star Rail","com.HoYoverse.Nap":"Zenless Zone Zero","com.axlebolt.standoff2":"Standoff 2","com.hottagames.nte":"Neverness to Everness","fi.twomenandadog.zombiecatchers":"Zombie Catchers"};
function shortName(pkg) {
  if (appMetaMap[pkg] && appMetaMap[pkg].label) return appMetaMap[pkg].label;
  if (GAME_LABELS[pkg]) return GAME_LABELS[pkg];
  const parts = pkg.split('.');
  const last = parts[parts.length - 1] || pkg;
  return last.charAt(0).toUpperCase() + last.slice(1);
}
let lastAdvisorKey = '';
function renderDriverAdvisor(gpuModel, socVendor, socModel) {
  const key = gpuModel + '|' + socVendor + '|' + socModel;
  if (key === lastAdvisorKey) return;
  lastAdvisorKey = key;
  const titleEl = document.getElementById('adv-gpu-title');
  const subEl = document.getElementById('adv-gpu-sub');
  const tierEl = document.getElementById('adv-tier-chip');
  const listEl = document.getElementById('adv-driver-list');
  if (!titleEl || !listEl) return;

  const g = (gpuModel || '').toLowerCase();
  const v = (socVendor || '').toLowerCase();
  const s = (socModel || '').toLowerCase();
  const displayGpu = (gpuModel && gpuModel !== 'Unknown GPU') ? gpuModel : (socModel || socVendor || 'GPU');
  titleEl.textContent = displayGpu;

  let tier = 'SYSTEM';
  let sub = tr('adv_sub_sys');
  const recs = [];

  if (g.includes('adreno') || v.includes('qualcomm')) {
    const is650or740 = g.includes('650') || g.includes('740') || s.includes('sm8250') || s.includes('sm8550');
    tier = is650or740 ? 'ADRENO TURNIP-Z' : 'ADRENO TURNIP';
    sub = tr('adv_sub_adreno');
    if (is650or740) {
      recs.push({
        name: 'TurnipZ (Adreno 650 / 740 Optimized)',
        desc: tr('adv_d_turnip_boost'),
        url: 'https://github.com/bmdhacks/armsx2-turnip'
      });
    }
    recs.push({
      name: 'Mesa Turnip / AdrenoTools (ARMSX2 & Emulators)',
      desc: tr('adv_d_turnip'),
      url: 'https://github.com/bmdhacks/armsx2-turnip'
    });
  } else if (g.includes('xclipse') || (v.includes('exynos') && (s.includes('2200') || s.includes('2400') || s.includes('1480')))) {
    tier = 'XCLIPSE RADV';
    sub = tr('adv_sub_xclipse');
    recs.push({
      name: 'RADV Xclipse (JimVulkan)',
      desc: tr('adv_d_radv'),
      url: 'https://github.com/JimVulkan/radv-xclipse'
    });
  } else if (g.includes('mali') || g.includes('immortalis') || v.includes('mediatek') || v.includes('tensor') || v.includes('exynos')) {
    const isModernMali = /g57|g68|g77|g78|g610|g710|g615|g715|g720|g725|g925|g1-ultra|immortalis/.test(g);
    tier = isModernMali ? 'MALI PANVK 1.4' : 'MALI BIFROST';
    sub = tr('adv_sub_mali');
    recs.push({
      name: 'malisx2 (Arm Mali kbase Vulkan)',
      desc: tr('adv_d_malisx2'),
      url: 'https://github.com/bmdhacks/malisx2/releases'
    });
    recs.push({
      name: 'FristOneRR PanVK / Wrapper (Mali)',
      desc: tr('adv_d_panvk'),
      url: 'https://github.com/FristOneRR-Admin/FristOneRR-Wrapperv1/releases'
    });
  }

  tierEl.textContent = tier;
  subEl.textContent = sub;
  listEl.innerHTML = '';
  if (recs.length === 0) {
    listEl.innerHTML = '<div class="row"><div class="row-desc">' + tr('adv_no_custom') + '</div></div>';
    return;
  }
  recs.forEach(item => {
    const row = document.createElement('div');
    row.className = 'row';
    const left = document.createElement('div');
    left.className = 'row-main';
    left.innerHTML = '<div class="row-title"></div><div class="row-desc"></div>';
    left.querySelector('.row-title').textContent = item.name;
    left.querySelector('.row-desc').textContent = item.desc;
    const link = document.createElement('a');
    link.className = 'pill-btn';
    link.href = item.url;
    link.target = '_blank';
    link.rel = 'noopener noreferrer';
    link.textContent = 'GitHub';
    link.style.textDecoration = 'none';
    row.appendChild(left);
    row.appendChild(link);
    listEl.appendChild(row);
  });
}

function isDetectedGame(pkg) {
  return !!(appMetaMap[pkg] && appMetaMap[pkg].game) || /dolphinemu|ppsspp|vita3k|aethersx2|armsx2|citron_emu|eden_emulator|winlator/i.test(pkg || '');
}

async function loadInstalledApps() {
  try {
    refreshAppMeta();
    const r = await fetch('/api/installed-apps');
    const d = await r.json();
    installedApps = d.apps || [];
    renderGamesUI();
  } catch (e) {}
}

function renderGamesUI() {
  const q = (document.getElementById('game-input').value || '').trim().toLowerCase();
  const filtered = installedApps.filter(a => {
    if (!q) return true;
    return a.pkg.toLowerCase().includes(q) || shortName(a.pkg).toLowerCase().includes(q);
  });
  const myGames = filtered.filter(a => a.is_game);
  const others = filtered.filter(a => !a.is_game).sort((a, b) => {
    const ga = isDetectedGame(a.pkg) ? 1 : 0;
    const gb = isDetectedGame(b.pkg) ? 1 : 0;
    if (ga !== gb) return gb - ga;
    return shortName(a.pkg).localeCompare(shortName(b.pkg));
  });

  document.getElementById('my-games-count').textContent = myGames.length;

  const myBox = document.getElementById('my-games-box');
  myBox.innerHTML = '';
  if (myGames.length === 0) {
    myBox.innerHTML = '<div class="row"><div class="row-desc">' + tr('no_games_yet') + '</div></div>';
  } else {
    myGames.forEach(a => {
      const card = document.createElement('div');
      card.className = 'game-card';

      const top = document.createElement('div');
      top.className = 'game-top';
      const left = document.createElement('div');
      left.className = 'row-main';
      left.innerHTML = '<div class="row-title"></div><div class="row-desc"></div>';
      left.querySelector('.row-title').textContent = shortName(a.pkg);
      left.querySelector('.row-desc').textContent = a.pkg;

      const acts = document.createElement('div');
      acts.className = 'row-actions';
      const play = document.createElement('button');
      play.className = 'pill-btn ok';
      play.textContent = tr('boost_btn');
      play.onclick = () => launchGame(a.pkg);

      const rm = document.createElement('button');
      rm.className = 'rm-btn';
      rm.textContent = '×';
      rm.onclick = () => removeGame(a.pkg);

      acts.appendChild(play);
      acts.appendChild(rm);
      top.appendChild(left);
      top.appendChild(acts);

      const tune = document.createElement('div');
      tune.className = 'tune-row';

      const dsSel = document.createElement('select');
      dsSel.className = 'tune-sel';
      [[100,tr('render_lbl')+' 100%'],[90,tr('render_lbl')+' 90%'],[85,tr('render_lbl')+' 85%'],[75,tr('render_lbl')+' 75%']].forEach(([v, lbl]) => {
        const opt = document.createElement('option');
        opt.value = v; opt.textContent = lbl;
        if ((a.downscale || 100) === v) opt.selected = true;
        dsSel.appendChild(opt);
      });

      const fpsSel = document.createElement('select');
      fpsSel.className = 'tune-sel';
      [[0,'FPS Auto'],[60,'60 FPS'],[90,'90 FPS'],[120,'120 FPS']].forEach(([v, lbl]) => {
        const opt = document.createElement('option');
        opt.value = v; opt.textContent = lbl;
        if ((a.fps || 0) === v) opt.selected = true;
        fpsSel.appendChild(opt);
      });

      const audSel = document.createElement('select');
      audSel.className = 'tune-sel';
      [['auto',tr('aud_auto_lbl')],['footsteps',tr('aud_footsteps')],['bass',tr('aud_bass')],['clarity',tr('aud_clarity')],['off',tr('aud_off_lbl')]].forEach(([v, lbl]) => {
        const opt = document.createElement('option');
        opt.value = v; opt.textContent = lbl;
        if ((a.audio || 'auto') === v) opt.selected = true;
        audSel.appendChild(opt);
      });

      const drvSel = document.createElement('select');
      drvSel.className = 'tune-sel';
      [['default','API: Auto'],['angle','ANGLE (Vulkan)'],['native','Native GLES']].forEach(([v, lbl]) => {
        const opt = document.createElement('option');
        opt.value = v; opt.textContent = lbl;
        if ((a.driver || 'default') === v) opt.selected = true;
        drvSel.appendChild(opt);
      });

      const onTune = () => tuneGame(a.pkg, Number(dsSel.value), Number(fpsSel.value), audSel.value, drvSel.value);
      dsSel.onchange = onTune;
      fpsSel.onchange = onTune;
      audSel.onchange = onTune;
      drvSel.onchange = onTune;

      tune.appendChild(dsSel);
      tune.appendChild(fpsSel);
      tune.appendChild(audSel);
      tune.appendChild(drvSel);

      card.appendChild(top);
      card.appendChild(tune);
      myBox.appendChild(card);
    });
  }

  const otherBox = document.getElementById('other-apps-box');
  otherBox.innerHTML = '';
  if (others.length === 0) {
    otherBox.innerHTML = '<div class="row"><div class="row-desc">' + tr('nothing_found') + '</div></div>';
  } else {
    others.slice(0, 60).forEach(a => {
      const row = document.createElement('div');
      row.className = 'row';
      const left = document.createElement('div');
      left.className = 'row-main';
      left.innerHTML = '<div class="row-title"></div><div class="row-desc"></div>';
      const titleEl = left.querySelector('.row-title');
      titleEl.textContent = shortName(a.pkg);
      if (isDetectedGame(a.pkg)) {
        const tag = document.createElement('span');
        tag.className = 'game-tag';
        tag.textContent = tr('game_tag');
        titleEl.appendChild(tag);
      }
      left.querySelector('.row-desc').textContent = a.pkg;

      const add = document.createElement('button');
      add.className = 'pill-btn';
      add.textContent = tr('opt_btn');
      add.onclick = () => addGame(a.pkg);

      row.appendChild(left);
      row.appendChild(add);
      otherBox.appendChild(row);
    });
    if (others.length > 60) {
      const more = document.createElement('div');
      more.className = 'row';
      more.innerHTML = '<div class="row-desc">' + tr('shown_60_pre') + others.length + tr('shown_60_post') + '</div>';
      otherBox.appendChild(more);
    }
  }
}

async function tuneGame(pkg, dsPct, fpsVal, audioPreset, glDriver) {
  const a = audioPreset || 'auto';
  const g = glDriver || 'default';
  const d = await apiPost('/api/games/tune/' + encodeURIComponent(pkg) + '/' + dsPct + '/' + fpsVal + '/' + encodeURIComponent(a) + '/' + encodeURIComponent(g));
  const gLbl = g === 'angle' ? ' / ANGLE→VK' : (g === 'native' ? ' / Native GLES' : '');
  showToast(d.ok ? (dsPct + '% / ' + (fpsVal ? fpsVal + ' FPS' : 'Auto') + (a !== 'auto' ? ' / ' + a : '') + gLbl) : tr('t_apply_fail'));
  await loadInstalledApps();
}

async function setHwuiRenderer(val) {
  const d = await apiPost('/api/renderer/' + encodeURIComponent(val));
  showToast(d.ok ? ('HWUI 2D Renderer: ' + val.toUpperCase()) : tr('t_hwui_fail'));
}

async function runArtMaintenance() {
  showToast(tr('t_art_start'));
  const d = await apiPost('/api/art/cleanup');
  showToast(d.ok ? ('ART: ' + d.queued + (d.cleaned ? ' • cleanup OK' : '')) : tr('t_art_fail'));
}

function renderExcludeUI(list) {
  const set = new Set(list || []);
  const chips = document.getElementById('exclude-chips');
  chips.innerHTML = '';
  EXCLUDE_PRESETS.forEach(([label, pkg]) => {
    const btn = document.createElement('button');
    btn.className = 'q-chip' + (set.has(pkg) ? ' added' : '');
    btn.textContent = (set.has(pkg) ? '✓ ' : '+ ') + label;
    btn.onclick = () => set.has(pkg) ? removeExcludePkg(pkg) : addExcludePkg(pkg);
    chips.appendChild(btn);
  });
  (list || []).forEach(pkg => {
    if (EXCLUDE_PRESETS.some(x => x[1] === pkg)) return;
    const btn = document.createElement('button');
    btn.className = 'q-chip added';
    btn.textContent = '✓ ' + shortName(pkg) + ' ×';
    btn.onclick = () => removeExcludePkg(pkg);
    chips.appendChild(btn);
  });
}

async function refresh() {
  try {
    const r = await fetch('/api/stats');
    const d = await r.json();

    document.getElementById('priv').textContent = d.privilege.includes('2000') ? 'Shizuku' : d.privilege;
    document.getElementById('dot').classList.toggle('warn', !!d.thermal_backed_off);

    document.getElementById('mode').textContent = d.mode;
    document.getElementById('auto-chip').textContent = d.manual_override ? 'Manual' : 'Auto';
    document.getElementById('freeze-chip').style.display = d.auto_freeze_bg ? 'inline-block' : 'none';
    document.getElementById('freeze-chip').textContent = d.frozen_count > 0 ? (tr('frozen_chip_pre') + d.frozen_count) : tr('autofreeze_lbl');
    document.getElementById('driver-chip').style.display = (d.has_gpu_driver && d.snapdragon_game_driver) ? 'inline-block' : 'none';
    document.getElementById('lite-chip').style.display = d.lite_mode ? 'inline-block' : 'none';
    const tc = document.getElementById('therm-chip');
    tc.style.display = d.thermal_backed_off ? 'inline-block' : 'none';
    tc.textContent = d.thermal_stage >= 2 ? 'Thermal S2 (Hz↓)' : 'Thermal S1 (Lite)';
    document.getElementById('pkg').textContent = d.active_pkg === 'None' ? tr('waiting_game') : (GAME_LABELS[d.active_pkg] || d.active_pkg);
    const gfxEl = document.getElementById('gfx-stat');
    if (d.mode === 'Gaming' && (d.fps !== null || d.jank_pct !== null || d.p95_ms !== null)) {
      gfxEl.style.display = 'block';
      const parts = [];
      if (d.fps !== null && d.fps !== undefined) parts.push(d.fps + ' FPS' + (d.frame_src ? ' (' + d.frame_src + ')' : ''));
      if (d.p95_ms !== null) parts.push(tr('gfx_p95') + ': ' + d.p95_ms + ' ' + tr('gfx_ms'));
      if (d.jank_pct !== null) parts.push('Jank: ' + d.jank_pct + '%');
      gfxEl.textContent = tr('gfx_prefix') + ' • ' + parts.join(' • ');
    } else {
      gfxEl.style.display = 'none';
    }
    updateSegmented(d.mode.toLowerCase());
    const heroCard = document.getElementById('hero-card');
    if (heroCard) heroCard.dataset.mode = d.mode.toLowerCase();
    const pidEl = document.getElementById('sys-pid');
    if (pidEl) pidEl.textContent = '#' + (d.pid || '—');
    const kerEl = document.getElementById('sys-kernel');
    if (kerEl) kerEl.textContent = (d.kernel || 'Linux').split('-')[0];
    const stgEl = document.getElementById('sys-stage');
    if (stgEl) stgEl.textContent = d.thermal_backed_off ? ('STAGE ' + (d.thermal_stage || 1)) : 'NOMINAL';
    pushTempSample(d.temp_c);

    document.getElementById('soc').textContent = d.soc_model || d.soc_vendor;
    const gpuTxt = (d.gpu_model && d.gpu_model !== 'Unknown GPU') ? d.gpu_model : d.soc_vendor;
    document.getElementById('topo').textContent = gpuTxt + ' • ' + d.topology;
    renderDriverAdvisor(d.gpu_model || '', d.soc_vendor || '', d.soc_model || '');
    document.getElementById('bat').textContent = d.battery + '%' + (d.charging ? ' ⚡' : '');
    document.getElementById('temp').textContent = d.temp_c === null ? tr('temp_na') : d.temp_c + '°C' + tr('temp_cutoff_pre') + d.temp_cutoff + '°C';
    const bar = document.getElementById('bat-bar');
    bar.style.width = Math.max(0, Math.min(100, d.battery)) + '%';
    bar.style.background = d.battery <= 15 ? 'var(--red)' : (d.battery <= 35 ? 'var(--amber)' : 'var(--green)');

    document.getElementById('hz').textContent = d.max_hz + ' ' + tr('hz_unit');
    document.getElementById('thermal').textContent = tr('heat') + ': ' + d.thermal_label;
    document.getElementById('android').textContent = 'Android ' + d.android.split(' ')[0];
    document.getElementById('games').textContent = d.rules_count + ' ' + tr('games_in_db');

    document.getElementById('frozen-num').textContent = d.frozen_count;
    document.getElementById('cutoff-desc').textContent = tr('cutoff_desc_pre') + d.temp_cutoff + '°C)';
    document.getElementById('row-snapdragon').style.display = d.has_gpu_driver ? 'flex' : 'none';
    const renSel = document.getElementById('sel-renderer');
    if (renSel && d.renderer) renSel.value = d.renderer;

    ['auto_freeze_bg','oem_coop_mode','lite_mode','snapdragon_game_driver','dnd_on_game','gms_gaming_idle','thermal_guard','force_refresh_rate','battery_saver_60hz','disable_animations'].forEach(k => {
      const el = document.getElementById('sw-' + k);
      if (el) el.checked = !!d[k];
    });
    renderExcludeUI(d.freeze_exclude);
  } catch (e) {}
}

async function setMode(m) {
  updateSegmented(m);
  const d = await apiPost('/api/profile/' + m);
  if (!d.ok) { showToast(tr('t_net_err')); refresh(); return; }
  const labels = { gaming: 'Performance', balanced: 'Balanced (Auto)', powersaver: 'Powersave' };
  showToast(labels[m] || tr('saved_toast'));
  refresh();
}

async function toggleOpt(key, checked) {
  const d = await apiPost('/api/toggle/' + key + '/' + (checked ? '1' : '0'));
  showToast(d.ok ? tr('saved_toast') : tr('t_net_err'));
  refresh();
}

async function addGame(pkg) {
  showToast(shortName(pkg) + '...');
  const d = await apiPost('/api/games/add/' + encodeURIComponent(pkg));
  showToast(d.ok ? tr('t_game_added') : tr('t_game_invalid'));
  await loadInstalledApps();
  refresh();
}

function addGameFromInput() {
  const inp = document.getElementById('game-input');
  const pkg = inp.value.trim();
  if (!pkg || !pkg.includes('.')) {
    showToast(tr('t_pick_game'));
    return;
  }
  inp.value = '';
  addGame(pkg);
}

async function removeGame(pkg) {
  const d = await apiPost('/api/games/remove/' + encodeURIComponent(pkg));
  showToast(d.ok ? tr('t_game_removed') : tr('t_net_err'));
  await loadInstalledApps();
  refresh();
}

async function launchGame(pkg) {
  showToast(tr('t_game_boost'));
  const d = await apiPost('/api/games/launch/' + encodeURIComponent(pkg));
  if (!d.ok) showToast(tr('t_net_err'));
  refresh();
}

async function addExcludePkg(pkg) {
  const d = await apiPost('/api/freeze-exclude/add/' + encodeURIComponent(pkg));
  showToast(d.ok ? tr('t_excl_added') : tr('t_excl_invalid'));
  refresh();
}

function addExcludeFromInput() {
  const inp = document.getElementById('exclude-input');
  const pkg = inp.value.trim();
  if (!pkg) return;
  inp.value = '';
  addExcludePkg(pkg);
}

async function removeExcludePkg(pkg) {
  const d = await apiPost('/api/freeze-exclude/remove/' + encodeURIComponent(pkg));
  showToast(d.ok ? tr('t_excl_removed') : tr('t_net_err'));
  refresh();
}

async function unfreezeAll() {
  const d = await apiPost('/api/unfreeze');
  showToast(d.ok ? tr('t_unfrozen') : tr('t_net_err'));
  refresh();
}

async function cleanTweaks() {
  if (window.ShizuAudio && typeof window.ShizuAudio.setPreset === 'function') { try { window.ShizuAudio.setPreset('off'); } catch (e) {} }
  const d = await apiPost('/api/clean');
  showToast(d.ok ? tr('t_reset_done') : tr('t_net_err'));
  refresh();
}

const AUDIO_PRESETS = { off: true, footsteps: true, bass: true, clarity: true };

function syncAudioUI(showFailureToast) {
  const sec = document.getElementById('audio-section');
  if (!sec || !window.ShizuAudio || typeof window.ShizuAudio.getStatusJson !== 'function') return;
  sec.style.display = 'block';
  try {
    const st = JSON.parse(window.ShizuAudio.getStatusJson() || '{}');
    const livePreset = st.running && AUDIO_PRESETS[st.preset] ? st.preset : 'off';
    ['off', 'footsteps', 'bass', 'clarity'].forEach(p => {
      const btn = document.getElementById('audio-' + p);
      if (btn) btn.classList.toggle('active', p === livePreset);
    });
    const sw = document.getElementById('sw-audio-game-only');
    if (sw) sw.checked = !!st.autoGameOnly;

    const engEl = document.getElementById('audio-engine');
    const descEl = document.getElementById('audio-desc');
    if (st.engine === 'unsupported') {
      if (engEl) engEl.textContent = tr('aud_st_unsup');
      if (descEl) descEl.textContent = st.error || tr('aud_d_unsup');
      if (showFailureToast) showToast(tr('t_aud_hal_toast'));
    } else if (!st.running || livePreset === 'off') {
      if (engEl) engEl.textContent = tr('aud_st_off');
      if (descEl) descEl.textContent = tr('aud_d_off');
    } else if (st.engine === 'control_lost' || !st.hasControl) {
      if (engEl) engEl.textContent = tr('aud_st_ctrl');
      if (descEl) descEl.textContent = tr('aud_d_ctrl');
    } else if (st.autoGameOnly && !st.inGame) {
      if (engEl) engEl.textContent = tr('aud_st_wait') + ' • ' + (st.engine || 'DSP');
      if (descEl) descEl.textContent = tr('aud_d_wait');
    } else {
      if (engEl) engEl.textContent = tr('aud_st_active') + ' • ' + (st.engine || 'DP 10-band + MBC');
      if (descEl) descEl.textContent = tr('aud_d_' + livePreset);
    }
  } catch (e) {}
}

function setAudioPreset(preset) {
  if (!window.ShizuAudio || typeof window.ShizuAudio.setPreset !== 'function') return;
  try {
    const ok = window.ShizuAudio.setPreset(preset);
    if (!ok) {
      syncAudioUI(true);
      return;
    }
    if (preset === 'off') {
      showToast(tr('t_aud_off'));
    } else {
      showToast(tr('t_aud_applying') + tr('aud_' + preset) + '...');
      setTimeout(() => syncAudioUI(true), 450);
    }
  } catch (e) {
    showToast(tr('t_aud_err'));
  }
}

async function openBackupBox() {
  try {
    const r = await fetch('/api/config/export');
    const txt = await r.text();
    const box = document.getElementById('backup-box');
    const ta = document.getElementById('backup-text');
    ta.value = txt;
    box.style.display = 'block';
    showToast(tr('t_backup_loaded'));
  } catch (e) {
    showToast(tr('t_backup_err'));
  }
}

async function copyBackupText() {
  const ta = document.getElementById('backup-text');
  try {
    if (window.ShizuClipboard && typeof window.ShizuClipboard.copy === 'function') {
      if (window.ShizuClipboard.copy(ta.value)) {
        showToast(tr('t_copied'));
        return;
      }
    }
    if (navigator.clipboard && navigator.clipboard.writeText) {
      await navigator.clipboard.writeText(ta.value);
    } else {
      ta.select();
      document.execCommand('copy');
    }
    showToast(tr('t_copied'));
  } catch (e) {
    showToast(tr('t_copy_manual'));
  }
}

async function applyBackupText() {
  const txt = document.getElementById('backup-text').value;
  if (!txt.trim()) return;
  const d = await apiPost('/api/config/import', txt);
  showToast(d.ok ? tr('t_import_ok') : tr('t_import_err'));
  if (d.ok) {
    document.getElementById('backup-box').style.display = 'none';
    await loadInstalledApps();
    refresh();
  }
}

function importBackupFile(input) {
  const file = input.files && input.files[0];
  if (!file) return;
  const reader = new FileReader();
  reader.onload = async () => {
    document.getElementById('backup-text').value = String(reader.result || '');
    await applyBackupText();
    input.value = '';
  };
  reader.readAsText(file);
}


function syncOverlayUI() {
  const sec = document.getElementById('overlay-section');
  if (!sec || !window.ShizuOverlay || typeof window.ShizuOverlay.getStateJson !== 'function') return;
  sec.style.display = 'block';
  try {
    const st = JSON.parse(window.ShizuOverlay.getStateJson() || '{}');
    const permRow = document.getElementById('ov-perm-row');
    if (permRow) permRow.style.display = st.hasPermission ? 'none' : 'flex';
    const activeId = document.activeElement ? document.activeElement.id : '';
    document.getElementById('sw-ov-crosshair').checked = !!st.crosshair;
    if (activeId !== 'ov-style') document.getElementById('ov-style').value = st.style || 'cross';
    if (activeId !== 'ov-color') document.getElementById('ov-color').value = st.color || 'green';
    if (activeId !== 'ov-size') document.getElementById('ov-size').value = st.size || 'medium';
    document.getElementById('sw-ov-hud').checked = !!st.hud;
    document.getElementById('sw-ov-gameonly').checked = !!st.gameOnly;
  } catch (e) {}
}

function requestOverlayPerm() {
  if (window.ShizuOverlay && typeof window.ShizuOverlay.requestPermission === 'function') {
    window.ShizuOverlay.requestPermission();
  }
}

function saveOverlay() {
  if (!window.ShizuOverlay || typeof window.ShizuOverlay.updateConfig !== 'function') return;
  const cross = document.getElementById('sw-ov-crosshair').checked;
  const style = document.getElementById('ov-style').value;
  const color = document.getElementById('ov-color').value;
  const size = document.getElementById('ov-size').value;
  const hud = document.getElementById('sw-ov-hud').checked;
  const gameOnly = document.getElementById('sw-ov-gameonly').checked;
  if ((cross || hud) && !window.ShizuOverlay.hasPermission()) {
    document.getElementById('sw-ov-crosshair').checked = false;
    document.getElementById('sw-ov-hud').checked = false;
    showToast(tr('ov_need_perm'));
    syncOverlayUI();
    requestOverlayPerm();
    return;
  }
  window.ShizuOverlay.updateConfig(cross, style, color, size, hud, gameOnly);
  showToast(tr('ov_saved'));
  syncOverlayUI();
}

let _gamesFilterTimer = null;
function debouncedRenderGamesUI() {
  clearTimeout(_gamesFilterTimer);
  _gamesFilterTimer = setTimeout(renderGamesUI, 110);
}

const _tempHistory = [];
function pushTempSample(tempC) {
  const rd = document.getElementById('spark-readout');
  const line = document.getElementById('spark-line');
  const area = document.getElementById('spark-area');
  if (tempC === null || tempC === undefined || isNaN(Number(tempC))) {
    if (rd) rd.textContent = 'N/A';
    return;
  }
  const v = Number(tempC);
  _tempHistory.push(v);
  if (_tempHistory.length > 30) _tempHistory.shift();
  const col = v >= 43 ? '#ef4444' : (v >= 38.5 ? '#f59e0b' : '#10b981');
  if (rd) {
    rd.textContent = v.toFixed(1) + '°C';
    rd.style.color = col;
  }
  if (!line || !area) return;
  const minT = Math.min(25, ..._tempHistory) - 1;
  const maxT = Math.max(46, ..._tempHistory) + 1;
  const span = Math.max(4, maxT - minT);
  const w = 300, h = 48, pad = 4;
  const pts = _tempHistory.map((val, i) => {
    const x = _tempHistory.length === 1 ? w : (i / (_tempHistory.length - 1)) * w;
    const y = h - pad - ((val - minT) / span) * (h - pad * 2);
    return x.toFixed(1) + ',' + y.toFixed(1);
  });
  line.setAttribute('points', pts.join(' '));
  line.setAttribute('stroke', col);
  const stops = document.querySelectorAll('#sparkGrad stop');
  if (stops.length >= 2) {
    stops[0].setAttribute('stop-color', col);
    stops[1].setAttribute('stop-color', col);
  }
  area.setAttribute('d', 'M 0,' + h + ' L ' + pts.join(' L ') + ' L ' + w + ',' + h + ' Z');
}

function setTheme(t, silent) {
  const clean = (t === 'dark' || t === 'light' || t === 'bubblegum') ? t : 'auto';
  try { localStorage.setItem('shizu_theme', clean); } catch (e) {}
  if (clean === 'auto') {
    document.documentElement.removeAttribute('data-theme');
  } else {
    document.documentElement.setAttribute('data-theme', clean);
  }
  const meta = document.getElementById('meta-theme');
  if (meta) {
    meta.setAttribute('content', clean === 'bubblegum' ? '#0d0911' : (clean === 'light' ? '#f3f5f8' : '#080a0e'));
  }
  ['auto', 'dark', 'light', 'bubblegum'].forEach((k) => {
    const b = document.getElementById('th-' + k);
    if (b) b.classList.toggle('active', k === clean);
  });
  try {
    if (window.ShizuTheme && typeof window.ShizuTheme.setTheme === 'function') {
      window.ShizuTheme.setTheme(clean);
    }
  } catch (e) {}
  if (!silent) {
    const map = { auto: 't_theme_auto', dark: 't_theme_dark', light: 't_theme_light', bubblegum: 't_theme_candy' };
    showToast(tr(map[clean] || 't_theme_upd'));
  }
}

try { setTheme(localStorage.getItem('shizu_theme') || 'auto', true); } catch (e) { setTheme('auto', true); }

applyI18n();
syncAudioUI(false);
syncOverlayUI();
try { const savedTab = sessionStorage.getItem("shizu_tab"); if (savedTab && savedTab !== "home") switchTab(savedTab); } catch (e) {}

function toggleAudioGameOnly(enabled) {
  if (!window.ShizuAudio || typeof window.ShizuAudio.setAutoGameOnly !== 'function') return;
  try {
    window.ShizuAudio.setAutoGameOnly(!!enabled);
    showToast(enabled ? tr('t_aud_game_on') : tr('t_aud_game_off'));
    setTimeout(() => syncAudioUI(false), 300);
  } catch (e) {}
}

function syncBatteryOptUI() {
  const row = document.getElementById('bat-opt-row');
  if (!row || !window.ShizuBattery || typeof window.ShizuBattery.isIgnoringBatteryOptimizations !== 'function') return;
  try {
    row.style.display = window.ShizuBattery.isIgnoringBatteryOptimizations() ? 'none' : 'flex';
  } catch (e) {}
}

function requestBatteryOpt() {
  if (window.ShizuBattery && typeof window.ShizuBattery.requestIgnoreBatteryOptimizations === 'function') {
    window.ShizuBattery.requestIgnoreBatteryOptimizations();
  }
}

refresh();
syncBatteryOptUI();
setInterval(() => { if (!document.hidden) { refresh(); syncAudioUI(false); syncOverlayUI(); syncBatteryOptUI(); } }, 3000);
document.addEventListener('visibilitychange', () => { if (!document.hidden) { refresh(); syncAudioUI(false); syncOverlayUI(); syncBatteryOptUI(); } });
</script>
</body>
</html>"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_percent_decode() {
        assert_eq!(percent_decode("com.tencent.ig"), "com.tencent.ig");
        assert_eq!(percent_decode("com.foo%2Ebar"), "com.foo.bar");
        assert_eq!(percent_decode("hello%20world"), "hello world");
        assert_eq!(percent_decode("bad%ZZesc"), "bad%ZZesc");
    }

    #[test]
    fn test_has_valid_auth() {
        let req_csrf_only = "POST /api/clean HTTP/1.1\r\nHost: 127.0.0.1\r\nX-ShizuBoost: 1\r\n\r\n";
        assert!(has_valid_auth(req_csrf_only, None));
        assert!(!has_valid_auth(req_csrf_only, Some("secret123")));

        let req_with_token = "POST /api/clean HTTP/1.1\r\nX-ShizuBoost: 1\r\nX-ShizuBoost-Token: secret123\r\n\r\n";
        assert!(has_valid_auth(req_with_token, Some("secret123")));
        assert!(!has_valid_auth(req_with_token, Some("wrong")));

        let req_no_csrf = "POST /api/clean HTTP/1.1\r\nX-ShizuBoost-Token: secret123\r\n\r\n";
        assert!(!has_valid_auth(req_no_csrf, Some("secret123")));
    }

    #[test]
    fn test_is_plausible_config() {
        assert!(is_plausible_config("[general]\nauto_freeze_bg=true\n"));
        assert!(is_plausible_config("com.tencent.ig=gaming;fps=90\n"));
        assert!(!is_plausible_config("hello world, this is not a config"));
        assert!(!is_plausible_config("# only comments\n\n"));
    }
}
