use crate::profiles::ProfileMode;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct AppRule {
    pub profile: ProfileMode,
    pub fps: Option<u32>,
    pub downscale: Option<f32>,
    pub touch_game: bool,
    pub lite_mode: Option<bool>,
    pub audio_preset: Option<String>,
    pub gl_driver: Option<String>,
}

impl AppRule {
    pub fn gaming_default() -> Self {
        Self {
            profile: ProfileMode::Gaming,
            fps: None,
            downscale: None,
            touch_game: true,
            lite_mode: None,
            audio_preset: None,
            gl_driver: None,
        }
    }

    pub fn powersave_default() -> Self {
        Self {
            profile: ProfileMode::Powersaver,
            fps: None,
            downscale: None,
            touch_game: false,
            lite_mode: None,
            audio_preset: None,
            gl_driver: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub default_profile: ProfileMode,
    pub screen_off_profile: ProfileMode,
    pub app_debounce_ms: u64,
    pub lite_mode: bool,
    pub dnd_on_game: bool,
    pub gms_gaming_idle: bool,
    pub oem_coop_mode: bool,
    pub snapdragon_game_driver: bool,
    pub auto_freeze_bg: bool,
    pub fixed_perf_mode: bool,
    pub cancel_bg_dexopt: bool,
    pub thermal_guard: bool,
    pub thermal_backoff_level: u32,
    pub battery_temp_cutoff_c: f32,
    pub disable_animations: bool,
    pub renderer: String,
    pub force_refresh_rate: bool,
    pub battery_saver_60hz: bool,
    pub powersaver_battery_pct: u32,
    pub native_notifications: bool,
    pub webui_port: u16,
    pub idle_background_pkgs: Vec<String>,
    pub freeze_during_game: Vec<String>,
    pub freeze_exclude: Vec<String>,
    pub app_rules: HashMap<String, AppRule>,
}

impl Default for Config {
    fn default() -> Self {
        let mut app_rules = HashMap::new();
        for pkg in [
            "com.tencent.ig",
            "com.pubg.krmobile",
            "com.miHoYo.GenshinImpact",
            "com.HoYoverse.hkrpgoversea",
            "com.kurogame.wutheringwaves.global",
            "com.activision.callofduty.shooter",
            "com.gameloft.android.ANMP.GloftA9HM",
            "com.hottagames.nte",
            "com.mobile.legends",
            "com.axlebolt.standoff2",
            "com.dts.freefireth",
            "com.riotgames.league.wildrift",
            "com.netease.newspike",
            "org.dolphinemu.dolphinemu",
            "org.ppsspp.ppsspp",
            "org.ppsspp.ppssppgold",
            "org.vita3k.emulator",
            "xyz.aethersx2.android",
            "com.armsx2.android",
            "org.citron.citron_emu",
            "dev.eden.eden_emulator",
            "com.winlator",
        ] {
            app_rules.insert(pkg.to_string(), AppRule::gaming_default());
        }
        for pkg in [
            "com.google.android.youtube",
            "com.google.android.apps.youtube.music",
            "com.instagram.android",
            "com.facebook.katana",
            "com.zhiliaoapp.musically",
        ] {
            app_rules.insert(pkg.to_string(), AppRule::powersave_default());
        }

        Self {
            default_profile: ProfileMode::Balanced,
            screen_off_profile: ProfileMode::Powersaver,
            app_debounce_ms: 2000,
            lite_mode: false,
            dnd_on_game: false,
            gms_gaming_idle: false,
            oem_coop_mode: false,
            snapdragon_game_driver: true,
            auto_freeze_bg: true,
            fixed_perf_mode: true,
            cancel_bg_dexopt: true,
            thermal_guard: true,
            thermal_backoff_level: 3,
            battery_temp_cutoff_c: 45.0,
            disable_animations: false,
            renderer: "auto".to_string(),
            force_refresh_rate: true,
            battery_saver_60hz: true,
            powersaver_battery_pct: 15,
            native_notifications: true,
            webui_port: 7878,
            idle_background_pkgs: Vec::new(),
            freeze_during_game: Vec::new(),
            freeze_exclude: Vec::new(),
            app_rules,
        }
    }
}

impl Config {
    pub fn load_from_file(path: &Path) -> Result<Self, String> {
        let content =
            fs::read_to_string(path).map_err(|e| format!("cannot read {:?}: {}", path, e))?;
        let mut cfg = Self::parse(&content);

        if let Some(parent) = path.parent() {
            let gamelist_path = parent.join("gamelist.txt");
            if gamelist_path.exists() {
                cfg.merge_gamelist(&gamelist_path);
            }
        }
        if cfg.app_rules.is_empty() {
            cfg.app_rules = Config::default().app_rules;
        }
        Ok(cfg)
    }

    pub fn merge_gamelist(&mut self, path: &Path) {
        if let Ok(content) = fs::read_to_string(path) {
            let mut added = 0usize;
            for raw in content.lines() {
                let pkg = raw.split('#').next().unwrap_or("").trim();
                if !pkg.is_empty() && pkg.contains('.') && !pkg.contains(' ') {
                    if !self.app_rules.contains_key(pkg) {
                        self.app_rules
                            .insert(pkg.to_string(), AppRule::gaming_default());
                        added += 1;
                    }
                }
            }
            if added > 0 {
                println!("[config] Merged {} games from {:?}", added, path);
            }
        }
    }

    pub fn parse(content: &str) -> Self {
        let mut cfg = Config {
            app_rules: HashMap::new(),
            ..Config::default()
        };

        let mut section = String::from("general");

        for raw_line in content.lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_lowercase();
                continue;
            }

            if let Some((k, v)) = line.split_once('=') {
                let key_raw = k.trim();
                let key_lc = key_raw.to_lowercase();
                let val = v.trim();

                match key_lc.as_str() {
                    "default_profile" => cfg.default_profile = parse_profile_mode(val),
                    "screen_off_profile" => cfg.screen_off_profile = parse_profile_mode(val),
                    "app_debounce_ms" => {
                        if let Ok(ms) = val.parse::<u64>() {
                            cfg.app_debounce_ms = ms;
                        }
                    }
                    "lite_mode" => cfg.lite_mode = parse_bool(val, false),
                    "dnd_on_game" => cfg.dnd_on_game = parse_bool(val, false),
                    "gms_gaming_idle" => cfg.gms_gaming_idle = parse_bool(val, false),
                    "oem_coop_mode" => cfg.oem_coop_mode = parse_bool(val, false),
                    "snapdragon_game_driver" => {
                        cfg.snapdragon_game_driver = parse_bool(val, true)
                    }
                    "auto_freeze_bg" => cfg.auto_freeze_bg = parse_bool(val, true),
                    "battery_temp_cutoff_c" | "battery_temp_cutoff" => {
                        if let Ok(t) = val.parse::<f32>() {
                            cfg.battery_temp_cutoff_c = t;
                        }
                    }
                    "fixed_perf_mode" => cfg.fixed_perf_mode = parse_bool(val, true),
                    "cancel_bg_dexopt" => cfg.cancel_bg_dexopt = parse_bool(val, true),
                    "thermal_guard" => cfg.thermal_guard = parse_bool(val, true),
                    "thermal_backoff_level" => {
                        if let Ok(n) = val.parse::<u32>() {
                            cfg.thermal_backoff_level = n;
                        }
                    }
                    "disable_animations" => cfg.disable_animations = parse_bool(val, false),
                    "renderer" => cfg.renderer = val.to_lowercase(),
                    "aggressive_gpu" => {} // deprecated no-op kept for config compatibility
                    "force_refresh_rate" => cfg.force_refresh_rate = parse_bool(val, true),
                    "battery_saver_60hz" => cfg.battery_saver_60hz = parse_bool(val, true),
                    "powersaver_battery_pct" => {
                        if let Ok(n) = val.parse::<u32>() {
                            cfg.powersaver_battery_pct = n;
                        }
                    }
                    "native_notifications" => cfg.native_notifications = parse_bool(val, true),
                    "webui_port" => {
                        if let Ok(p) = val.parse::<u16>() {
                            if p >= 1024 {
                                cfg.webui_port = p;
                            }
                        }
                    }
                    _ => {
                        if key_raw.contains('.') && !key_raw.contains(' ') {
                            cfg.app_rules
                                .insert(key_raw.to_string(), parse_app_rule(val));
                        }
                    }
                }
                continue;
            }

            match section.as_str() {
                "games" | "apps" => {
                    if line.contains('.') {
                        cfg.app_rules
                            .insert(line.to_string(), AppRule::gaming_default());
                    }
                }
                "idle_during_game" => {
                    cfg.idle_background_pkgs.push(line.to_string());
                }
                "freeze_during_game" => {
                    if line.contains('.') {
                        cfg.freeze_during_game.push(line.to_string());
                    }
                }
                "freeze_exclude" => {
                    if line.contains('.') {
                        cfg.freeze_exclude.push(line.to_string());
                    }
                }
                _ => {}
            }
        }

        cfg
    }
}

pub fn parse_profile_mode(val: &str) -> ProfileMode {
    match val.trim().to_lowercase().as_str() {
        "performance" | "gaming" | "game" => ProfileMode::Gaming,
        "powersave" | "powersave+" | "powersaver" | "battery" => ProfileMode::Powersaver,
        _ => ProfileMode::Balanced,
    }
}

fn parse_app_rule(val: &str) -> AppRule {
    let mut parts = val.split(';');
    let first = parts.next().unwrap_or("balanced").trim();

    let (profile, rest_items): (ProfileMode, Vec<&str>) = if first.contains(':') {
        (ProfileMode::Gaming, val.split(',').collect())
    } else {
        (parse_profile_mode(first), parts.collect())
    };

    let mut rule = AppRule {
        profile,
        fps: None,
        downscale: None,
        touch_game: profile == ProfileMode::Gaming,
        lite_mode: None,
        audio_preset: None,
        gl_driver: None,
    };

    for item in rest_items {
        let token = item.trim();
        let kv = token.split_once('=').or_else(|| token.split_once(':'));
        if let Some((k, v)) = kv {
            match k.trim().to_lowercase().as_str() {
                "fps" => rule.fps = v.trim().parse::<u32>().ok(),
                "downscale" => rule.downscale = v.trim().parse::<f32>().ok(),
                "touch" => {
                    rule.touch_game =
                        matches!(v.trim().to_lowercase().as_str(), "game" | "1" | "on" | "true")
                }
                "render_boost" => {} // deprecated no-op kept for config compatibility
                "lite" | "lite_mode" => rule.lite_mode = Some(parse_bool(v.trim(), false)),
                "audio" => {
                    let a = v.trim().to_lowercase();
                    if matches!(a.as_str(), "footsteps" | "bass" | "clarity" | "off") {
                        rule.audio_preset = Some(a);
                    }
                }
                "driver" | "gl" | "gl_driver" => {
                    let d = v.trim().to_lowercase();
                    if matches!(d.as_str(), "angle" | "native") {
                        rule.gl_driver = Some(d);
                    }
                }
                "angle" => {
                    if parse_bool(v.trim(), false) {
                        rule.gl_driver = Some("angle".to_string());
                    }
                }
                _ => {}
            }
        }
    }
    rule
}

fn parse_bool(val: &str, default: bool) -> bool {
    match val.to_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_general_keys_and_rules() {
        let conf = r#"
# comment
DEFAULT_PROFILE=balanced
webui_port=8080
lite_mode=true
BATTERY_TEMP_CUTOFF=43.5
com.tencent.ig=performance;fps=120;downscale=0.85;audio=footsteps;driver=angle;lite=1
com.google.android.youtube=powersave

[freeze_exclude]
org.telegram.messenger
com.discord
"#;
        let cfg = Config::parse(conf);
        assert_eq!(cfg.webui_port, 8080);
        assert!(cfg.lite_mode);
        assert!((cfg.battery_temp_cutoff_c - 43.5).abs() < 0.01);
        let pubg = cfg.app_rules.get("com.tencent.ig").unwrap();
        assert_eq!(pubg.profile, ProfileMode::Gaming);
        assert_eq!(pubg.fps, Some(120));
        assert_eq!(pubg.downscale, Some(0.85));
        assert_eq!(pubg.audio_preset.as_deref(), Some("footsteps"));
        assert_eq!(pubg.gl_driver.as_deref(), Some("angle"));
        assert_eq!(pubg.lite_mode, Some(true));
        assert_eq!(
            cfg.app_rules.get("com.google.android.youtube").unwrap().profile,
            ProfileMode::Powersaver
        );
        assert_eq!(cfg.freeze_exclude, vec!["org.telegram.messenger", "com.discord"]);
    }
}
