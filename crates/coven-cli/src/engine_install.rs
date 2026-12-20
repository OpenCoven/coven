//! Engine download/verify/install. The release ships COMPRESSED ARCHIVES
//! (.tar.gz on unix, .zip on windows), each containing a single `coven-code`
//! binary at the root. Flow: download archive (curl) -> verify archive
//! sha256 (sha2 crate) -> extract inner binary (tar) -> atomically install.
//! Shelling out to curl+tar avoids adding archive/http Rust crates and
//! matches the official install.sh. The pinned checksum is of the ARCHIVE.

use crate::engine::ProbeTiming;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

#[derive(Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed,
    AlreadyPresent,
}

pub fn artifact_name(os: &str, arch: &str) -> String {
    match os {
        "windows" => format!("coven-code-windows-{arch}.zip"),
        _ => format!("coven-code-{os}-{arch}.tar.gz"),
    }
}

pub fn inner_binary_name(os: &str) -> &'static str {
    if os == "windows" {
        "coven-code.exe"
    } else {
        "coven-code"
    }
}

pub fn release_url(version: &str, artifact: &str) -> String {
    format!("https://github.com/OpenCoven/coven-code/releases/download/v{version}/{artifact}")
}

pub fn current_platform() -> Result<(&'static str, &'static str)> {
    let os = match std::env::consts::OS {
        "macos" => "macos",
        "linux" => "linux",
        "windows" => "windows",
        other => bail!("unsupported platform for managed engine install: {other}"),
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => bail!("unsupported architecture: {other}"),
    };
    Ok((os, arch))
}

/// Download, verify, extract, and activate the engine. Returns the installed
/// binary path and whether it was freshly installed or already present.
/// `expected_sha256` is the sha256 of the ARCHIVE and is required: archives
/// are never extracted or activated without a caller-provided or built-in
/// pin (see `engine::pinned_sha256` and the `--sha256` install flag).
pub fn install(
    version: &str,
    expected_sha256: &str,
    force: bool,
    allow_downgrade: bool,
) -> Result<(PathBuf, InstallOutcome)> {
    let version = crate::engine_update::normalize_version(version)?;
    if !is_sha256_hex(expected_sha256) {
        bail!("invalid sha256 pin: expected 64 hexadecimal characters");
    }
    install_with(version, force, allow_downgrade, || {
        Ok(expected_sha256.to_owned())
    })
}

/// [`install`] with the archive checksum resolved only when a download is
/// needed. Re-selecting a version directory that already holds a candidate
/// reporting that version needs no checksum source, so a release without a
/// manifest can still be rolled back to once it was installed.
pub(crate) fn install_with(
    version: &str,
    force: bool,
    allow_downgrade: bool,
    expected_sha256: impl FnOnce() -> Result<String>,
) -> Result<(PathBuf, InstallOutcome)> {
    let version = crate::engine_update::normalize_version(version)?;
    let home = dirs_next::home_dir().context("cannot determine home directory")?;
    let engine_root = crate::paths::managed_engine_root(&home);
    std::fs::create_dir_all(&engine_root)?;
    // Serialize installers across versions: both activation and replacement
    // belong to one transaction. OS locks release automatically on process exit.
    let lock_path = engine_root.join("install.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("could not open {}", lock_path.display()))?;
    if let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
        // Only contention means another installer; report anything else
        // (for example a filesystem without lock support) as itself.
        if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
            bail!("another engine install is running; retry after it completes");
        }
        return Err(error).with_context(|| format!("could not lock {}", lock_path.display()));
    }
    // Recheck under the writer lock: another updater may have activated a
    // newer engine while this caller was fetching release metadata.
    if !allow_downgrade {
        if let Some(selected) = crate::engine::resolve() {
            if let Ok(actual) = crate::engine::engine_version(&selected.path) {
                let target = crate::engine::parse_version_output(version)
                    .context("invalid target engine version")?;
                if actual > target {
                    bail!("refusing to downgrade the currently selected engine to {version}; use an explicit --version if intended");
                }
            }
        }
    }
    let dest_dir = engine_root.join(version);
    let dest = dest_dir.join(crate::engine::ENGINE_BIN_NAME);
    if !force && verify_candidate(&dest, version, None).is_ok() {
        activate(&engine_root, version)?;
        return Ok((dest, InstallOutcome::AlreadyPresent));
    }
    let (os, arch) = current_platform()?;
    let artifact = artifact_name(os, arch);
    let url = release_url(version, &artifact);
    let expected_sha256 = expected_sha256()?;
    if !is_sha256_hex(&expected_sha256) {
        bail!("invalid sha256 pin for {artifact}: expected 64 hexadecimal characters");
    }

    // Private, unique staging on the destination filesystem. Failure leaves
    // the previous engine and current pointer untouched; TempDir cleans up.
    let scratch = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(&engine_root)?;
    let archive = scratch.path().join(&artifact);
    // Downloads are silent so scripted callers keep clean output; name the
    // multi-megabyte transfer on stderr so an interactive wait is explained.
    eprintln!("Downloading Coven Code {version} ({artifact})...");
    let started = Instant::now();
    crate::engine_update::download(&url, &archive, 512 * 1024 * 1024)?;
    let downloaded = Instant::now();

    // 2. Verify the ARCHIVE checksum BEFORE extraction (fail closed).
    let bytes = std::fs::read(&archive)
        .with_context(|| format!("reading downloaded archive {}", archive.display()))?;
    let digest = hex_digest(&bytes);
    if !digest.eq_ignore_ascii_case(&expected_sha256) {
        bail!(
            "checksum mismatch for {artifact}: expected {expected_sha256}, got {digest}. Refusing to install."
        );
    }

    let verified = Instant::now();

    // Extract only the expected root member, never unrelated archive paths.
    let stage_dir = scratch.path().join("extracted");
    std::fs::create_dir(&stage_dir)?;
    let untar = Command::new("tar")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(&stage_dir)
        .arg("--")
        .arg(inner_binary_name(os))
        .status()
        .context("failed to run tar (required to unpack the engine archive)")?;
    if !untar.success() {
        bail!("failed to extract {artifact}");
    }
    let extracted = stage_dir.join(inner_binary_name(os));
    if !std::fs::symlink_metadata(&extracted)?.file_type().is_file() {
        bail!(
            "archive {artifact} did not contain the expected binary {}",
            inner_binary_name(os)
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&extracted, std::fs::Permissions::from_mode(0o755))?;
    }
    let extracted_at = Instant::now();
    let mut timing = (std::env::var("COVEN_ENGINE_INSTALL_TIMINGS").as_deref() == Ok("1"))
        .then(ProbeTiming::default);
    let result = publish_candidate(&engine_root, &extracted, version, timing.as_mut());

    // Report after cleanup, outside the deadline. Probe milestones are offsets
    // from its start. An unobserved milestone is null, never zero.
    if let Some(probe) = timing {
        if let Some((start, elapsed)) = probe.interval {
            use std::io::Write;
            let offset = |at: Option<Instant>| at.map(|t| (t - start).as_micros());
            let values = serde_json::json!({
                "download_us": (downloaded - started).as_micros(),
                "checksum_us": (verified - downloaded).as_micros(),
                "extract_us": (extracted_at - verified).as_micros(),
                "spawn_us": offset(probe.spawned),
                "first_byte_us": offset(probe.first_byte),
                "stdout_eof_us": offset(probe.stdout_eof),
                "exit_us": offset(probe.exited),
                "probe_us": elapsed.as_micros(),
            });
            let _ = writeln!(
                std::io::stderr().lock(),
                "Coven engine install timings {values}"
            );
        }
    }
    result
}

fn publish_candidate(
    engine_root: &Path,
    extracted: &Path,
    version: &str,
    timing: Option<&mut ProbeTiming>,
) -> Result<(PathBuf, InstallOutcome)> {
    verify_candidate(extracted, version, timing)
        .context("downloaded engine failed validation; previous engine remains selected")?;
    let dest_dir = engine_root.join(version);
    let dest = dest_dir.join(crate::engine::ENGINE_BIN_NAME);
    std::fs::create_dir_all(&dest_dir)?;
    std::fs::rename(extracted, &dest)
        .context("could not replace engine; close sessions using this version and retry")?;

    // Publish only after the candidate is verified and in its version directory.
    activate(engine_root, version)?;
    Ok((dest, InstallOutcome::Installed))
}

fn verify_candidate(
    binary: &Path,
    version: &str,
    mut timing: Option<&mut ProbeTiming>,
) -> Result<()> {
    if !std::fs::symlink_metadata(binary)?.file_type().is_file()
        || !crate::install_conflict::is_runnable(binary)
    {
        bail!("engine candidate is not a regular executable");
    }
    let start = Instant::now();
    let result = crate::engine::probe_stdout_diagnostic(
        binary,
        &["--version"],
        start + crate::engine::PROBE_TIMEOUT,
        16 * 1024,
        timing.as_deref_mut(),
    );
    if let Some(t) = timing {
        t.interval = Some((start, start.elapsed()));
    }
    let (status, stdout) =
        result.map_err(|phase| anyhow::anyhow!("engine version probe {phase}"))?;
    if !status.success() {
        bail!("engine version probe exited nonzero");
    }
    let text = std::str::from_utf8(&stdout).context("engine version response is not UTF-8")?;
    let token = text
        .split_whitespace()
        .last()
        .context("missing engine version")?;
    // A suffixed token (0.9.0-rc1, 0.9.0.1) is not the stable release asked for.
    let reported = crate::engine_update::normalize_version(token)
        .with_context(|| format!("engine version mismatch: expected {version}, got {token}"))?;
    let actual = crate::engine::parse_version_output(reported).context("invalid engine version")?;
    if reported != version || !crate::engine::version_meets_minimum(actual) {
        bail!("engine version mismatch: expected {version}, got {reported}");
    }
    Ok(())
}

fn activate(engine_root: &Path, version: &str) -> Result<()> {
    use std::io::Write;
    // Tempfile persist replaces the text pointer atomically on Windows too.
    let mut pointer = tempfile::NamedTempFile::new_in(engine_root)?;
    pointer.write_all(version.as_bytes())?;
    pointer.as_file().sync_all()?;
    pointer
        .persist(engine_root.join("current"))
        .context("could not activate engine; previous selection is unchanged")?;
    Ok(())
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_version_output_without_exit_preserves_working_engine() {
        use crate::engine::{engine_version, resolve_from, ENGINE_BIN_NAME};

        let home = tempfile::tempdir().unwrap();
        let root = crate::paths::managed_engine_root(home.path());
        let old = root.join("0.9.3").join(ENGINE_BIN_NAME);
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        let candidate = root.join(ENGINE_BIN_NAME);
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/engine_install_probe.rs");
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        assert!(Command::new(rustc)
            .current_dir(home.path())
            .arg(source)
            .arg("-o")
            .arg(&candidate)
            .status()
            .unwrap()
            .success());
        std::fs::copy(&candidate, &old).unwrap();
        activate(&root, "0.9.3").unwrap();
        let selected = || resolve_from(None, None, Some(home.path())).unwrap().path;
        assert_eq!(engine_version(&selected()).unwrap(), (0, 9, 3));

        // The staged engine flushes the exact requested version but never exits.
        let marker = candidate.with_extension("stall");
        std::fs::write(&marker, "").unwrap();
        let mut timing = ProbeTiming::default();
        let error = publish_candidate(&root, &candidate, "1.2.3", Some(&mut timing)).unwrap_err();
        assert!(timing.spawned.is_some() && timing.first_byte.is_some());
        assert!(timing.stdout_eof.is_none() && timing.exited.is_none());
        assert_eq!(
            error.root_cause().to_string(),
            "engine version probe deadline expired"
        );
        assert!(!root.join("1.2.3").exists());
        assert_eq!(selected(), old);
        assert_eq!(engine_version(&selected()).unwrap(), (0, 9, 3));

        std::fs::remove_file(marker).unwrap();
        let (new, _) = publish_candidate(&root, &candidate, "1.2.3", None).unwrap();
        assert_eq!(selected(), new);
        assert_eq!(engine_version(&selected()).unwrap(), (1, 2, 3));
    }

    #[cfg(unix)]
    #[test]
    fn candidate_probe_reports_only_the_failure_phase() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let candidate = dir.path().join("private-candidate");
        activate(dir.path(), "0.9.3").unwrap();
        let pointer = dir.path().join("current");
        for (script, expected) in [
            ("#!/missing-private-interpreter\n", "launch failed"),
            ("#!/bin/sh\nexec sleep 30\n", "deadline expired"),
            (
                "#!/bin/sh\nprintf '%17000s' private-output\n",
                "output limit exceeded",
            ),
            ("#!/bin/sh\necho private-output; exit 9\n", "exited nonzero"),
        ] {
            std::fs::write(&candidate, script).unwrap();
            std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o700)).unwrap();
            let error = publish_candidate(dir.path(), &candidate, "1.2.3", None).unwrap_err();
            assert_eq!(std::fs::read_to_string(&pointer).unwrap(), "0.9.3");
            assert!(!dir.path().join("1.2.3").exists());
            assert_eq!(format!("{error:#}"), format!("downloaded engine failed validation; previous engine remains selected: engine version probe {expected}"));
        }
        std::fs::write(&candidate, "#!/bin/sh\necho coven-code 1.2.3\n").unwrap();
        publish_candidate(dir.path(), &candidate, "1.2.3", None).unwrap();
        assert_eq!(std::fs::read_to_string(pointer).unwrap(), "1.2.3");
    }

    #[test]
    fn artifact_name_is_a_platform_archive() {
        assert_eq!(
            artifact_name("macos", "aarch64"),
            "coven-code-macos-aarch64.tar.gz"
        );
        assert_eq!(
            artifact_name("linux", "x86_64"),
            "coven-code-linux-x86_64.tar.gz"
        );
        assert_eq!(
            artifact_name("windows", "x86_64"),
            "coven-code-windows-x86_64.zip"
        );
    }

    #[test]
    fn inner_binary_name_matches_platform() {
        assert_eq!(inner_binary_name("linux"), "coven-code");
        assert_eq!(inner_binary_name("windows"), "coven-code.exe");
    }

    #[test]
    fn release_url_targets_the_engine_repo() {
        assert_eq!(
            release_url("0.6.1", "coven-code-macos-aarch64.tar.gz"),
            "https://github.com/OpenCoven/coven-code/releases/download/v0.6.1/coven-code-macos-aarch64.tar.gz"
        );
    }

    #[test]
    fn sha256_pin_validation_requires_full_hex_digest() {
        assert!(is_sha256_hex(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_sha256_hex("abc"));
        assert!(!is_sha256_hex(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg"
        ));
    }
}
