use crate::shell::run_cmd;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

const STATE_FILE: &str = "/data/local/tmp/shizuboost/frozen_state.txt";
const STATE_TMP: &str = "/data/local/tmp/shizuboost/frozen_state.txt.tmp";
const MAX_AUTO_FREEZE_PER_SESSION: usize = 25;

/// Hail-inspired non-destructive app freezer for Shizuku (UID 2000, Android 13-17).
/// Uses `RUN_ANY_IN_BACKGROUND ignore` + one-shot `am force-stop` + `pm suspend`
/// instead of `pm disable-user`, so launcher icons, widgets, and app data stay intact.
#[derive(Debug, Default)]
pub struct AppFreezer {
    frozen_pkgs: HashSet<String>,
}

impl AppFreezer {
    pub fn new() -> Self {
        Self {
            frozen_pkgs: HashSet::new(),
        }
    }

    /// Loads existing `frozen_state.txt` into memory so CLI `freeze`/`unfreeze`/`launch`
    /// commands preserve other previously frozen packages.
    pub fn load_state() -> Self {
        Self {
            frozen_pkgs: read_state_file(),
        }
    }

    pub fn frozen_count(&self) -> usize {
        self.frozen_pkgs.len()
    }

    /// Safety guard: never freeze core Android, ShizuBoost itself, launchers, Play Store, Shizuku, Termux, or GMS.
    pub fn is_protected(pkg: &str) -> bool {
        matches!(
            pkg,
            "android"
                | "com.shizuboost.app"
                | "com.android.systemui"
                | "com.android.phone"
                | "com.android.settings"
                | "com.android.shell"
                | "com.android.vending"
                | "com.google.android.gms"
                | "com.google.android.gsf"
                | "com.termux"
                | "moe.shizuku.privileged.api"
                | "rikka.shizuku"
                | "com.miui.home"
                | "com.sec.android.app.launcher"
                | "com.android.launcher3"
                | "com.google.android.apps.nexuslauncher"
                | "com.oppo.launcher"
                | "com.oneplus.launcher"
                | "com.bbk.launcher2"
                | "com.transsion.XOSLauncher"
                | "com.transsion.hilauncher"
                | "com.huawei.android.launcher"
        ) || pkg.starts_with("com.android.providers.")
            || pkg.starts_with("com.android.inputmethod.")
            || pkg.starts_with("com.google.android.inputmethod.")
    }

    /// Discovers currently running third-party user apps (UID 2000 safe) by intersecting
    /// `pm list packages -3 --user 0` with live process names from `ps -A -o NAME`.
    pub fn discover_running_third_party_pkgs(dry_run: bool) -> Vec<String> {
        if dry_run {
            return Vec::new();
        }
        let mut installed = HashSet::new();
        if let Ok(out) = run_cmd("pm", &["list", "packages", "-3", "--user", "0"], false) {
            for line in out.lines() {
                if let Some(pkg) = line.trim().strip_prefix("package:") {
                    if !pkg.is_empty() {
                        installed.insert(pkg.to_string());
                    }
                }
            }
        }
        if installed.is_empty() {
            return Vec::new();
        }

        let ps_out = run_cmd("ps", &["-A", "-o", "NAME"], false)
            .or_else(|_| run_cmd("ps", &["-A"], false))
            .unwrap_or_default();

        let mut running = HashSet::new();
        for line in ps_out.lines() {
            let token = line.split_whitespace().last().unwrap_or("").trim();
            let base = token.split(':').next().unwrap_or("");
            if !base.is_empty() && installed.contains(base) {
                running.insert(base.to_string());
            }
        }

        let mut list: Vec<String> = running.into_iter().collect();
        list.sort_unstable();
        list
    }

    /// Checks whether `pkg` is installed for user 0 before issuing AppOps/force-stop/suspend.
    fn is_installed(pkg: &str, dry_run: bool) -> bool {
        if dry_run {
            return true;
        }
        match run_cmd("pm", &["path", "--user", "0", pkg], false) {
            Ok(out) => !out.is_empty(),
            Err(_) => false,
        }
    }

    /// Non-destructively freezes `pkg` (Hail Suspend method under UID 2000):
    /// 0) Verify package is installed & not protected
    /// 1) Deny RUN_ANY_IN_BACKGROUND so services don't respawn
    /// 2) One-shot `am force-stop --user 0`
    /// 3) `pm suspend --user 0` with stdout error verification
    pub fn freeze_pkg(&mut self, pkg: &str, dry_run: bool) -> bool {
        if Self::is_protected(pkg) {
            println!("[freeze] Skipping protected system package: {}", pkg);
            return false;
        }
        if self.frozen_pkgs.contains(pkg) {
            return true;
        }
        if !Self::is_installed(pkg, dry_run) {
            println!("[freeze] Skipping not-installed package: {}", pkg);
            return false;
        }

        let _ = run_cmd(
            "cmd",
            &[
                "appops",
                "set",
                "--user",
                "0",
                pkg,
                "RUN_ANY_IN_BACKGROUND",
                "ignore",
            ],
            dry_run,
        );
        let _ = run_cmd("am", &["force-stop", "--user", "0", pkg], dry_run);

        match run_cmd("pm", &["suspend", "--user", "0", pkg], dry_run) {
            Ok(out) => {
                let lc = out.to_lowercase();
                if !dry_run
                    && (lc.contains("could not")
                        || lc.contains("failed")
                        || lc.contains("error")
                        || lc.contains("exception"))
                {
                    rollback_appops(pkg, dry_run);
                    println!("[warn] pm suspend rejected {}: {}", pkg, out);
                    return false;
                }
                self.frozen_pkgs.insert(pkg.to_string());
                merge_add_state_file(pkg, dry_run);
                println!("[freeze] Suspended {} (non-destructive)", pkg);
                true
            }
            Err(e) => {
                rollback_appops(pkg, dry_run);
                println!("[warn] Could not suspend {}: {}", pkg, e);
                false
            }
        }
    }

    /// Cleanly unfreezes `pkg` so it launches normally without any breakage.
    /// Removes ONLY `pkg` from `frozen_state.txt` so concurrent CLI-frozen apps remain tracked.
    pub fn unfreeze_pkg(&mut self, pkg: &str, dry_run: bool) {
        let _ = run_cmd("pm", &["unsuspend", "--user", "0", pkg], dry_run);
        rollback_appops(pkg, dry_run);
        self.frozen_pkgs.remove(pkg);
        merge_remove_state_file(pkg, dry_run);
        println!("[freeze] Unsuspended {}", pkg);
    }

    /// Freezes a list of background packages while gaming (skipping the active game itself).
    pub fn freeze_list(&mut self, pkgs: &[String], active_game: Option<&str>, dry_run: bool) {
        for pkg in pkgs {
            if Some(pkg.as_str()) == active_game {
                continue;
            }
            self.freeze_pkg(pkg, dry_run);
        }
    }

    /// Automatic background freezer triggered on game launch:
    /// freezes currently running third-party apps + any manual `extra_freeze` entries,
    /// while strictly skipping the active game, protected packages, `exclude` whitelist,
    /// and other registered games.
    pub fn auto_freeze_background(
        &mut self,
        active_game: Option<&str>,
        extra_freeze: &[String],
        exclude: &[String],
        gaming_pkgs: &HashSet<String>,
        dry_run: bool,
    ) {
        let exclude_set: HashSet<&str> = exclude.iter().map(String::as_str).collect();
        let extra_set: HashSet<&str> = extra_freeze.iter().map(String::as_str).collect();
        let dynamic_safe = detect_dynamic_protected_pkgs(dry_run);
        let running = Self::discover_running_third_party_pkgs(dry_run);
        let running_set: HashSet<&str> = running.iter().map(String::as_str).collect();
        let mut candidates: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for pkg in extra_freeze {
            if seen.insert(pkg.clone()) {
                candidates.push(pkg.clone());
            }
        }
        for pkg in &running {
            if gaming_pkgs.contains(pkg) {
                continue;
            }
            if seen.insert(pkg.clone()) {
                candidates.push(pkg.clone());
            }
        }

        let mut batch: Vec<String> = Vec::new();
        for pkg in candidates {
            if batch.len() >= MAX_AUTO_FREEZE_PER_SESSION {
                break;
            }
            let explicitly_requested = extra_set.contains(pkg.as_str());
            if Some(pkg.as_str()) == active_game
                || self.frozen_pkgs.contains(&pkg)
                || Self::is_protected(&pkg)
                || dynamic_safe.contains(&pkg)
                || exclude_set.contains(pkg.as_str())
                || (!explicitly_requested && is_sensitive_bg_pkg(&pkg))
            {
                continue;
            }
            // Skip redundant `pm path` check if already discovered via `pm list packages -3`
            if !running_set.contains(pkg.as_str()) && !Self::is_installed(&pkg, dry_run) {
                continue;
            }
            batch.push(pkg);
        }

        if batch.is_empty() {
            return;
        }

        for pkg in &batch {
            let _ = run_cmd(
                "cmd",
                &[
                    "appops",
                    "set",
                    "--user",
                    "0",
                    pkg,
                    "RUN_ANY_IN_BACKGROUND",
                    "ignore",
                ],
                dry_run,
            );
            let _ = run_cmd("am", &["force-stop", "--user", "0", pkg], dry_run);
        }

        // Single batched `pm suspend --user 0 pkg1 pkg2 ...` (5-8x faster than per-package forks)
        let mut suspend_args: Vec<&str> = Vec::with_capacity(batch.len() + 3);
        suspend_args.extend_from_slice(&["suspend", "--user", "0"]);
        for pkg in &batch {
            suspend_args.push(pkg.as_str());
        }

        let batch_ok = match run_cmd("pm", &suspend_args, dry_run) {
            Ok(out) => {
                let lc = out.to_lowercase();
                dry_run
                    || !(lc.contains("could not")
                        || lc.contains("failed")
                        || lc.contains("error")
                        || lc.contains("exception"))
            }
            Err(_) => false,
        };

        let mut frozen_now = 0usize;
        if batch_ok {
            for pkg in batch {
                self.frozen_pkgs.insert(pkg);
                frozen_now += 1;
            }
            merge_add_many_state_file(&self.frozen_pkgs, dry_run);
        } else {
            // Fallback to per-package suspend so one bad package never blocks the rest
            for pkg in batch {
                match run_cmd("pm", &["suspend", "--user", "0", &pkg], dry_run) {
                    Ok(out) => {
                        let lc = out.to_lowercase();
                        if dry_run
                            || !(lc.contains("could not")
                                || lc.contains("failed")
                                || lc.contains("error")
                                || lc.contains("exception"))
                        {
                            self.frozen_pkgs.insert(pkg);
                            frozen_now += 1;
                        } else {
                            rollback_appops(&pkg, dry_run);
                        }
                    }
                    Err(_) => rollback_appops(&pkg, dry_run),
                }
            }
            if frozen_now > 0 {
                merge_add_many_state_file(&self.frozen_pkgs, dry_run);
            }
        }

        if frozen_now > 0 {
            println!(
                "[freeze:auto] Auto-suspended {} running background app(s) (batched)",
                frozen_now
            );
        }
    }

    /// Unfreezes all packages currently frozen by this daemon instance in a single batch.
    pub fn unfreeze_all(&mut self, dry_run: bool) {
        if self.frozen_pkgs.is_empty() {
            return;
        }
        let list: Vec<String> = self.frozen_pkgs.drain().collect();
        let mut args: Vec<&str> = Vec::with_capacity(list.len() + 3);
        args.extend_from_slice(&["unsuspend", "--user", "0"]);
        for pkg in &list {
            args.push(pkg.as_str());
        }
        if run_cmd("pm", &args, dry_run).is_err() {
            for pkg in &list {
                let _ = run_cmd("pm", &["unsuspend", "--user", "0", pkg], dry_run);
            }
        }
        for pkg in &list {
            rollback_appops(pkg, dry_run);
        }
        merge_remove_many_state_file(&list, dry_run);
        println!("[freeze] Unsuspended {} app(s) (batched)", list.len());
    }

    /// Recovers and unsuspends any packages in memory OR leftover in `frozen_state.txt`.
    pub fn recover_leftover_frozen(&mut self, dry_run: bool) {
        let mut to_unfreeze: HashSet<String> = self.frozen_pkgs.clone();
        to_unfreeze.extend(read_state_file());
        let count = to_unfreeze.len();
        for pkg in to_unfreeze {
            self.unfreeze_pkg(&pkg, dry_run);
        }
        if count > 0 {
            println!("[freeze] Recovered and unsuspended {} app(s)", count);
        }
    }

    /// Hail-style safe launch: unsuspends `pkg` first, then resolves its main launcher
    /// activity via `cmd package resolve-activity` + `am start --user 0` (fallback: `monkey`).
    pub fn safe_launch(&mut self, pkg: &str, dry_run: bool) {
        self.unfreeze_pkg(pkg, dry_run);

        if !dry_run {
            if let Ok(resolved) = run_cmd(
                "cmd",
                &["package", "resolve-activity", "--brief", "--user", "0", pkg],
                false,
            ) {
                if let Some(component) = resolved
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|l| l.contains('/'))
                {
                    if run_cmd("am", &["start", "--user", "0", "-n", component], false).is_ok() {
                        return;
                    }
                }
            }
        }

        let _ = run_cmd(
            "monkey",
            &["-p", pkg, "-c", "android.intent.category.LAUNCHER", "1"],
            dry_run,
        );
    }
}

/// Dynamically resolves the user's active IME keyboard and active Home launcher
/// so third-party keyboards (SwiftKey, Yandex, etc.) and launchers (Nova, Lawnchair) are never frozen.
fn detect_dynamic_protected_pkgs(dry_run: bool) -> HashSet<String> {
    let mut safe = HashSet::new();
    if dry_run {
        return safe;
    }
    if let Ok(ime) = run_cmd("settings", &["get", "secure", "default_input_method"], false) {
        if let Some((pkg, _)) = ime.trim().split_once('/') {
            if !pkg.is_empty() && pkg.contains('.') {
                safe.insert(pkg.to_string());
            }
        }
    }
    if let Ok(home) = run_cmd(
        "cmd",
        &[
            "package",
            "resolve-activity",
            "--brief",
            "-a",
            "android.intent.action.MAIN",
            "-c",
            "android.intent.category.HOME",
        ],
        false,
    ) {
        if let Some(line) = home.lines().rev().map(str::trim).find(|l| l.contains('/')) {
            if let Some((pkg, _)) = line.split_once('/') {
                if !pkg.is_empty() && pkg.contains('.') {
                    safe.insert(pkg.to_string());
                }
            }
        }
    }
    safe
}

/// Skips VPNs, keyboards, launchers, and accessibility services during automatic background freezing.
fn is_sensitive_bg_pkg(pkg: &str) -> bool {
    let lc = pkg.to_lowercase();
    [
        "vpn",
        "wireguard",
        "v2ray",
        "clash",
        "xray",
        "nekobox",
        "singbox",
        "amnezia",
        "hiddify",
        "openvpn",
        "adguard",
        "keyboard",
        "swiftkey",
        "gboard",
        "launcher",
        "accessibility",
        "rootlessjamesdsp",
        "viper4android",
    ]
    .iter()
    .any(|kw| lc.contains(kw))
}

fn rollback_appops(pkg: &str, dry_run: bool) {
    let _ = run_cmd(
        "cmd",
        &[
            "appops",
            "set",
            "--user",
            "0",
            pkg,
            "RUN_ANY_IN_BACKGROUND",
            "allow",
        ],
        dry_run,
    );
}

fn read_state_file() -> HashSet<String> {
    let mut set = HashSet::new();
    if let Ok(content) = fs::read_to_string(STATE_FILE) {
        for line in content.lines() {
            let pkg = line.trim();
            if !pkg.is_empty() && pkg.contains('.') {
                set.insert(pkg.to_string());
            }
        }
    }
    set
}

fn write_state_file(set: &HashSet<String>, dry_run: bool) {
    if dry_run {
        return;
    }
    if set.is_empty() {
        let _ = fs::remove_file(STATE_FILE);
        return;
    }
    if let Some(parent) = Path::new(STATE_FILE).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut lines: Vec<&str> = set.iter().map(String::as_str).collect();
    lines.sort_unstable();
    if fs::write(STATE_TMP, lines.join("\n")).is_ok() {
        let _ = fs::rename(STATE_TMP, STATE_FILE);
    }
}

fn merge_add_state_file(pkg: &str, dry_run: bool) {
    if dry_run {
        return;
    }
    let mut set = read_state_file();
    set.insert(pkg.to_string());
    write_state_file(&set, false);
}

fn merge_add_many_state_file(pkgs: &HashSet<String>, dry_run: bool) {
    if dry_run {
        return;
    }
    let mut set = read_state_file();
    set.extend(pkgs.iter().cloned());
    write_state_file(&set, false);
}

fn merge_remove_state_file(pkg: &str, dry_run: bool) {
    if dry_run {
        return;
    }
    let mut set = read_state_file();
    set.remove(pkg);
    write_state_file(&set, false);
}

fn merge_remove_many_state_file(pkgs: &[String], dry_run: bool) {
    if dry_run {
        return;
    }
    let mut set = read_state_file();
    for pkg in pkgs {
        set.remove(pkg);
    }
    write_state_file(&set, false);
}
