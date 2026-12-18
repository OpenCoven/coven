//! Managed engine (coven-code) resolution and version gating.
//!
//! LICENSE BOUNDARY: the engine is GPL-3.0; coven is MIT. The engine is
//! always a separate process launched by path — never a Cargo dependency.
//! Do not add any claurst-* crate to this workspace.

use anyhow::{anyhow, bail, Context, Result};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, serde::Deserialize)]
struct EngineLock {
    version: String,
    // Present so a lock file missing its contract key fails to parse; only
    // the lock-validation test reads the value today.
    #[allow(dead_code)]
    contract: u32,
    sha256: std::collections::HashMap<String, String>,
}

fn engine_lock() -> &'static EngineLock {
    use std::sync::OnceLock;
    static LOCK: OnceLock<EngineLock> = OnceLock::new();
    LOCK.get_or_init(|| {
        toml::from_str(include_str!("../engine.lock"))
            .expect("crates/coven-cli/engine.lock must be valid TOML (regenerate via scripts/pin-engine.sh)")
    })
}

/// The exact engine version this coven build pins.
pub fn pinned_version() -> &'static str {
    &engine_lock().version
}

/// The pinned SHA-256 for a release artifact (archive) filename, if present.
pub fn pinned_sha256(artifact: &str) -> Option<&'static str> {
    engine_lock().sha256.get(artifact).map(String::as_str)
}

#[cfg(windows)]
pub const ENGINE_BIN_NAME: &str = "coven-code.exe";
#[cfg(not(windows))]
pub const ENGINE_BIN_NAME: &str = "coven-code";

/// The built-in harness id for the engine. Platform-invariant (unlike
/// `ENGINE_BIN_NAME`, which is `coven-code.exe` on Windows) — availability,
/// spawn, and the harness spec must all agree on this exact id.
pub const ENGINE_HARNESS_ID: &str = "coven-code";

/// Oldest engine this build can drive. Moves INDEPENDENTLY of the pinned
/// version in engine.lock (minimum-supported vs. currently-pinned release);
/// their present equality is coincidental.
pub const MIN_ENGINE_VERSION: (u64, u64, u64) = (0, 6, 1);

#[derive(Debug)]
pub enum EngineSource {
    EnvOverride, // COVEN_ENGINE_BIN
    Managed,     // ~/.coven/engine/<current>/
    PathLookup,  // coven-code on PATH
    LegacyHome,  // ~/.coven-code/bin/ (pre-unification installs)
}

#[derive(Debug)]
pub struct ResolvedEngine {
    pub path: PathBuf,
    pub source: EngineSource,
}

pub fn resolve() -> Option<ResolvedEngine> {
    let env_override = std::env::var_os("COVEN_ENGINE_BIN");
    let path_var = std::env::var_os("PATH");
    let home = dirs_next::home_dir();
    resolve_from(
        env_override.as_deref(),
        path_var.as_deref(),
        home.as_deref(),
    )
}

pub fn resolve_from(
    env_override: Option<&OsStr>,
    path_var: Option<&OsStr>,
    home: Option<&Path>,
) -> Option<ResolvedEngine> {
    // 1. COVEN_ENGINE_BIN explicit override
    if let Some(override_path) = env_override {
        let p = PathBuf::from(override_path);
        if crate::install_conflict::is_runnable(&p) {
            return Some(ResolvedEngine {
                path: p,
                source: EngineSource::EnvOverride,
            });
        }
        // Set but not executable: fall through to next source
    }

    // 2. Managed ~/.coven/engine/<current>/ENGINE_BIN_NAME
    if let Some(home) = home {
        let engine_root = crate::paths::managed_engine_root(home);
        let current_file = engine_root.join("current");
        if let Ok(version) = std::fs::read_to_string(&current_file) {
            let version = version.trim();
            if !version.is_empty() {
                let candidate = engine_root.join(version).join(ENGINE_BIN_NAME);
                if crate::install_conflict::is_runnable(&candidate) {
                    return Some(ResolvedEngine {
                        path: candidate,
                        source: EngineSource::Managed,
                    });
                }
            }
        }
    }

    // 3. PATH lookup (honor Windows multi-name)
    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            if !path_entry_is_trusted(&dir) {
                continue;
            }
            for name in engine_bin_names() {
                let candidate = dir.join(name);
                if crate::install_conflict::is_runnable(&candidate) {
                    return Some(ResolvedEngine {
                        path: candidate,
                        source: EngineSource::PathLookup,
                    });
                }
            }
        }
    }

    // 4. Legacy ~/.coven-code/bin/ (pre-unification installs)
    if let Some(home) = home {
        let bin_dir = home.join(".coven-code").join("bin");
        for name in engine_bin_names() {
            let candidate = bin_dir.join(name);
            if crate::install_conflict::is_runnable(&candidate) {
                return Some(ResolvedEngine {
                    path: candidate,
                    source: EngineSource::LegacyHome,
                });
            }
        }
    }

    None
}

/// Resolve or produce the single actionable "engine missing" error.
pub fn require() -> Result<ResolvedEngine> {
    resolve().ok_or_else(|| {
        anyhow!(
            "The Coven engine is not installed.\n\n  Run: coven engine install\n\n\
             (or set COVEN_ENGINE_BIN to an existing coven-code binary)"
        )
    })
}

// Cold native process loading occurs before Rust can start its clock. Reserve
// headroom for that work and rendering within Cave's six-second command limit.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

pub fn engine_version(binary: &Path) -> Result<(u64, u64, u64)> {
    engine_version_until(binary, Instant::now() + PROBE_TIMEOUT)
}

pub(crate) fn engine_version_until(binary: &Path, deadline: Instant) -> Result<(u64, u64, u64)> {
    let (status, stdout) = probe_stdout(binary, &["--version"], deadline, 16 * 1024)
        .ok_or_else(|| anyhow!("engine version probe unavailable"))?;
    if !status.success() {
        bail!("engine version probe exited nonzero");
    }
    let text = std::str::from_utf8(&stdout).context("engine version response is not UTF-8")?;
    parse_version_output(text)
        .ok_or_else(|| anyhow!("engine version response is not a supported version"))
}

// Reserve cleanup time even when earlier Doctor checks consumed the budget
// before an engine command could start.
fn probe_deadline(total_deadline: Instant, now: impl FnOnce() -> Instant) -> Option<Instant> {
    const CLEANUP_BUDGET: Duration = Duration::from_millis(500);
    let deadline = total_deadline.checked_sub(CLEANUP_BUDGET)?;
    (now() < deadline).then_some(deadline)
}

/// Observe only an owned local engine process, including stdout EOF and cleanup.
/// The caller supplies an absolute deadline so sequential probes share a budget.
pub(crate) fn probe_stdout(
    binary: &Path,
    args: &[&str],
    total_deadline: Instant,
    output_limit: usize,
) -> Option<(std::process::ExitStatus, Vec<u8>)> {
    probe_stdout_diagnostic(binary, args, total_deadline, output_limit, None).ok()
}

/// Monotonic observations only. The reader runs independently and may still
/// be waiting for EOF when the parent has to terminate the process tree.
#[derive(Default)]
pub(crate) struct ProbeTiming {
    pub interval: Option<(Instant, Duration)>,
    pub spawned: Option<Instant>,
    pub first_byte: Option<Instant>,
    pub stdout_eof: Option<Instant>,
    pub exited: Option<Instant>,
}

// Only static failure phases may cross the installer boundary. In particular,
// do not propagate OS errors with paths or any child output.
pub(crate) fn probe_stdout_diagnostic(
    binary: &Path,
    args: &[&str],
    total_deadline: Instant,
    output_limit: usize,
    mut timing: Option<&mut ProbeTiming>,
) -> Result<(std::process::ExitStatus, Vec<u8>), &'static str> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant};

    let probe_deadline = probe_deadline(total_deadline, Instant::now).ok_or("deadline expired")?;

    let mut command = Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, mut process_tree) =
        crate::pty_runner::spawn_strict_child_process_tree(&mut command)
            .map_err(|_| "launch failed")?;
    let first_byte = timing.as_deref_mut().map(|t| {
        t.spawned = Some(Instant::now());
        std::sync::Arc::new(std::sync::OnceLock::new())
    });
    let terminate_and_reap = |process_tree: &mut crate::pty_runner::StrictChildProcessTree,
                              child: &mut std::process::Child| {
        process_tree.terminate(child);
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => {}
            }
            let remaining = total_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10).min(remaining));
        }
    };

    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            terminate_and_reap(&mut process_tree, &mut child);
            return Err("stdout unavailable");
        }
    };
    let (sender, receiver) = mpsc::channel::<std::io::Result<Vec<u8>>>();
    let reader_start = first_byte.clone();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = (|| {
            let mut stream = stdout.take((output_limit + 1) as u64);
            if let Some(first_byte) = reader_start {
                // Count this byte against the same cap, even on overflow.
                if (&mut stream).take(1).read_to_end(&mut bytes)? == 0 {
                    return Ok(bytes);
                }
                let _ = first_byte.set(Instant::now());
            }
            stream.read_to_end(&mut bytes)?;
            Ok(bytes)
        })();
        let _ = sender.send(result);
    });

    let mut status = None;
    let mut output = None;
    loop {
        let waiting_for_output = output.is_none();
        if waiting_for_output {
            // The reader wakes us as soon as stdout is complete. Still check
            // the direct child regularly if a descendant inherits the pipe.
            let remaining = probe_deadline.saturating_duration_since(Instant::now());
            let received = receiver.recv_timeout(remaining.min(Duration::from_millis(10)));
            // Snapshot the reader before any timeout cleanup can close the pipe.
            if let (Some(t), Some(first_byte)) = (timing.as_deref_mut(), &first_byte) {
                t.first_byte = first_byte.get().copied();
            }
            match received {
                Ok(Ok(bytes)) if bytes.len() <= output_limit => {
                    if let Some(t) = timing.as_deref_mut() {
                        t.stdout_eof = Some(Instant::now());
                    }
                    output = Some(bytes);
                }
                Ok(Ok(_)) => {
                    terminate_and_reap(&mut process_tree, &mut child);
                    return Err("output limit exceeded");
                }
                Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => {
                    terminate_and_reap(&mut process_tree, &mut child);
                    return Err("read failed");
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }

        if status.is_none() {
            match child.try_wait() {
                Ok(Some(exit_status)) => {
                    if let Some(t) = timing.as_deref_mut() {
                        t.exited = Some(Instant::now());
                    }
                    status = Some(exit_status);
                    // The direct engine has exited. Terminate anything it left
                    // behind before waiting for pipe EOF; a descendant that
                    // inherited stdout must not extend Doctor's deadline.
                    terminate_and_reap(&mut process_tree, &mut child);
                }
                Ok(None) => {}
                Err(_) => {
                    terminate_and_reap(&mut process_tree, &mut child);
                    return Err("process status unavailable");
                }
            }
        }

        if let Some(exit_status) = status {
            if let Some(bytes) = output.take() {
                return Ok((exit_status, bytes));
            }
        }

        if Instant::now() >= probe_deadline {
            terminate_and_reap(&mut process_tree, &mut child);
            return Err("deadline expired");
        }
        // Allow one short retry when EOF narrowly precedes exit. A child
        // that closes stdout early stays on the normal polling interval.
        if output.is_some() {
            let remaining = probe_deadline.saturating_duration_since(Instant::now());
            let interval = if waiting_for_output { 1 } else { 10 };
            std::thread::sleep(remaining.min(Duration::from_millis(interval)));
        }
    }
}

pub fn parse_version_output(text: &str) -> Option<(u64, u64, u64)> {
    // Take the last whitespace-separated token, strip a leading 'v',
    // split on '.' into 3 parts, parse patch up to the first non-digit.
    // e.g. "coven-code 0.6.1\n" -> Some((0, 6, 1))
    //      "coven-code 0.6.1-rc1" -> Some((0, 6, 1))
    //      "garbage" -> None
    let token = text.split_whitespace().last()?;
    let token = token.strip_prefix('v').unwrap_or(token);
    let mut parts = token.splitn(3, '.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch_str = parts.next()?;
    // Parse patch up to the first non-digit character
    let digit_end = patch_str
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(patch_str.len());
    let patch = patch_str[..digit_end].parse::<u64>().ok()?;
    Some((major, minor, patch))
}

pub fn version_meets_minimum(v: (u64, u64, u64)) -> bool {
    v >= MIN_ENGINE_VERSION
}

/// Human-readable error when the resolved engine is older than the minimum.
/// Pure (no I/O) so it can be unit-tested; used by the delegation handshake.
pub fn engine_too_old_message(
    binary: &Path,
    actual: (u64, u64, u64),
    min: (u64, u64, u64),
) -> String {
    format!(
        "The Coven engine at {} is version {}.{}.{}, older than the minimum \
         {}.{}.{} this coven build requires.\n\n  Run: coven engine install",
        binary.display(),
        actual.0,
        actual.1,
        actual.2,
        min.0,
        min.1,
        min.2,
    )
}

/// Returns the list of candidate binary names to look up, in priority order.
/// On Windows: exe, cmd, bat shims. On non-Windows: just the bare name.
fn engine_bin_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["coven-code.exe", "coven-code.cmd", "coven-code.bat"]
    } else {
        &["coven-code"]
    }
}

/// Only absolute PATH entries take part in engine lookup. Empty, `.`, and other
/// relative entries resolve against the current working directory, so a
/// `coven-code` planted in any project checkout would otherwise win. On Windows
/// this also drops drive-relative (`C:bin`) and rooted-but-driveless (`\bin`)
/// entries, which `Path::is_absolute` rejects there.
fn path_entry_is_trusted(dir: &Path) -> bool {
    dir.is_absolute()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn touch_exec(path: &std::path::Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn missing_engine_distinguishes_launch_from_an_exhausted_budget() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.exe");
        let probe =
            |deadline| probe_stdout_diagnostic(&missing, &["--version"], deadline, 16 * 1024, None);
        assert_eq!(probe(Instant::now()).unwrap_err(), "deadline expired");
        assert_eq!(
            probe(Instant::now() + PROBE_TIMEOUT).unwrap_err(),
            "launch failed"
        );
        assert_eq!(
            engine_version(&missing).unwrap_err().to_string(),
            "engine version probe unavailable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bounded_probe_requires_both_stdout_and_the_direct_child_status() {
        let probe = |script: &str| {
            probe_stdout_diagnostic(
                Path::new("/bin/sh"),
                &["-c", script],
                Instant::now() + PROBE_TIMEOUT,
                4,
                Some(&mut ProbeTiming::default()),
            )
        };
        // EOF by itself is not success. The direct child can still fail.
        let (status, bytes) = probe("printf test; exec 1>&-; sleep 0.03; exit 7").unwrap();
        assert_eq!(bytes, b"test");
        assert_eq!(status.code(), Some(7));
        // A descendant holding the descriptor cannot keep the probe alive.
        let (status, bytes) = probe("printf done; sleep 30 & exit 0").unwrap();
        assert!(status.success());
        assert_eq!(bytes, b"done");
        assert_eq!(probe("printf extra").unwrap_err(), "output limit exceeded");
        assert_eq!(
            probe("exec 1>&-; sleep 30").unwrap_err(),
            "deadline expired"
        );
    }

    #[test]
    fn no_probe_starts_with_only_cleanup_time_remaining() {
        let start = Instant::now();
        let end = start + PROBE_TIMEOUT;
        let cutoff = start + Duration::from_millis(2500);
        assert_eq!(probe_deadline(end, || start), Some(cutoff));
        assert_eq!(
            probe_deadline(end, || cutoff - Duration::from_millis(1)),
            Some(cutoff)
        );
        assert_eq!(probe_deadline(end, || cutoff), None);
        assert_eq!(
            probe_deadline(end, || start + Duration::from_millis(2850)),
            None
        );
        assert_eq!(probe_deadline(end, || end), None);
    }

    #[test]
    fn managed_engine_wins_over_path_and_legacy() {
        let home = tempfile::tempdir().unwrap();
        let managed = home
            .path()
            .join(".coven/engine/0.6.1")
            .join(ENGINE_BIN_NAME);
        let legacy = home.path().join(".coven-code/bin").join(ENGINE_BIN_NAME);
        touch_exec(&managed);
        touch_exec(&legacy);
        fs::write(home.path().join(".coven/engine/current"), "0.6.1").unwrap();
        let r = resolve_from(None, None, Some(home.path())).unwrap();
        assert_eq!(r.path, managed);
        assert!(matches!(r.source, EngineSource::Managed));
    }

    #[test]
    fn env_override_beats_everything() {
        let home = tempfile::tempdir().unwrap();
        let custom = home.path().join("custom-engine");
        touch_exec(&custom);
        let r = resolve_from(Some(custom.as_os_str()), None, Some(home.path())).unwrap();
        assert!(matches!(r.source, EngineSource::EnvOverride));
        assert_eq!(r.path, custom);
    }

    #[test]
    fn falls_back_to_legacy_home_dir() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join(".coven-code/bin").join(ENGINE_BIN_NAME);
        touch_exec(&legacy);
        let r = resolve_from(None, None, Some(home.path())).unwrap();
        assert!(matches!(r.source, EngineSource::LegacyHome));
    }

    #[test]
    fn resolves_none_when_absent() {
        let home = tempfile::tempdir().unwrap();
        assert!(resolve_from(None, None, Some(home.path())).is_none());
    }

    #[test]
    fn parses_clap_version_line() {
        assert_eq!(parse_version_output("coven-code 0.6.1\n"), Some((0, 6, 1)));
        assert_eq!(parse_version_output("garbage"), None);
    }

    #[test]
    fn min_version_gate() {
        assert!(version_meets_minimum((0, 6, 1)));
        assert!(!version_meets_minimum((0, 5, 9)));
    }

    #[cfg(unix)]
    #[test]
    fn env_override_non_executable_falls_through() {
        let home = tempfile::tempdir().unwrap();
        let not_exec = home.path().join("not-exec");
        fs::write(&not_exec, b"").unwrap(); // written without the exec bit
        let legacy = home.path().join(".coven-code/bin").join(ENGINE_BIN_NAME);
        touch_exec(&legacy);
        let r = resolve_from(Some(not_exec.as_os_str()), None, Some(home.path())).unwrap();
        assert!(matches!(r.source, EngineSource::LegacyHome));
    }

    #[test]
    fn only_absolute_path_entries_are_trusted() {
        assert!(!path_entry_is_trusted(Path::new("")));
        assert!(!path_entry_is_trusted(Path::new(".")));
        assert!(!path_entry_is_trusted(Path::new("relative/bin")));
        assert!(!path_entry_is_trusted(Path::new("../bin")));
        if cfg!(windows) {
            assert!(path_entry_is_trusted(Path::new("C:\\tools")));
            assert!(path_entry_is_trusted(Path::new("\\\\server\\share\\bin")));
            assert!(
                !path_entry_is_trusted(Path::new("C:tools")),
                "drive-relative"
            );
            assert!(
                !path_entry_is_trusted(Path::new("\\tools")),
                "rooted without a drive"
            );
        } else {
            assert!(path_entry_is_trusted(Path::new("/usr/local/bin")));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_lookup_skips_relative_and_drive_relative_entries() {
        let home = tempfile::tempdir().unwrap();
        let sandbox = tempfile::tempdir().unwrap();
        let trusted = sandbox.path().join("trusted");
        let trusted_bin = trusted.join(ENGINE_BIN_NAME);
        touch_exec(&trusted_bin);
        let path = std::env::join_paths([
            PathBuf::from(""),
            PathBuf::from("."),
            PathBuf::from("relative\\bin"),
            PathBuf::from("C:relative\\bin"),
            trusted.clone(),
        ])
        .unwrap();
        let r = resolve_from(None, Some(&path), Some(home.path())).unwrap();
        assert!(matches!(r.source, EngineSource::PathLookup));
        assert_eq!(r.path, trusted_bin);
    }

    #[cfg(unix)]
    #[test]
    fn path_lookup_skips_empty_and_relative_entries() {
        use std::path::Component;
        let home = tempfile::tempdir().unwrap();
        let sandbox = tempfile::tempdir().unwrap();
        let sandbox = sandbox.path().canonicalize().unwrap();
        // Executables a cwd-relative PATH entry would find, plus one legitimate absolute dir.
        touch_exec(&sandbox.join("relative/bin").join(ENGINE_BIN_NAME));
        touch_exec(&sandbox.join(ENGINE_BIN_NAME));
        let trusted = sandbox.join("trusted");
        let trusted_bin = trusted.join(ENGINE_BIN_NAME);
        touch_exec(&trusted_bin);

        // Build a *relative* entry that reaches `sandbox/relative/bin` from the test cwd
        // (`..` up to the root, then back down), so it resolves only if cwd is consulted.
        // This avoids mutating the process-global cwd, which parallel tests share.
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let mut rel = PathBuf::new();
        for c in cwd.components() {
            if matches!(c, Component::Normal(_)) {
                rel.push("..");
            }
        }
        for c in sandbox.join("relative/bin").components() {
            if let Component::Normal(n) = c {
                rel.push(n);
            }
        }
        assert!(rel.is_relative());
        assert!(
            crate::install_conflict::is_runnable(&rel.join(ENGINE_BIN_NAME)),
            "precondition: {} must reach the planted engine via cwd",
            rel.display()
        );

        let path = std::env::join_paths([
            PathBuf::from(""),
            PathBuf::from("."),
            rel.clone(),
            trusted.clone(),
        ])
        .unwrap();
        let r = resolve_from(None, Some(&path), Some(home.path())).unwrap();
        assert!(matches!(r.source, EngineSource::PathLookup));
        assert_eq!(r.path, trusted_bin);

        let path = std::env::join_paths([PathBuf::from(""), PathBuf::from("."), rel]).unwrap();
        assert!(
            resolve_from(None, Some(&path), Some(home.path())).is_none(),
            "relative-only PATH must not resolve an engine"
        );
    }

    #[test]
    fn path_lookup_finds_windows_cmd_shim_name() {
        // The resolver's PathLookup must honor every platform bin-name, mirroring
        // the npm .cmd shim discovery the old main.rs helper covered.
        let names = engine_bin_names();
        if cfg!(windows) {
            assert!(names.contains(&"coven-code.cmd"));
        } else {
            assert_eq!(names, &["coven-code"]);
        }
    }

    #[test]
    fn pinned_version_is_semver_and_contract_is_current() {
        let v = pinned_version();
        let parts: Vec<&str> = v.split('.').collect();
        assert_eq!(parts.len(), 3, "pinned version must be X.Y.Z, got {v:?}");
        assert!(
            parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit())),
            "non-numeric component in {v:?}"
        );
        assert_eq!(engine_lock().contract, 1);
    }

    #[test]
    fn pinned_sha256_present_for_every_platform_artifact() {
        for artifact in [
            "coven-code-linux-x86_64.tar.gz",
            "coven-code-linux-aarch64.tar.gz",
            "coven-code-macos-x86_64.tar.gz",
            "coven-code-macos-aarch64.tar.gz",
            "coven-code-windows-x86_64.zip",
        ] {
            let sum =
                pinned_sha256(artifact).unwrap_or_else(|| panic!("missing pin for {artifact}"));
            assert_eq!(sum.len(), 64, "sha256 for {artifact} must be 64 hex chars");
            assert!(sum.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn pinned_sha256_unknown_artifact_is_none() {
        assert!(pinned_sha256("coven-code-plan9-risc.tar.gz").is_none());
    }

    #[test]
    fn engine_too_old_message_names_version_and_install_command() {
        let msg =
            engine_too_old_message(std::path::Path::new("/x/coven-code"), (0, 5, 9), (0, 6, 1));
        assert!(msg.contains("0.5.9"));
        assert!(msg.contains("0.6.1"));
        assert!(msg.contains("coven engine install"));
        assert!(msg.contains("/x/coven-code"));
    }

    #[test]
    fn whitespace_only_current_file_is_ignored() {
        let home = tempfile::tempdir().unwrap();
        // A managed binary exists, but `current` is blank → managed source must be skipped.
        let managed = home
            .path()
            .join(".coven/engine/0.6.1")
            .join(ENGINE_BIN_NAME);
        touch_exec(&managed);
        fs::write(home.path().join(".coven/engine/current"), "  \n").unwrap();
        let legacy = home.path().join(".coven-code/bin").join(ENGINE_BIN_NAME);
        touch_exec(&legacy);
        let r = resolve_from(None, None, Some(home.path())).unwrap();
        assert!(matches!(r.source, EngineSource::LegacyHome));
    }
}
