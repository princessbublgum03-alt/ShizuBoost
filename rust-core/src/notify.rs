use crate::shell::run_cmd;

/// Posts a native Android status notification via `cmd notification post` (UID 2000).
/// Requires no overlay or floating window permissions.
pub fn post_status(title: &str, body: &str, enabled: bool, dry_run: bool) {
    if !enabled {
        return;
    }
    let _ = run_cmd(
        "cmd",
        &[
            "notification",
            "post",
            "-S",
            "bigtext",
            "-t",
            title,
            "shizuboost_status",
            body,
        ],
        dry_run,
    );
}
