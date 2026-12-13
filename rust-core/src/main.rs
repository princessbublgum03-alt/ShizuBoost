mod config;
mod display;
mod freezer;
mod monitor;
mod notify;
mod profiles;
mod shell;
mod signals;
mod soc;
mod webui;

use config::Config;
use freezer::AppFreezer;
use profiles::Optimizer;
use shell::{getprop, run_cmd};
use soc::{DeviceInfo, PrivilegeLevel};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PID_FILE: &str = "/data/local/tmp/shizuboost/shizuboost.pid";

fn print_usage() {
    println!(
        "ShizuBoost v1.4.0 - Shizuku (UID 2000, No-Root) Graphics, ANGLE & Game Optimizer (Android 13-17)

USAGE:
    shizuboost stats | -s [--json]
    shizuboost --stream <interval_ms>
    shizuboost performance | balanced | powersave [--dry-run]
    shizuboost boost <package_name> [--config <path>] [--dry-run]
    shizuboost freeze <package_name> [--dry-run]
    shizuboost unfreeze [package_name] [--dry-run]
    shizuboost launch <package_name> [--dry-run]
    shizuboost daemon [--config <path>] [--webui] [--dry-run]
    shizuboost save-logs
    shizuboost clean <tweaks|config|all> [--config <path>] [--dry-run]"
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return;
    }

    let mut dry_run = false;
    let mut enable_webui = false;
    let mut json_output = false;
    let mut stream_ms: Option<u64> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut positional: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--webui" => {
                enable_webui = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--stream" => {
                if i + 1 < args.len() {
                    stream_ms = Some(args[i + 1].parse::<u64>().unwrap_or(1000).max(250));
                    i += 2;
                } else {
                    stream_ms = Some(1000);
                    i += 1;
                }
            }
            "--config" | "-c" => {
                if i + 1 < args.len() {
                    config_path = Some(PathBuf::from(&args[i + 1]));
                    i += 2;
                } else {
                    eprintln!("Error: --config requires a file path");
                    process::exit(1);
                }
            }
            other => {
                positional.push(other.to_string());
                i += 1;
            }
        }
    }

    let device = DeviceInfo::detect();

    let config = match &config_path {
        Some(path) => match Config::load_from_file(path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Error loading config: {}", e);
                process::exit(1);
            }
        },
        None => Config::default(),
    };

    if let Some(interval) = stream_ms {
        let shared = Arc::new(Mutex::new(Optimizer::new(device, config, dry_run)));
        loop {
            println!("{}", webui::build_stats_json(&shared));
            thread::sleep(Duration::from_millis(interval));
        }
    }

    if positional.is_empty() {
        print_usage();
        return;
    }

    match positional[0].as_str() {
        "stats" | "info" | "-s" => {
            if json_output {
                let shared = Arc::new(Mutex::new(Optimizer::new(device, config, dry_run)));
                println!("{}", webui::build_stats_json(&shared));
            } else {
                let max_hz = display::detect_max_refresh_rate().unwrap_or(60);
                device.print_summary(max_hz);
            }
        }
        "freeze" => {
            if positional.len() < 2 {
                eprintln!("Error: specify a package name, e.g. `shizuboost freeze com.instagram.android`");
                process::exit(1);
            }
            warn_if_unprivileged(&device, dry_run);
            let mut freezer = AppFreezer::load_state();
            freezer.freeze_pkg(&positional[1], dry_run);
        }
        "unfreeze" => {
            warn_if_unprivileged(&device, dry_run);
            let mut freezer = AppFreezer::load_state();
            if positional.len() >= 2 {
                freezer.unfreeze_pkg(&positional[1], dry_run);
            } else {
                freezer.recover_leftover_frozen(dry_run);
            }
        }
        "launch" => {
            if positional.len() < 2 {
                eprintln!("Error: specify a package name, e.g. `shizuboost launch com.instagram.android`");
                process::exit(1);
            }
            warn_if_unprivileged(&device, dry_run);
            let mut freezer = AppFreezer::load_state();
            freezer.safe_launch(&positional[1], dry_run);
        }
        "save-logs" => {
            export_bugreport(&device);
        }
        "performance" | "gaming" => {
            warn_if_unprivileged(&device, dry_run);
            let mut opt = Optimizer::new(device, config, dry_run);
            opt.apply_gaming(None, None);
        }
        "balanced" | "restore" => {
            warn_if_unprivileged(&device, dry_run);
            let mut opt = Optimizer::new(device, config, dry_run);
            opt.freezer.recover_leftover_frozen(dry_run);
            opt.shutdown_cleanup();
        }
        "powersave" | "powersave+" | "powersaver" => {
            warn_if_unprivileged(&device, dry_run);
            let mut opt = Optimizer::new(device, config, dry_run);
            opt.apply_powersaver(None);
        }
        "boost" => {
            if positional.len() < 2 {
                eprintln!("Error: specify a package name, e.g. `shizuboost boost com.tencent.ig`");
                process::exit(1);
            }
            warn_if_unprivileged(&device, dry_run);
            let pkg = &positional[1];
            let rule = config.app_rules.get(pkg).cloned();
            let mut opt = Optimizer::new(device, config, dry_run);
            opt.apply_gaming(Some(pkg), rule.as_ref());
        }
        "profile" => {
            let target = positional.get(1).map(String::as_str).unwrap_or("");
            warn_if_unprivileged(&device, dry_run);
            let mut opt = Optimizer::new(device, config, dry_run);
            match target {
                "performance" | "gaming" => opt.apply_gaming(None, None),
                "balanced" => {
                    opt.freezer.recover_leftover_frozen(dry_run);
                    opt.shutdown_cleanup();
                }
                "powersave" | "powersaver" => opt.apply_powersaver(None),
                _ => {
                    eprintln!("Error: profile must be one of: performance | balanced | powersave");
                    process::exit(1);
                }
            }
        }
        "clean" => {
            let scope = positional.get(1).map(String::as_str).unwrap_or("tweaks");
            warn_if_unprivileged(&device, dry_run);
            let mut opt = Optimizer::new(device, config, dry_run);
            match scope {
                "tweaks" => {
                    opt.freezer.recover_leftover_frozen(dry_run);
                    opt.shutdown_cleanup();
                    println!("[clean] Tweaks reverted, driver opt-in restored & frozen apps unsuspended.");
                }
                "config" => {
                    remove_config_file(config_path.as_ref(), dry_run);
                }
                "all" => {
                    let _ = run_cmd("pkill", &["-TERM", "-f", "shizuboost daemon"], dry_run);
                    thread::sleep(Duration::from_millis(800));
                    if !dry_run {
                        let _ = fs::remove_file(PID_FILE);
                    }
                    opt.freezer.recover_leftover_frozen(dry_run);
                    opt.shutdown_cleanup();
                    remove_config_file(config_path.as_ref(), dry_run);
                    println!("[clean] Full rollback completed.");
                }
                _ => {
                    eprintln!("Error: clean scope must be one of: tweaks | config | all");
                    process::exit(1);
                }
            }
        }
        "daemon" => {
            warn_if_unprivileged(&device, dry_run);
            signals::install_handlers();
            if !dry_run {
                if let Some(parent) = std::path::Path::new(PID_FILE).parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(PID_FILE, format!("{}\n", process::id()));
            }
            let webui_port = config.webui_port;
            let mut opt = Optimizer::new(device, config, dry_run);
            opt.device.print_summary(opt.display.max_hz);
            opt.apply_startup_graphics_hints();
            let shared = Arc::new(Mutex::new(opt));

            if enable_webui {
                webui::spawn_webui_server(Arc::clone(&shared), webui_port, config_path.clone());
            }

            let res = monitor::run_daemon(shared, config_path);
            if !dry_run {
                let _ = fs::remove_file(PID_FILE);
            }
            if let Err(e) = res {
                eprintln!("Daemon error: {}", e);
                process::exit(1);
            }
        }
        unknown => {
            eprintln!("Unknown command: {}", unknown);
            print_usage();
            process::exit(1);
        }
    }
}

fn export_bugreport(device: &DeviceInfo) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let out_path = format!("/sdcard/Download/shizuboost_report_{}.txt", ts);
    let fingerprint = getprop("ro.build.fingerprint");
    let daemon_log = fs::read_to_string("/data/local/tmp/shizuboost/daemon.log")
        .unwrap_or_else(|_| "(no daemon.log found)".to_string());

    let report = format!(
        "=== ShizuBoost v1.4.0 Diagnostic Report ===\n\
         Privilege   : {}\n\
         Chipset     : {} ({})\n\
         Platform    : {} | Topology: {}\n\
         Android     : {}\n\
         Fingerprint : {}\n\
         Kernel      : {}\n\n\
         === Daemon Log ===\n{}\n",
        device.privilege,
        device.vendor,
        device.soc_model,
        device.platform,
        device.cpu_topology,
        device.android_label(),
        fingerprint,
        device.kernel_version,
        daemon_log
    );

    match fs::write(&out_path, report) {
        Ok(_) => println!("[logs] Diagnostic report saved to {}", out_path),
        Err(e) => eprintln!("[logs] Failed to write {}: {}", out_path, e),
    }
}

fn remove_config_file(path: Option<&PathBuf>, dry_run: bool) {
    let target = path
        .cloned()
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp/shizuboost/app_profiles.conf"));
    if dry_run {
        println!("[dry-run] rm -f {:?}", target);
        return;
    }
    match fs::remove_file(&target) {
        Ok(_) => println!("[clean] Removed config {:?}", target),
        Err(e) => println!("[clean] Config {:?} not removed: {}", target, e),
    }
}

fn warn_if_unprivileged(device: &DeviceInfo, dry_run: bool) {
    if !dry_run && matches!(device.privilege, PrivilegeLevel::Unprivileged(_)) {
        eprintln!(
            "[warn] Running as {}. Launch via Shizuku (`rish`) or ADB debugging (UID 2000) — no Root needed.",
            device.privilege
        );
    }
}
