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
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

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
        for stream in listener.incoming().flatten() {
            if active_conns.load(Ordering::Relaxed) >= MAX_CONCURRENT_CONNS {
                drop(stream);
                continue;
            }
            active_conns.fetch_add(1, Ordering::Relaxed);
            let opt = Arc::clone(&optimizer);
            let cfg_p = config_path.clone();
            let counter = Arc::clone(&active_conns);
            thread::spawn(move || {
                handle_client(stream, opt, cfg_p.as_deref());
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

    while buf.len() < 65536 {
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

    if method == "POST" && !has_csrf_header(&req) {
        send_response(
            &mut stream,
            "403 Forbidden",
            "text/plain",
            "Missing X-ShizuBoost header",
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
        if let Some(pkg) = path.strip_prefix("/api/games/add/") {
            let body = add_and_optimize_game(&optimizer, config_path, pkg);
            send_response(&mut stream, "200 OK", "application/json", &body);
            return;
        }
        if let Some(pkg) = path.strip_prefix("/api/games/remove/") {
            let ok = remove_game_rule(&optimizer, config_path, pkg);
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
        if let Some(renderer) = path.strip_prefix("/api/renderer/") {
            let ok = apply_live_renderer(&optimizer, config_path, renderer);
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
            if let (Some(pkg), Some(ds_str), Some(fps_str)) =
                (segs.next(), segs.next(), segs.next())
            {
                let ds_pct = ds_str.parse::<u32>().unwrap_or(100);
                let fps_val = fps_str.parse::<u32>().unwrap_or(0);
                let audio_str = segs.next().unwrap_or("auto");
                let driver_str = segs.next().unwrap_or("default");
                let ok = tune_game_rule(
                    &optimizer,
                    config_path,
                    pkg,
                    ds_pct,
                    fps_val,
                    audio_str,
                    driver_str,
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
        if let Some(pkg) = path.strip_prefix("/api/games/launch/") {
            let ok = launch_and_boost_game(&optimizer, pkg);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if let Some(pkg) = path.strip_prefix("/api/freeze-exclude/add/") {
            let ok = modify_section_list(&optimizer, config_path, pkg, true, true);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false,"error":"invalid"}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if let Some(pkg) = path.strip_prefix("/api/freeze-exclude/remove/") {
            let ok = modify_section_list(&optimizer, config_path, pkg, false, true);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if let Some(pkg) = path.strip_prefix("/api/freeze-list/add/") {
            let ok = modify_section_list(&optimizer, config_path, pkg, true, false);
            let body = if ok {
                r#"{"ok":true}"#
            } else {
                r#"{"ok":false,"error":"invalid_or_protected"}"#
            };
            send_response(&mut stream, "200 OK", "application/json", body);
            return;
        }
        if let Some(pkg) = path.strip_prefix("/api/freeze-list/remove/") {
            let ok = modify_section_list(&optimizer, config_path, pkg, false, false);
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

fn import_config_backup(
    optimizer: &Arc<Mutex<Optimizer>>,
    config_path: Option<&Path>,
    raw_content: &str,
) -> bool {
    let trimmed = raw_content.trim();
    if trimmed.is_empty() || trimmed.len() > 60000 {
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
        out_lines.insert(0, format!("{}={}", key, val));
    }
    atomic_write(path, &format!("{}
", out_lines.join("
")));
}

fn persist_bool_key(path: &Path, key: &str, enabled: bool) {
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
        out_lines.insert(0, format!("{}={}", key, val));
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
    if rule.render_boost {
        parts.push("render_boost=1".to_string());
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

fn has_csrf_header(req: &str) -> bool {
    req.lines().any(|line| {
        if let Some((k, v)) = line.split_once(':') {
            k.trim().eq_ignore_ascii_case("x-shizuboost") && v.trim() == "1"
        } else {
            false
        }
    })
}

/// Snapshots Optimizer fields and drops the Mutex BEFORE invoking external `dumpsys` commands,
/// preventing lock contention with the daemon event loop.
pub fn build_stats_json(optimizer: &Arc<Mutex<Optimizer>>) -> String {
    let (
        mode_str,
        manual_override,
        auto_freeze_bg,
        lite_mode,
        dnd_on_game,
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
    ) = {
        let opt = match optimizer.lock() {
            Ok(guard) => guard,
            Err(_) => return r#"{"error":"lock"}"#.to_string(),
        };
        let mode_str = match opt.mode {
            ProfileMode::Gaming => "Gaming",
            ProfileMode::Balanced => "Balanced",
            ProfileMode::Powersaver => "Powersaver",
        };
        (
            mode_str,
            opt.manual_override,
            opt.config.auto_freeze_bg,
            opt.snapshot.active_rule_lite || opt.config.lite_mode,
            opt.config.dnd_on_game,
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
        )
    }; // Mutex released here before slow dumpsys calls

    let thermal = read_thermal_status().unwrap_or(0);
    let bat = read_battery_telemetry();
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
    let saver = is_battery_saver_enabled();
    let fps_json = last_fps.map(|f| f.to_string()).unwrap_or_else(|| "null".to_string());
    let jank_json = jank_pct.map(|j| format!("{:.1}", j)).unwrap_or_else(|| "null".to_string());
    let p95_json = p95_ms.map(|m| m.to_string()).unwrap_or_else(|| "null".to_string());
    let frame_src_json = frame_src
        .map(|s| format!("\\\"{}\\\"", escape_json(s)))
        .unwrap_or_else(|| "null".to_string());
    let freeze_exclude_json: String = format!(
        "[{}]",
        freeze_exclude
            .iter()
            .map(|p| format!("\"{}\"", escape_json(p)))
            .collect::<Vec<_>>()
            .join(",")
    );

    format!(
        r#"{{"pid":{},"mode":"{}","manual_override":{},"auto_freeze_bg":{},"lite_mode":{},"dnd_on_game":{},"snapdragon_game_driver":{},"is_qualcomm":{},"has_gpu_driver":{},"angle_supported":{},"renderer":"{}","thermal_guard":{},"disable_animations":{},"force_refresh_rate":{},"battery_saver_60hz":{},"temp_cutoff":{:.1},"thermal_backed_off":{},"thermal_stage":{},"fps":{},"jank_pct":{},"p95_ms":{},"frame_src":{},"active_pkg":"{}","privilege":"{}","soc_vendor":"{}","soc_model":"{}","gpu_model":"{}","topology":"{}","kernel":"{}","android":"{}","max_hz":{},"thermal_level":{},"thermal_label":"{}","battery":{},"temp_c":{},"charging":{},"battery_saver":{},"rules_count":{},"frozen_count":{},"freeze_exclude":{}}}"#,
        std::process::id(),
        escape_json(mode_str),
        manual_override,
        auto_freeze_bg,
        lite_mode,
        dnd_on_game,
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
    )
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
    background: var(--bg);
    color: var(--text);
    font-family: var(--sans);
    -webkit-font-smoothing: antialiased;
    padding: 12px clamp(12px, 3.5vw, 22px) 98px;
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
  .dot { width: 7px; height: 7px; border-radius: 50%; background: var(--green); box-shadow: 0 0 8px var(--green); }
  .dot.warn { background: var(--amber); box-shadow: 0 0 8px var(--amber); }

  /* Views */
  .view { display: none; animation: fadeIn 0.16s ease-out; }
  .view.active { display: block; }
  @keyframes fadeIn { from { opacity: 0; transform: translateY(3px); } to { opacity: 1; transform: translateY(0); } }

  /* Hero Control Deck */
  .hero {
    position: relative;
    background: var(--card);
    border: 1px solid var(--hairline);
    border-radius: 16px;
    padding: 18px 18px 16px;
    box-shadow: var(--shadow), inset 0 1px 0 rgba(255, 255, 255, 0.04);
    margin-bottom: 12px;
    overflow: hidden;
  }
  .hero::before {
    content: "";
    position: absolute; top: 0; left: 0; right: 0; height: 2px;
    background: linear-gradient(90deg, var(--accent), transparent 85%);
    transition: background 0.35s ease;
  }
  .hero[data-mode="gaming"]::before {
    background: linear-gradient(90deg, #f59e0b, #ef4444 65%, transparent);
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
    font-size: 26px; font-weight: 800; letter-spacing: -0.025em; line-height: 1.1; margin: 0 0 4px;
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
    border-radius: 8px; background: var(--card-solid);
    border: 1px solid var(--hairline-strong);
    box-shadow: 0 2px 6px rgba(0, 0, 0, 0.22);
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
    border-radius: 14px; padding: 13px 14px; box-shadow: var(--shadow);
    contain: layout style;
  }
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
    border-radius: 14px; overflow: hidden; box-shadow: var(--shadow);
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
  .add-row input:focus { border-color: var(--accent); }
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
  }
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
    padding: 5px; border-radius: 16px;
    background: var(--nav-bg);
    border: 1px solid var(--hairline-strong);
    box-shadow: 0 12px 32px rgba(0, 0, 0, 0.34);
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
  .tab-btn.active { background: var(--accent-soft); color: var(--accent); }
  .tab-btn.active::after {
    content: ""; position: absolute; top: 0; left: 28%; right: 28%; height: 2px;
    border-radius: 99px; background: var(--accent);
  }

  /* Toast */
  .toast {
    position: fixed; left: 50%; bottom: 84px;
    transform: translate(-50%, 14px); opacity: 0; pointer-events: none;
    background: var(--card-solid); color: var(--text);
    border: 1px solid var(--hairline-strong);
    font-size: 12.5px; font-weight: 600; padding: 9px 15px; border-radius: 10px;
    box-shadow: 0 10px 28px rgba(0, 0, 0, 0.38);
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
  .audio-btn.active { background: var(--accent); border-color: var(--accent); color: #080a0e; }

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
        <div class="row"><div class="row-desc">Загрузка установленных игр...</div></div>
      </section>

      <div class="sec-title" data-i18n="sec_other_apps">Установленные приложения</div>
      <section class="group" id="other-apps-box">
        <div class="row"><div class="row-desc">Загрузка списка приложений...</div></div>
      </section>
    </main>

    <!-- TAB 3: LIVE SETTINGS + AUTO-FREEZE -->
    <main class="view" id="view-settings">
      <div class="sec-title">Тема оформления / Theme</div>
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
          <select class="tune-sel" id="lang-select" onchange="changeLanguage(this.value)" style="max-width:140px">
            <option value="auto">Auto</option>
            <option value="ru">Русский</option>
            <option value="en">English</option>
            <option value="zh">中文</option>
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
          <div class="row-main"><div class="row-title">ART Deep Compile &amp; Cleanup</div><div class="row-desc">AOT-компиляция игр (--full / --secondary-dex) и очистка кэша ART</div></div>
          <button class="pill-btn" onclick="runArtMaintenance()">Запустить</button>
        </div>
        <div class="row">
          <div class="row-main"><div class="row-title" data-i18n="opt_dnd_t">Игровой «Не беспокоить»</div><div class="row-desc" data-i18n="opt_dnd_d">Включать DND во время игры (не сбивает ваш DND)</div></div>
          <label class="switch"><input type="checkbox" id="sw-dnd_on_game" onchange="toggleOpt('dnd_on_game', this.checked)"><span class="slider"></span></label>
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
            <div class="row-title" id="adv-gpu-title">GPU: определение...</div>
            <div class="row-desc" id="adv-gpu-sub">Подбор кастомных Vulkan-драйверов AdrenoTools под ваш чип</div>
          </div>
          <span class="chip ok" id="adv-tier-chip">AUTO</span>
        </div>
        <div id="adv-driver-list"></div>
        <div class="row">
          <div class="row-desc">Кастомные .so драйверы (Turnip / PanVK / RADV) подключаются внутри эмуляторов (Eden, Citron, Dolphin, PPSSPP, ARMSX2, Vita3K, Winlator). Для обычных игр используйте ANGLE и GPU Production Driver выше.</div>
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
            <button class="pill-btn" onclick="copyBackupText()">Копировать</button>
            <button class="pill-btn ok" onclick="applyBackupText()">Применить текст</button>
            <button class="pill-btn" onclick="document.getElementById('backup-box').style.display='none'">Скрыть</button>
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
  <nav class="tabbar" aria-label="Навигация">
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
const POST_HEADERS = { 'X-ShizuBoost': '1' };

const I18N = {
  ru: {
    sec_lang:'Язык / Language', lang_title:'Язык интерфейса', lang_desc:'Автоопределение (RU / EN / 中文 / हिन्दी)',
    eyebrow_profile:'Профиль', m_cpu:'Процессор', m_bat:'Батарея', m_disp:'Экран и нагрев', m_sys:'Система',
    sec_add_game:'Добавить и оптимизировать игру', btn_add:'Добавить',
    add_game_desc:'При добавлении сразу применяются GameManager, ART speed-profile, Adreno Driver, а при запуске — автозаморозка фона',
    sec_my_games:'Мои игры', sec_other_apps:'Установленные приложения',
    sec_freeze:'Автозаморозка фона (Hail Suspend)', freeze_title:'Автозаморозка в играх',
    freeze_desc:'Автоматически усыпляет фоновые приложения при запуске игры', frozen_now:'Сейчас заморожено',
    frozen_sub:'Размораживаются сами при выходе из игры', btn_unfreeze:'Разморозить',
    sec_excl:'Исключения (не замораживать)', btn_excl:'Исключить',
    sec_audio:'Игровой звук (0 мс • 10-band EQ + MBC)', aud_off:'Выкл', aud_footsteps:'Шутеры', aud_bass:'Бас', aud_clarity:'Чистый',
    aud_game_only:'Только в играх (Авто)', aud_game_only_desc:'Включать DSP по сигналу Shizuku только в игре, чтобы музыка оставалась чистой',
    sec_opt:'Оптимизация (сохраняется на лету)', opt_lite:'Без жёсткого PowerHAL для меньшего нагрева',
    opt_driver:'Обновляемый драйвер GPU (Adreno / Mali / Xclipse)', opt_hwui:'Рендерер интерфейса ОС (Auto / SkiaVK / SkiaGL)', opt_dnd_t:'Игровой «Не беспокоить»', opt_dnd_d:'Включать DND во время игры (не сбивает ваш DND)',
    opt_hz_t:'Макс. герцовка в играх', opt_hz_d:'С откатом LTPO через settings delete',
    opt_60_t:'60 Гц в Powersave', opt_60_d:'Снижать частоту экрана в режиме экономии',
    opt_anim_t:'Отключать анимации', opt_anim_d:'Убирать системные анимации во время игры',
    sec_backup:'Бэкап профиля (Экспорт / Импорт)', backup_t:'Резервная копия настроек', backup_d:'Игры, Downscale/FPS, аудио-пресеты и исключения',
    btn_export:'Экспорт', btn_import:'Импорт', reset_t:'Сбросить все твики', reset_d:'Вернуть Auto, герцовку, PowerHAL и разморозить всё', btn_reset:'Сбросить',
    tab_home:'Обзор', tab_games:'Игры', tab_settings:'Настройки',
    waiting_game:'Ожидание запуска игры', games_in_db:'игр в базе', heat:'Нагрев', hz_unit:'Гц',
    search_ph:'Поиск приложения или com.example.game', boost_btn:'▶ Буст', opt_btn:'+ Оптимизировать', game_tag:'Игра',
    saved_toast:'Настройка сохранена', lang_toast:'Язык обновлён',
    sec_overlay:'Игровой оверлей (RedMagic HUD и Прицел)', ov_perm_t:'Разрешение поверх окон', ov_perm_d:'Требуется для показа прицела и мини-HUD поверх игр', ov_perm_btn:'Выдать',
    ov_cross_t:'Прицел по центру экрана', ov_cross_d:'Визуальное перекрестие (не затрагивает тач и память игры)',
    ov_s_cross:'Крест', ov_s_dot:'Точка', ov_s_circle:'Круг+точка',
    ov_c_green:'Зелёный', ov_c_red:'Красный', ov_c_cyan:'Голубой', ov_c_yellow:'Жёлтый',
    ov_sz_s:'Малый', ov_sz_m:'Средний', ov_sz_l:'Крупный',
    ov_hud_t:'Плавающий мини-HUD', ov_hud_d:'Компактная плашка в углу: режим, °C, Гц и Jank%',
    ov_game_t:'Только в играх (Авто)', ov_game_d:'Прятать прицел и HUD на рабочем столе и в приложениях',
    render_lbl:'Рендер', aud_auto_lbl:'Звук: Общий', aud_off_lbl:'Звук: Выкл',
    aud_st_off:'Статус: Выкл', aud_st_unsup:'Статус: Не поддерживается HAL', aud_st_ctrl:'Статус: Перехвачено OEM (Dolby/Dirac)',
    aud_st_wait:'Ожидание игры', aud_st_active:'Активен',
    aud_d_off:'Системный звук без обработки (сервис остановлен)',
    aud_d_footsteps:'10-band EQ + 3-band MBC: вытягивает тихие шаги (2.8–8 кГц), сжимает взрывы',
    aud_d_bass:'Плотный бас + headroom -2.5 дБ и brickwall-лимитер без хрипа',
    aud_d_clarity:'Чистая середина, разборчивый голос и мягкая динамика',
    aud_d_wait:'Пресет включится сам при запуске игры (музыка сейчас не трогается)',
    gfx_prefix:'Фреймтайм', gfx_p95:'95p кадр', gfx_ms:'мс',
    ov_saved:'Оверлей обновлён', ov_need_perm:'Сначала выдайте разрешение «Поверх других окон»'
  },
  en: {
    sec_lang:'Language', lang_title:'Interface Language', lang_desc:'Auto-detect (RU / EN / 中文 / हिन्दी)',
    eyebrow_profile:'Profile', m_cpu:'Processor', m_bat:'Battery', m_disp:'Display & Thermal', m_sys:'System',
    sec_add_game:'Add & Optimize Game', btn_add:'Add',
    add_game_desc:'Instantly applies GameManager, ART speed-profile, Adreno Driver, and background auto-freeze on launch',
    sec_my_games:'My Games', sec_other_apps:'Installed Apps',
    sec_freeze:'Background Auto-Freeze (Hail Suspend)', freeze_title:'Auto-Freeze in Games',
    freeze_desc:'Automatically suspends background apps when a game starts', frozen_now:'Currently frozen',
    frozen_sub:'Automatically unfrozen when you exit the game', btn_unfreeze:'Unfreeze',
    sec_excl:'Exclusions (never freeze)', btn_excl:'Exclude',
    sec_audio:'Gaming Audio (0 ms • 10-band EQ + MBC)', aud_off:'Off', aud_footsteps:'Shooters', aud_bass:'Bass', aud_clarity:'Clear',
    aud_game_only:'Games Only (Auto)', aud_game_only_desc:'Enable DSP via Shizuku only inside games so music stays untouched',
    sec_opt:'Optimization (live hot-reload)', opt_lite:'Skip aggressive PowerHAL for lower heat',
    opt_driver:'Updatable GPU Production Driver (Adreno / Mali / Xclipse)', opt_hwui:'System 2D UI Renderer (Auto / SkiaVK / SkiaGL)', opt_dnd_t:'Gaming Do Not Disturb', opt_dnd_d:'Enable DND during games without overriding your DND',
    opt_hz_t:'Max Refresh Rate in Games', opt_hz_d:'Clean LTPO rollback via settings delete',
    opt_60_t:'60 Hz in Powersave', opt_60_d:'Lower screen refresh rate in battery saver',
    opt_anim_t:'Disable Animations', opt_anim_d:'Turn off system animations while gaming',
    sec_backup:'Profile Backup (Export / Import)', backup_t:'Settings Backup', backup_d:'Games, Downscale/FPS, audio presets & exclusions',
    btn_export:'Export', btn_import:'Import', reset_t:'Reset All Tweaks', reset_d:'Restore Auto, refresh rate, PowerHAL & unfreeze all', btn_reset:'Reset',
    tab_home:'Overview', tab_games:'Games', tab_settings:'Settings',
    waiting_game:'Waiting for a game', games_in_db:'games in DB', heat:'Thermal', hz_unit:'Hz',
    search_ph:'Search app or com.example.game', boost_btn:'▶ Boost', opt_btn:'+ Optimize', game_tag:'Game',
    saved_toast:'Setting saved', lang_toast:'Language updated',
    sec_overlay:'Gaming Overlay (RedMagic HUD & Crosshair)', ov_perm_t:'Overlay Permission', ov_perm_d:'Required to display Crosshair and Mini-HUD over games', ov_perm_btn:'Grant',
    ov_cross_t:'Center Screen Crosshair', ov_cross_d:'Visual reticle overlay (zero touch or game memory impact)',
    ov_s_cross:'Cross', ov_s_dot:'Dot', ov_s_circle:'Circle+Dot',
    ov_c_green:'Green', ov_c_red:'Red', ov_c_cyan:'Cyan', ov_c_yellow:'Yellow',
    ov_sz_s:'Small', ov_sz_m:'Medium', ov_sz_l:'Large',
    ov_hud_t:'Floating Mini-HUD', ov_hud_d:'Compact corner pill: mode, °C, Hz & Jank%',
    ov_game_t:'Games Only (Auto)', ov_game_d:'Hide crosshair and HUD on home screen and regular apps',
    render_lbl:'Render', aud_auto_lbl:'Audio: Global', aud_off_lbl:'Audio: Off',
    aud_st_off:'Status: Off', aud_st_unsup:'Status: Unsupported by HAL', aud_st_ctrl:'Status: Hijacked by OEM (Dolby/Dirac)',
    aud_st_wait:'Waiting for game', aud_st_active:'Active',
    aud_d_off:'System audio untouched (service stopped)',
    aud_d_footsteps:'10-band EQ + 3-band MBC: boosts quiet footsteps (2.8–8 kHz), compresses blasts',
    aud_d_bass:'Punchy bass + -2.5 dB headroom & brickwall limiter with zero clipping',
    aud_d_clarity:'Clear mids, crisp voice & balanced dynamics',
    aud_d_wait:'Preset activates automatically when a game launches (music stays clean)',
    gfx_prefix:'Frametime', gfx_p95:'95p frame', gfx_ms:'ms',
    ov_saved:'Overlay updated', ov_need_perm:'Grant "Display over other apps" permission first'
  },
  zh: {
    sec_lang:'语言 / Language', lang_title:'界面语言', lang_desc:'自动识别 (RU / EN / 中文 / हिन्दी)',
    eyebrow_profile:'模式', m_cpu:'处理器', m_bat:'电池', m_disp:'屏幕与温控', m_sys:'系统',
    sec_add_game:'添加并优化游戏', btn_add:'添加',
    add_game_desc:'添加后立即应用 GameManager、ART 编译、Adreno 驱动，启动游戏时自动冻结后台',
    sec_my_games:'我的游戏', sec_other_apps:'已安装应用',
    sec_freeze:'后台自动冻结 (Hail Suspend)', freeze_title:'游戏时自动冻结',
    freeze_desc:'进入游戏时自动暂停后台应用', frozen_now:'当前已冻结',
    frozen_sub:'退出游戏后自动解冻', btn_unfreeze:'全部解冻',
    sec_excl:'白名单（不冻结）', btn_excl:'排除',
    sec_audio:'游戏音效 (0ms • 10段EQ + MBC)', aud_off:'关闭', aud_footsteps:'脚步声', aud_bass:'低音', aud_clarity:'清晰',
    aud_game_only:'仅在游戏中开启（自动）', aud_game_only_desc:'通过 Shizuku 仅在游戏内启用 DSP，不影响听音乐',
    sec_opt:'性能选项（实时生效）', opt_lite:'关闭激进 PowerHAL 以降低发热',
    opt_driver:'可更新 GPU 正式版驱动 (Adreno / Mali / Xclipse)', opt_hwui:'系统 2D 界面渲染器 (Auto / SkiaVK / SkiaGL)', opt_dnd_t:'游戏免打扰', opt_dnd_d:'游戏期间开启免打扰（不覆盖原有设置）',
    opt_hz_t:'游戏最高刷新率', opt_hz_d:'退出后通过 settings delete 恢复 LTPO',
    opt_60_t:'省电模式 60Hz', opt_60_d:'省电模式下降低屏幕刷新率',
    opt_anim_t:'关闭系统动画', opt_anim_d:'游戏时关闭窗口与过渡动画',
    sec_backup:'配置备份（导出 / 导入）', backup_t:'备份设置', backup_d:'游戏列表、分辨率/帧率、音效预设与白名单',
    btn_export:'导出', btn_import:'导入', reset_t:'重置所有优化', reset_d:'恢复自动模式、刷新率、PowerHAL 并解冻全部应用', btn_reset:'重置',
    tab_home:'概览', tab_games:'游戏', tab_settings:'设置',
    waiting_game:'等待启动游戏', games_in_db:'款游戏', heat:'温控', hz_unit:'Hz',
    search_ph:'搜索应用或包名 com.example.game', boost_btn:'▶ 加速', opt_btn:'+ 优化', game_tag:'游戏',
    saved_toast:'设置已保存', lang_toast:'语言已更新',
    sec_overlay:'游戏悬浮窗 (RedMagic HUD 与准星)', ov_perm_t:'悬浮窗权限', ov_perm_d:'需要授权以在游戏上层显示准星和迷你状态栏', ov_perm_btn:'去授权',
    ov_cross_t:'屏幕中心准星', ov_cross_d:'纯视觉辅助准星（不修改游戏内存与触控）',
    ov_s_cross:'十字', ov_s_dot:'圆点', ov_s_circle:'圆环+点',
    ov_c_green:'绿色', ov_c_red:'红色', ov_c_cyan:'青色', ov_c_yellow:'黄色',
    ov_sz_s:'小', ov_sz_m:'中', ov_sz_l:'大',
    ov_hud_t:'迷你性能悬浮窗', ov_hud_d:'角落紧凑状态条：模式、温度 °C、刷新率与 Jank%',
    ov_game_t:'仅在游戏内显示（自动）', ov_game_d:'在桌面和普通应用中自动隐藏准星与 HUD',
    render_lbl:'渲染', aud_auto_lbl:'音效: 全局', aud_off_lbl:'音效: 关闭',
    aud_st_off:'状态: 已关闭', aud_st_unsup:'状态: HAL 不支持', aud_st_ctrl:'状态: 已被系统音效接管 (Dolby/Dirac)',
    aud_st_wait:'等待游戏', aud_st_active:'运行中',
    aud_d_off:'系统原声输出（服务已停止）',
    aud_d_footsteps:'10段EQ + 3段MBC：增强脚步声 (2.8–8kHz)，压缩爆炸声',
    aud_d_bass:'澎湃低音 + -2.5dB 余量与硬限幅防破音',
    aud_d_clarity:'清晰中频人声与均衡动态',
    aud_d_wait:'启动游戏时自动开启（听音乐时保持原声）',
    gfx_prefix:'帧时间', gfx_p95:'95分位帧', gfx_ms:'ms',
    ov_saved:'悬浮窗已更新', ov_need_perm:'请先授予悬浮窗权限'
  },
  hi: {
    sec_lang:'भाषा / Language', lang_title:'इंटरफ़ेस भाषा', lang_desc:'ऑटो-डिटेक्ट (RU / EN / 中文 / हिन्दी)',
    eyebrow_profile:'प्रोफ़ाइल', m_cpu:'प्रोसेसर', m_bat:'बैटरी', m_disp:'डिस्प्ले और तापमान', m_sys:'सिस्टम',
    sec_add_game:'गेम जोड़ें और ऑप्टिमाइज़ करें', btn_add:'जोड़ें',
    add_game_desc:'जोड़ते ही GameManager, ART speed-profile, Adreno ड्राइवर और गेम में ऑटो-फ़्रीज़ लागू होता है',
    sec_my_games:'मेरे गेम्स', sec_other_apps:'इंस्टॉल किए गए ऐप्स',
    sec_freeze:'बैकग्राउंड ऑटो-फ़्रीज़ (Hail Suspend)', freeze_title:'गेम में ऑटो-फ़्रीज़',
    freeze_desc:'गेम शुरू होने पर बैकग्राउंड ऐप्स अपने आप रुक जाते हैं', frozen_now:'अभी फ़्रीज़ हैं',
    frozen_sub:'गेम बंद करने पर अपने आप अनफ़्रीज़ हो जाते हैं', btn_unfreeze:'अनफ़्रीज़',
    sec_excl:'अपवाद (फ़्रीज़ न करें)', btn_excl:'छोड़ें',
    sec_audio:'गेमिंग ऑडियो (0ms • 10-band EQ + MBC)', aud_off:'बंद', aud_footsteps:'शूटर', aud_bass:'बास', aud_clarity:'क्लियर',
    aud_game_only:'केवल गेम्स में (ऑटो)', aud_game_only_desc:'Shizuku द्वारा केवल गेम में DSP चालू करें ताकि संगीत साफ़ रहे',
    sec_opt:'ऑप्टिमाइज़ेशन (लाइव सेव)', opt_lite:'कम गर्मी के लिए हल्का PowerHAL',
    opt_driver:'अपडेटेबल GPU ड्राइवर (Adreno / Mali / Xclipse)', opt_hwui:'सिस्टम 2D UI रेंडरर (Auto / SkiaVK / SkiaGL)', opt_dnd_t:'गेमिंग DND', opt_dnd_d:'गेम के दौरान DND चालू करें',
    opt_hz_t:'गेम में अधिकतम रिफ्रेश रेट', opt_hz_d:'settings delete से LTPO सुरक्षित वापसी',
    opt_60_t:'Powersave में 60 Hz', opt_60_d:'बैटरी सेवर में स्क्रीन रिफ्रेश रेट कम करें',
    opt_anim_t:'एनिमेशन बंद करें', opt_anim_d:'गेम खेलते समय सिस्टम एनिमेशन बंद करें',
    sec_backup:'प्रोफ़ाइल बैकअप (एक्सपोर्ट / इम्पोर्ट)', backup_t:'सेटिंग्स बैकअप', backup_d:'गेम्स, Downscale/FPS, ऑडियो प्रीसेट और अपवाद',
    btn_export:'एक्सपोर्ट', btn_import:'इम्पोर्ट', reset_t:'सभी ट्वीक्स रीसेट करें', reset_d:'Auto, रिफ्रेश रेट, PowerHAL और सभी ऐप्स बहाल करें', btn_reset:'रीसेट',
    tab_home:'अवलोकन', tab_games:'गेम्स', tab_settings:'सेटिंग्स',
    waiting_game:'गेम शुरू होने की प्रतीक्षा', games_in_db:'गेम्स', heat:'तापमान', hz_unit:'Hz',
    search_ph:'ऐप या com.example.game खोजें', boost_btn:'▶ बूस्ट', opt_btn:'+ ऑप्टिमाइज़', game_tag:'गेम',
    saved_toast:'सेटिंग सहेजी गई', lang_toast:'भाषा बदल गई',
    sec_overlay:'गेमिंग ओवरले (RedMagic HUD व क्रॉसहेयर)', ov_perm_t:'ओवरले अनुमति', ov_perm_d:'गेम्स के ऊपर क्रॉसहेयर और मिनी-HUD दिखाने के लिए आवश्यक', ov_perm_btn:'अनुमति दें',
    ov_cross_t:'स्क्रीन सेंटर क्रॉसहेयर', ov_cross_d:'केवल विज़ुअल रेटिकल (टच या गेम मेमोरी पर कोई असर नहीं)',
    ov_s_cross:'क्रॉस', ov_s_dot:'डॉट', ov_s_circle:'सर्कल+डॉट',
    ov_c_green:'हरा', ov_c_red:'लाल', ov_c_cyan:'सियान', ov_c_yellow:'पीला',
    ov_sz_s:'छोटा', ov_sz_m:'मध्यम', ov_sz_l:'बड़ा',
    ov_hud_t:'फ्लोटिंग मिनी-HUD', ov_hud_d:'कोने में छोटा पैनल: मोड, °C, Hz और Jank%',
    ov_game_t:'केवल गेम्स में (ऑटो)', ov_game_d:'होम स्क्रीन और अन्य ऐप्स में क्रॉसहेयर/HUD छुपाएं',
    render_lbl:'रेंडर', aud_auto_lbl:'ऑडियो: ग्लोबल', aud_off_lbl:'ऑडियो: बंद',
    aud_st_off:'स्थिति: बंद', aud_st_unsup:'स्थिति: HAL द्वारा असमर्थित', aud_st_ctrl:'स्थिति: OEM (Dolby/Dirac) द्वारा नियंत्रित',
    aud_st_wait:'गेम की प्रतीक्षा', aud_st_active:'सक्रिय',
    aud_d_off:'सिस्टम ऑडियो बिना बदलाव के (सेवा बंद)',
    aud_d_footsteps:'10-band EQ + 3-band MBC: धीमे फ़ुटस्टेप्स बढ़ाता है (2.8–8 kHz)',
    aud_d_bass:'गहरा बास + -2.5 dB हेडरूम और क्लिपिंग-फ्री लिमिटर',
    aud_d_clarity:'साफ़ आवाज़ और संतुलित डायनामिक्स',
    aud_d_wait:'गेम शुरू होने पर अपने आप चालू होगा (संगीत साफ़ रहेगा)',
    gfx_prefix:'फ़्रेमटाइम', gfx_p95:'95p फ़्रेम', gfx_ms:'ms',
    ov_saved:'ओवरले अपडेट हुआ', ov_need_perm:'पहले "Display over other apps" अनुमति दें'
  }
};

function detectBrowserLang() {
  const nav = (navigator.language || 'en').toLowerCase();
  if (nav.startsWith('ru') || nav.startsWith('uk') || nav.startsWith('be') || nav.startsWith('kk')) return 'ru';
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
  ['Я.Музыка', 'ru.yandex.music'],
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

function shortName(pkg) {
  if (appMetaMap[pkg] && appMetaMap[pkg].label) return appMetaMap[pkg].label;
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
  let sub = 'Используйте системный драйвер + ANGLE (Vulkan)';
  const recs = [];

  if (g.includes('adreno') || v.includes('qualcomm')) {
    const is650or740 = g.includes('650') || g.includes('740') || s.includes('sm8250') || s.includes('sm8550');
    tier = is650or740 ? 'ADRENO TURNIP-Z' : 'ADRENO TURNIP';
    sub = 'Поддерживаются кастомные Mesa Turnip & Qualcomm AdrenoTools драйверы';
    if (is650or740) {
      recs.push({
        name: 'TurnipZ (Adreno 650 / 740 Optimized)',
        desc: 'Спец-сборка Mesa Turnip с бустом FPS (+15..49%) для Eden, Citron, Dolphin',
        url: 'https://github.com/bmdhacks/armsx2-turnip'
      });
    }
    recs.push({
      name: 'Mesa Turnip / AdrenoTools (ARMSX2 & Emulators)',
      desc: 'Open-source Vulkan драйвер для Adreno 6xx / 7xx (Eden, Dolphin, PPSSPP, Vita3K, Winlator)',
      url: 'https://github.com/bmdhacks/armsx2-turnip'
    });
  } else if (g.includes('xclipse') || (v.includes('exynos') && (s.includes('2200') || s.includes('2400') || s.includes('1480')))) {
    tier = 'XCLIPSE RADV';
    sub = 'AMD RDNA GPU — поддерживается Mesa RADV Xclipse (Vulkan)';
    recs.push({
      name: 'RADV Xclipse (JimVulkan)',
      desc: 'Кастомный Vulkan драйвер для Samsung Xclipse 920 / 530 / 940 (Exynos 2200 / 1480 / 2400)',
      url: 'https://github.com/JimVulkan/radv-xclipse'
    });
  } else if (g.includes('mali') || g.includes('immortalis') || v.includes('mediatek') || v.includes('tensor') || v.includes('exynos')) {
    const isModernMali = /g57|g68|g77|g78|g610|g710|g615|g715|g720|g725|g925|g1-ultra|immortalis/.test(g);
    tier = isModernMali ? 'MALI PANVK 1.4' : 'MALI BIFROST';
    sub = 'Поддерживаются PanVK / malisx2 поверх стокового kbase (/dev/mali0) без root';
    recs.push({
      name: 'malisx2 (Arm Mali kbase Vulkan)',
      desc: 'Быстрый Vulkan драйвер для ARMSX2 (PS2), Dolphin, Eden и Vita3K-Plus',
      url: 'https://github.com/bmdhacks/malisx2/releases'
    });
    recs.push({
      name: 'FristOneRR PanVK / Wrapper (Mali)',
      desc: 'Сборки Mesa PanVK Vulkan 1.4 для Mali Bifrost, Valhall и Immortalis',
      url: 'https://github.com/FristOneRR-Admin/FristOneRR-Wrapperv1/releases'
    });
  }

  tierEl.textContent = tier;
  subEl.textContent = sub;
  listEl.innerHTML = '';
  if (recs.length === 0) {
    listEl.innerHTML = '<div class="row"><div class="row-desc">Для этого GPU кастомные AdrenoTools-драйверы не требуются — используйте ANGLE (Vulkan) в карточке игры.</div></div>';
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
    myBox.innerHTML = '<div class="row"><div class="row-desc">Пока нет добавленных установленных игр — выберите ниже</div></div>';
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
    otherBox.innerHTML = '<div class="row"><div class="row-desc">Ничего не найдено</div></div>';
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
      more.innerHTML = '<div class="row-desc">Показано 60 из ' + others.length + ' — используйте поиск выше</div>';
      otherBox.appendChild(more);
    }
  }
}

async function tuneGame(pkg, dsPct, fpsVal, audioPreset, glDriver) {
  const a = audioPreset || 'auto';
  const g = glDriver || 'default';
  const r = await fetch('/api/games/tune/' + encodeURIComponent(pkg) + '/' + dsPct + '/' + fpsVal + '/' + encodeURIComponent(a) + '/' + encodeURIComponent(g), { method: 'POST', headers: POST_HEADERS });
  const d = await r.json();
  const gLbl = g === 'angle' ? ' / ANGLE→VK' : (g === 'native' ? ' / Native GLES' : '');
  showToast(d.ok ? ('Применено: ' + dsPct + '% / ' + (fpsVal ? fpsVal + ' FPS' : 'Auto') + (a !== 'auto' ? ' / ' + a : '') + gLbl) : 'Не удалось применить');
  await loadInstalledApps();
}

async function setHwuiRenderer(val) {
  const r = await fetch('/api/renderer/' + encodeURIComponent(val), { method: 'POST', headers: POST_HEADERS });
  const d = await r.json();
  showToast(d.ok ? ('HWUI 2D Renderer: ' + val.toUpperCase()) : 'Не удалось переключить (нет HW Vulkan)');
}

async function runArtMaintenance() {
  showToast('Запуск ART Deep Compile...');
  const r = await fetch('/api/art/cleanup', { method: 'POST', headers: POST_HEADERS });
  const d = await r.json();
  showToast(d.ok ? ('ART: в очереди игр ' + d.queued + (d.cleaned ? ' • cleanup OK' : '')) : 'Ошибка ART');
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
    document.getElementById('freeze-chip').textContent = d.frozen_count > 0 ? ('Заморожено: ' + d.frozen_count) : 'Автозаморозка';
    document.getElementById('driver-chip').style.display = (d.has_gpu_driver && d.snapdragon_game_driver) ? 'inline-block' : 'none';
    document.getElementById('lite-chip').style.display = d.lite_mode ? 'inline-block' : 'none';
    const tc = document.getElementById('therm-chip');
    tc.style.display = d.thermal_backed_off ? 'inline-block' : 'none';
    tc.textContent = d.thermal_stage >= 2 ? 'Thermal S2 (Hz↓)' : 'Thermal S1 (Lite)';
    document.getElementById('pkg').textContent = d.active_pkg === 'None' ? tr('waiting_game') : d.active_pkg;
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
    document.getElementById('temp').textContent = d.temp_c === null ? 'Температура: N/A' : d.temp_c + '°C / порог ' + d.temp_cutoff + '°C';
    const bar = document.getElementById('bat-bar');
    bar.style.width = Math.max(0, Math.min(100, d.battery)) + '%';
    bar.style.background = d.battery <= 15 ? 'var(--red)' : (d.battery <= 35 ? 'var(--amber)' : 'var(--green)');

    document.getElementById('hz').textContent = d.max_hz + ' ' + tr('hz_unit');
    document.getElementById('thermal').textContent = tr('heat') + ': ' + d.thermal_label;
    document.getElementById('android').textContent = 'Android ' + d.android.split(' ')[0];
    document.getElementById('games').textContent = d.rules_count + ' ' + tr('games_in_db');

    document.getElementById('frozen-num').textContent = d.frozen_count;
    document.getElementById('cutoff-desc').textContent = 'Защита от перегрева (порог ' + d.temp_cutoff + '°C)';
    document.getElementById('row-snapdragon').style.display = d.has_gpu_driver ? 'flex' : 'none';
    const renSel = document.getElementById('sel-renderer');
    if (renSel && d.renderer) renSel.value = d.renderer;

    ['auto_freeze_bg','lite_mode','snapdragon_game_driver','dnd_on_game','thermal_guard','force_refresh_rate','battery_saver_60hz','disable_animations'].forEach(k => {
      const el = document.getElementById('sw-' + k);
      if (el) el.checked = !!d[k];
    });
    renderExcludeUI(d.freeze_exclude);
  } catch (e) {}
}

async function setMode(m) {
  updateSegmented(m);
  await fetch('/api/profile/' + m, { method: 'POST', headers: POST_HEADERS });
  const labels = { gaming: 'Performance + автозаморозка', balanced: 'Balanced (Auto)', powersaver: 'Powersave включён' };
  showToast(labels[m] || 'Профиль обновлён');
  refresh();
}

async function toggleOpt(key, checked) {
  await fetch('/api/toggle/' + key + '/' + (checked ? '1' : '0'), { method: 'POST', headers: POST_HEADERS });
  showToast(tr('saved_toast'));
  refresh();
}

async function addGame(pkg) {
  showToast('Оптимизация ' + shortName(pkg) + '...');
  const r = await fetch('/api/games/add/' + encodeURIComponent(pkg), { method: 'POST', headers: POST_HEADERS });
  const d = await r.json();
  showToast(d.ok ? 'Игра добавлена и оптимизирована' : 'Некорректный или системный пакет');
  await loadInstalledApps();
  refresh();
}

function addGameFromInput() {
  const inp = document.getElementById('game-input');
  const pkg = inp.value.trim();
  if (!pkg || !pkg.includes('.')) {
    showToast('Выберите игру из списка или введите package');
    return;
  }
  inp.value = '';
  addGame(pkg);
}

async function removeGame(pkg) {
  await fetch('/api/games/remove/' + encodeURIComponent(pkg), { method: 'POST', headers: POST_HEADERS });
  showToast('Игра удалена из оптимизации');
  await loadInstalledApps();
  refresh();
}

async function launchGame(pkg) {
  showToast('Буст + автозаморозка фона...');
  await fetch('/api/games/launch/' + encodeURIComponent(pkg), { method: 'POST', headers: POST_HEADERS });
  refresh();
}

async function addExcludePkg(pkg) {
  const r = await fetch('/api/freeze-exclude/add/' + encodeURIComponent(pkg), { method: 'POST', headers: POST_HEADERS });
  const d = await r.json();
  showToast(d.ok ? 'Добавлено в исключения' : 'Некорректный пакет');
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
  await fetch('/api/freeze-exclude/remove/' + encodeURIComponent(pkg), { method: 'POST', headers: POST_HEADERS });
  showToast('Удалено из исключений');
  refresh();
}

async function unfreezeAll() {
  await fetch('/api/unfreeze', { method: 'POST', headers: POST_HEADERS });
  showToast('Все приложения разморожены');
  refresh();
}

async function cleanTweaks() {
  if (window.ShizuAudio && typeof window.ShizuAudio.setPreset === 'function') { try { window.ShizuAudio.setPreset('off'); } catch (e) {} }
  await fetch('/api/clean', { method: 'POST', headers: POST_HEADERS });
  showToast('Твики сброшены, авторежим активен');
  refresh();
}

const AUDIO_DESCS = {
  off: 'Системный звук без обработки (сервис остановлен)',
  footsteps: '10-band EQ + 3-band MBC: вытягивает тихие шаги (2.8–8 кГц), сжимает взрывы и выстрелы',
  bass: 'Плотный бас + headroom -2.5 дБ и brickwall-лимитер без хрипа',
  clarity: 'Чистая середина, разборчивый голос и мягкое выравнивание динамики'
};
const AUDIO_NAMES = {
  off: 'Выкл',
  footsteps: 'Шутеры (Шаги)',
  bass: 'Бас',
  clarity: 'Чистый звук'
};

function syncAudioUI(showFailureToast) {
  const sec = document.getElementById('audio-section');
  if (!sec || !window.ShizuAudio || typeof window.ShizuAudio.getStatusJson !== 'function') return;
  sec.style.display = 'block';
  try {
    const st = JSON.parse(window.ShizuAudio.getStatusJson() || '{}');
    const livePreset = st.running && AUDIO_DESCS[st.preset] ? st.preset : 'off';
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
      if (descEl) descEl.textContent = st.error || 'Прошивка заблокировала глобальные эффекты session 0';
      if (showFailureToast) showToast('HAL заблокировал session 0 на этом устройстве');
    } else if (!st.running || livePreset === 'off') {
      if (engEl) engEl.textContent = tr('aud_st_off');
      if (descEl) descEl.textContent = tr('aud_d_off');
    } else if (st.engine === 'control_lost' || !st.hasControl) {
      if (engEl) engEl.textContent = tr('aud_st_ctrl');
      if (descEl) descEl.textContent = 'Отключите встроенный Dolby/эквалайзер прошивки, чтобы отдать контроль';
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
      showToast('Игровой звук выключен');
    } else {
      showToast('Применяю: ' + (AUDIO_NAMES[preset] || preset) + '...');
      setTimeout(() => syncAudioUI(true), 450);
    }
  } catch (e) {
    showToast('Ошибка аудио-движка');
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
    showToast('Профиль загружен для бэкапа');
  } catch (e) {
    showToast('Ошибка экспорта');
  }
}

async function copyBackupText() {
  const ta = document.getElementById('backup-text');
  try {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      await navigator.clipboard.writeText(ta.value);
    } else {
      ta.select();
      document.execCommand('copy');
    }
    showToast('Конфиг скопирован в буфер');
  } catch (e) {
    showToast('Скопируйте текст вручную');
  }
}

async function applyBackupText() {
  const txt = document.getElementById('backup-text').value;
  if (!txt.trim()) return;
  const r = await fetch('/api/config/import', { method: 'POST', headers: POST_HEADERS, body: txt });
  const d = await r.json();
  showToast(d.ok ? 'Бэкап применён и сохранён' : 'Ошибка импорта конфига');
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
    const names = { auto: 'Тема: Авто', dark: 'Тема: Carbon', light: 'Тема: Lab', bubblegum: 'Тема: Candy Lab' };
    showToast(names[clean] || 'Тема обновлена');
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
    showToast(enabled ? 'Звук: авто-включение только в играх' : 'Звук: работает постоянно');
    setTimeout(() => syncAudioUI(false), 300);
  } catch (e) {}
}

syncAudioUI(false);
refresh();
setInterval(() => { if (!document.hidden) { refresh(); syncAudioUI(false); syncOverlayUI(); } }, 3000);
document.addEventListener('visibilitychange', () => { if (!document.hidden) { refresh(); syncAudioUI(false); syncOverlayUI(); } });
</script>
</body>
</html>"##;
