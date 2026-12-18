// Standalone test reader for the installed npm journey. Keep the same bounded
// file access and phase allowlist as the native daemon lifecycle tests.
mod daemon_startup_diagnostics;

fn main() {
    let Some(home) = std::env::args_os().nth(1) else {
        std::process::exit(1);
    };
    let report =
        daemon_startup_diagnostics::capture_startup_checkpoints(std::path::Path::new(&home));
    for line in report.lines() {
        if line.starts_with("startup_budget ") || line.starts_with("startup_checkpoint ") {
            println!("{line}");
        }
    }
}
