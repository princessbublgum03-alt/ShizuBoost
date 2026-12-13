use std::process::Command;

/// Runs an Android shell command and returns trimmed stdout on success.
pub fn run_cmd(program: &str, args: &[&str], dry_run: bool) -> Result<String, String> {
    if dry_run {
        println!("[dry-run] {} {}", program, args.join(" "));
        return Ok(String::new());
    }

    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("failed to spawn '{}': {}", program, e))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(format!(
            "'{} {}' exited with {}: {}",
            program,
            args.join(" "),
            output.status,
            detail
        ))
    }
}

/// Reads an Android system property via `getprop`.
pub fn getprop(key: &str) -> String {
    run_cmd("getprop", &[key], false).unwrap_or_default()
}

/// Sets a debug/user-accessible Android system property via `setprop`.
pub fn setprop(key: &str, value: &str, dry_run: bool) -> Result<(), String> {
    run_cmd("setprop", &[key, value], dry_run).map(|_| ())
}

/// Reads an Android `settings` value from namespace (`global`, `system`, `secure`).
pub fn settings_get(namespace: &str, key: &str) -> Option<String> {
    let val = run_cmd("settings", &["get", namespace, key], false).ok()?;
    if val.is_empty() || val == "null" {
        None
    } else {
        Some(val)
    }
}

/// Writes an Android `settings` value.
pub fn settings_put(namespace: &str, key: &str, value: &str, dry_run: bool) -> Result<(), String> {
    run_cmd("settings", &["put", namespace, key, value], dry_run).map(|_| ())
}

/// Deletes an Android `settings` key (restores `null` / system adaptive default).
pub fn settings_delete(namespace: &str, key: &str, dry_run: bool) -> Result<(), String> {
    run_cmd("settings", &["delete", namespace, key], dry_run).map(|_| ())
}

/// Returns current numeric UID (2000 = ADB/Shizuku shell, 0 = root).
pub fn current_uid() -> Option<u32> {
    run_cmd("id", &["-u"], false).ok()?.parse::<u32>().ok()
}
