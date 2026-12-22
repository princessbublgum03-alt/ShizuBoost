use crate::shell::run_cmd;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

const STATE_FILE: &str = "/data/local/tmp/shizuboost/frozen_state.txt";
const STATE_TMP: &str = "/data/local/tmp/shizuboost/frozen_state.txt.tmp";
const STATE_LOCK_FILE: &str = "/data/local/tmp/shizuboost/frozen_state.lock";
const MAX_AUTO_FREEZE_PER_SESSION: usize = 25;

/// Hail-inspired non-destructive app freezer for Shizuku (UID 2000, Android 13-17).
/// Verifies `pm suspend` succeeds BEFORE issuing `RUN_ANY_IN_BACKGROUND ignore` + `am force-stop`,
/// and rolls back AppOps to `default` (preserving user-configured battery restrictions).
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
                | "cn.nubia.gamelauncher"
                | "cn.nubia.gameassist"
                | "com.vivo.gamecube"
                | "com.vivo.game"
                | "com.vivo.gamewatch"
                | "com.miui.securitycenter"
                | "com.xiaomi.joyose"
                | "com.oplus.games"
                | "com.coloros.gamespace"
                | "com.heytap.games"
                | "com.samsung.android.game.gametools"
                | "com.samsung.android.game.gamehome"
                | "com.samsung.android.game.gos"
                | "com.asus.gamewidget"
                | "com.asus.rogservice"
                | "com.blackshark.sharkspace"
                | "com.zui.game.service"
        ) || pkg.starts_with("com.android.providers.")
            || pkg.starts_with("com.android.inputmethod.")
            || pkg.starts_with("com.google.android.inputmethod.")
    }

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
    /// 1) `pm suspend --user 0` FIRST (so rejected ROMs don't needlessly kill the app)
    /// 2) Deny RUN_ANY_IN_BACKGROUND + one-shot `am force-stop --user 0`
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

        match run_cmd("pm", &["suspend", "--user", "0", pkg], dry_run) {
            Ok(out) => {
                if !dry_run && !is_suspend_state_ok(&out, pkg, true) {
                    println!("[warn] pm suspend rejected {}: {}", pkg, out);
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
                self.frozen_pkgs.insert(pkg.to_string());
                merge_add_state_file(pkg, dry_run);
                println!("[freeze] Suspended {} (non-destructive)", pkg);
                true
            }
            Err(e) => {
                println!("[warn] Could not suspend {}: {}", pkg, e);
                false
            }
        }
    }

    pub fn unfreeze_pkg(&mut self, pkg: &str, dry_run: bool) -> bool {
        let ok = match run_cmd("pm", &["unsuspend", "--user", "0", pkg], dry_run) {
            Ok(out) => dry_run || is_suspend_state_ok(&out, pkg, false),
            Err(e) => {
                println!("[warn] Could not unsuspend {}: {}", pkg, e);
                false
            }
        };
        if !ok {
            return false;
        }
        rollback_appops(pkg, dry_run);
        self.frozen_pkgs.remove(pkg);
        merge_remove_state_file(pkg, dry_run);
        println!("[freeze] Unsuspended {}", pkg);
        true
    }

    pub fn freeze_list(&mut self, pkgs: &[String], active_game: Option<&str>, dry_run: bool) {
        for pkg in pkgs {
            if Some(pkg.as_str()) == active_game {
                continue;
            }
            self.freeze_pkg(pkg, dry_run);
        }
    }

    pub fn auto_freeze_background(
        &mut self,
        active_game: Option<&str>,
        extra_freeze: &[String],
        exclude: &[String],
        gaming_pkgs: &HashSet<String>,
        dry_run: bool,
    ) {
        self.auto_freeze_background_with_running(
            active_game,
            extra_freeze,
            exclude,
            gaming_pkgs,
            None,
            dry_run,
        );
    }

    pub fn auto_freeze_background_with_running(
        &mut self,
        active_game: Option<&str>,
        extra_freeze: &[String],
        exclude: &[String],
        gaming_pkgs: &HashSet<String>,
        pre_running: Option<&[String]>,
        dry_run: bool,
    ) {
        let exclude_set: HashSet<&str> = exclude.iter().map(String::as_str).collect();
        let extra_set: HashSet<&str> = extra_freeze.iter().map(String::as_str).collect();
        let dynamic_safe = detect_dynamic_protected_pkgs(dry_run);
        let owned_running;
        let running: &[String] = match pre_running {
            Some(list) => list,
            None => {
                owned_running = Self::discover_running_third_party_pkgs(dry_run);
                &owned_running
            }
        };
        let running_set: HashSet<&str> = running.iter().map(String::as_str).collect();
        let mut candidates: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for pkg in extra_freeze {
            if seen.insert(pkg.clone()) {
                candidates.push(pkg.clone());
            }
        }
        for pkg in running {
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
            if !running_set.contains(pkg.as_str()) && !Self::is_installed(&pkg, dry_run) {
                continue;
            }
            batch.push(pkg);
        }

        if batch.is_empty() {
            return;
        }

        // Single batched `pm suspend --user 0 pkg1 pkg2 ...` BEFORE force-stop so rejected ROMs
        // never kill background apps unnecessarily.
        let mut suspend_args: Vec<&str> = Vec::with_capacity(batch.len() + 3);
        suspend_args.extend_from_slice(&["suspend", "--user", "0"]);
        for pkg in &batch {
            suspend_args.push(pkg.as_str());
        }

        let mut succeeded: Vec<String> = Vec::new();
        match run_cmd("pm", &suspend_args, dry_run) {
            Ok(out) => {
                if dry_run {
                    succeeded = batch;
                } else {
                    succeeded = parse_suspend_batch_output(&out, &batch, true);
                }
            }
            Err(_) => {
                for pkg in batch {
                    if let Ok(out) = run_cmd("pm", &["suspend", "--user", "0", &pkg], dry_run) {
                        if dry_run || is_suspend_state_ok(&out, &pkg, true) {
                            succeeded.push(pkg);
                        }
                    }
                }
            }
        }

        let frozen_now = succeeded.len();
        for pkg in &succeeded {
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
            self.frozen_pkgs.insert(pkg.clone());
        }
        if frozen_now > 0 {
            merge_add_many_state_file(&self.frozen_pkgs, dry_run);
            println!(
                "[freeze:auto] Auto-suspended {} running background app(s) (batched)",
                frozen_now
            );
        }
    }

    pub fn unfreeze_all(&mut self, dry_run: bool) {
        if self.frozen_pkgs.is_empty() {
            return;
        }
        let list: Vec<String> = self.frozen_pkgs.iter().cloned().collect();
        let mut args: Vec<&str> = Vec::with_capacity(list.len() + 3);
        args.extend_from_slice(&["unsuspend", "--user", "0"]);
        for pkg in &list {
            args.push(pkg.as_str());
        }
        let succeeded: Vec<String> = match run_cmd("pm", &args, dry_run) {
            Ok(out) => {
                if dry_run {
                    list.clone()
                } else {
                    parse_suspend_batch_output(&out, &list, false)
                }
            }
            Err(_) => {
                let mut ok_list = Vec::new();
                for pkg in &list {
                    if let Ok(out) = run_cmd("pm", &["unsuspend", "--user", "0", pkg], dry_run) {
                        if dry_run || is_suspend_state_ok(&out, pkg, false) {
                            ok_list.push(pkg.clone());
                        }
                    }
                }
                ok_list
            }
        };
        for pkg in &succeeded {
            rollback_appops(pkg, dry_run);
            self.frozen_pkgs.remove(pkg);
        }
        if !succeeded.is_empty() {
            merge_remove_many_state_file(&succeeded, dry_run);
            println!(
                "[freeze] Unsuspended {}/{} app(s) (batched)",
                succeeded.len(),
                list.len()
            );
        }
        if succeeded.len() < list.len() {
            println!(
                "[warn] {} app(s) could not be unsuspended and remain tracked for retry",
                list.len() - succeeded.len()
            );
        }
    }

    pub fn recover_leftover_frozen(&mut self, dry_run: bool) {
        let before = self.frozen_pkgs.len();
        self.frozen_pkgs.extend(read_state_file());
        let count = self.frozen_pkgs.len();
        if count == 0 {
            return;
        }
        self.unfreeze_all(dry_run);
        let recovered = count.saturating_sub(self.frozen_pkgs.len());
        if recovered > 0 || before > 0 {
            println!(
                "[freeze] Recovered and unsuspended {}/{} app(s)",
                recovered, count
            );
        }
    }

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

/// Dynamically resolves the user's active IME keyboard, Home launcher, and enabled
/// Accessibility Services so they are never frozen during auto-freeze.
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
    if let Ok(a11y) = run_cmd(
        "settings",
        &["get", "secure", "enabled_accessibility_services"],
        false,
    ) {
        for entry in a11y.trim().split(':') {
            if let Some((pkg, _)) = entry.trim().split_once('/') {
                if !pkg.is_empty() && pkg.contains('.') {
                    safe.insert(pkg.to_string());
                }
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

/// Skips VPNs, keyboards, launchers, accessibility, wearables, alarms, and audio DSP apps.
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
        "wearable",
        "alarm",
        "deskclock",
    ]
    .iter()
    .any(|kw| lc.contains(kw))
}

/// Restores `RUN_ANY_IN_BACKGROUND` to `default` (not `allow`) so user-configured battery
/// restrictions in Android Settings are never overridden.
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
            "default",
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

#[cfg(unix)]
extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}

#[cfg(unix)]
const LOCK_EX: i32 = 2;
#[cfg(unix)]
const LOCK_UN: i32 = 8;

/// Serializes read-modify-write access to `frozen_state.txt` across CLI & daemon processes.
fn with_state_lock<F: FnOnce()>(f: F) {
    if let Some(parent) = Path::new(STATE_LOCK_FILE).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(STATE_LOCK_FILE)
        .ok();
    #[cfg(unix)]
    if let Some(ref file) = lock_file {
        use std::os::unix::io::AsRawFd;
        unsafe {
            let _ = flock(file.as_raw_fd(), LOCK_EX);
        }
    }
    f();
    #[cfg(unix)]
    if let Some(ref file) = lock_file {
        use std::os::unix::io::AsRawFd;
        unsafe {
            let _ = flock(file.as_raw_fd(), LOCK_UN);
        }
    }
}

fn merge_add_state_file(pkg: &str, dry_run: bool) {
    if dry_run {
        return;
    }
    with_state_lock(|| {
        let mut set = read_state_file();
        set.insert(pkg.to_string());
        write_state_file(&set, false);
    });
}

fn merge_add_many_state_file(pkgs: &HashSet<String>, dry_run: bool) {
    if dry_run {
        return;
    }
    with_state_lock(|| {
        let mut set = read_state_file();
        set.extend(pkgs.iter().cloned());
        write_state_file(&set, false);
    });
}

fn merge_remove_state_file(pkg: &str, dry_run: bool) {
    if dry_run {
        return;
    }
    with_state_lock(|| {
        let mut set = read_state_file();
        set.remove(pkg);
        write_state_file(&set, false);
    });
}

fn merge_remove_many_state_file(pkgs: &[String], dry_run: bool) {
    if dry_run {
        return;
    }
    with_state_lock(|| {
        let mut set = read_state_file();
        for pkg in pkgs {
            set.remove(pkg);
        }
        write_state_file(&set, false);
    });
}

fn has_suspend_error_text(lc: &str) -> bool {
    lc.contains("could not")
        || lc.contains("failed")
        || lc.contains("error")
        || lc.contains("exception")
}

/// Parses `pm suspend` / `pm unsuspend` output for a single package.
fn is_suspend_state_ok(out: &str, pkg: &str, expected_suspended: bool) -> bool {
    let lc = out.to_lowercase();
    if has_suspend_error_text(&lc) {
        return false;
    }
    let want_str = if expected_suspended { "true" } else { "false" };
    let mut saw_state_line = false;
    for line in lc.lines() {
        if line.contains("new suspended state:") {
            saw_state_line = true;
            if line.contains(&pkg.to_lowercase()) && line.ends_with(want_str) {
                return true;
            }
        }
    }
    !saw_state_line
}

/// Parses batched `pm suspend` / `pm unsuspend` output and returns only packages whose
/// reported state actually transitioned to `expected_suspended`.
fn parse_suspend_batch_output(
    out: &str,
    requested: &[String],
    expected_suspended: bool,
) -> Vec<String> {
    let lc = out.to_lowercase();
    let want_str = if expected_suspended { "true" } else { "false" };
    let mut confirmed: HashSet<String> = HashSet::new();
    let mut saw_any_state_line = false;

    for line in out.lines() {
        let line_lc = line.trim().to_lowercase();
        if let Some(rest) = line_lc.strip_prefix("package ") {
            if let Some((pkg_part, state_part)) = rest.split_once(" new suspended state:") {
                saw_any_state_line = true;
                let pkg_name = pkg_part.trim();
                let state = state_part.trim();
                if state == want_str {
                    confirmed.insert(pkg_name.to_string());
                }
            }
        }
    }

    if saw_any_state_line {
        requested
            .iter()
            .filter(|p| confirmed.contains(&p.to_lowercase()))
            .cloned()
            .collect()
    } else if has_suspend_error_text(&lc) {
        Vec::new()
    } else {
        requested.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_batch_suspend_output() {
        let out = "Package com.example.a new suspended state: true
                   Package com.example.b new suspended state: false
                   Package com.example.c new suspended state: true
";
        let req = vec![
            "com.example.a".to_string(),
            "com.example.b".to_string(),
            "com.example.c".to_string(),
        ];
        assert_eq!(
            parse_suspend_batch_output(out, &req, true),
            vec!["com.example.a".to_string(), "com.example.c".to_string()]
        );
    }

    #[test]
    fn parses_batch_unsuspend_output() {
        let out = "Package com.example.a new suspended state: false
";
        let req = vec!["com.example.a".to_string(), "com.example.b".to_string()];
        assert_eq!(
            parse_suspend_batch_output(out, &req, false),
            vec!["com.example.a".to_string()]
        );
    }
}
