//! Zero-TTL stat-validated cache for `--run-budget-capabilities` probes (#2310).
//!
//! Every cached entry is bound to the canonical path and full platform file
//! identity of the probed engine executable. Any stat mismatch, symlink,
//! parse error, or write error fails closed to a live probe without failing
//! the caller's turn.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

pub const CACHE_SCHEMA: &str = "coven.engine.capabilities_cache";
pub const CACHE_VERSION: u32 = 1;
pub const CACHE_DIR_NAME: &str = "cache";
pub const CACHE_FILE_NAME: &str = "engine-capabilities-v1.json";
pub const NO_CAPABILITY_CACHE_ENV: &str = "COVEN_NO_CAPABILITY_CACHE";

/// Platform file identity for a Unix regular file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnixFileIdentity {
    pub canonical_path: String,
    pub dev: u64,
    pub ino: u64,
    pub ctime: i64,
    pub ctime_nsec: i64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub size: u64,
}

/// Platform file identity for a Windows regular file via `GetFileInformationByHandle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsFileIdentity {
    pub canonical_path: String,
    pub volume_serial_number: u32,
    pub file_index_high: u32,
    pub file_index_low: u32,
    pub file_size_high: u32,
    pub file_size_low: u32,
    pub last_write_time_high: u32,
    pub last_write_time_low: u32,
    pub creation_time_high: u32,
    pub creation_time_low: u32,
}

/// Cross-platform zero-TTL stat validation key for the resolved engine binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "platform", rename_all = "snake_case")]
pub enum FileIdentity {
    Unix(UnixFileIdentity),
    Windows(WindowsFileIdentity),
}

/// Cached `--run-budget-capabilities` contract payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedCapabilities {
    pub engine_contract_version: u8,
    pub run_budget_version: u8,
    pub flag: String,
    pub minimum: u32,
    pub maximum: u32,
    pub default: u32,
    pub exhausted_outcome: String,
    pub one_shot_exhausted_exit_code: i32,
    pub stream_eof_exit_code: i32,
}

impl CachedCapabilities {
    /// Enforce the exact additive run-budget v1 contract before trusting either
    /// a freshly probed or cached payload.
    pub fn is_valid_v1(&self) -> bool {
        self.engine_contract_version == 1
            && self.run_budget_version == 1
            && self.flag == "--max-turns"
            && self.minimum == 1
            && self.maximum == u32::MAX
            && self.default > 0
            && self.exhausted_outcome == "turn_budget_exhausted"
            && self.one_shot_exhausted_exit_code == 1
            && self.stream_eof_exit_code == 0
    }
}

/// Versioned on-disk envelope persisted at `$COVEN_HOME/cache/engine-capabilities-v1.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityCacheRecord {
    pub schema: String,
    pub version: u32,
    pub identity: FileIdentity,
    pub capabilities: CachedCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
}

impl CapabilityCacheRecord {
    pub fn new(
        identity: FileIdentity,
        capabilities: CachedCapabilities,
        engine_version: Option<String>,
    ) -> Self {
        Self {
            schema: CACHE_SCHEMA.to_owned(),
            version: CACHE_VERSION,
            identity,
            capabilities,
            engine_version,
        }
    }

    pub fn matches_identity(&self, expected: &FileIdentity) -> bool {
        self.schema == CACHE_SCHEMA
            && self.version == CACHE_VERSION
            && self.identity == *expected
            && self.capabilities.is_valid_v1()
    }
}

/// Resolve the private cache file path beneath `coven_home`.
pub fn cache_file_path(coven_home: &Path) -> PathBuf {
    coven_home.join(CACHE_DIR_NAME).join(CACHE_FILE_NAME)
}

/// Return true when `COVEN_NO_CAPABILITY_CACHE` opts out of capability caching.
pub fn cache_disabled_by_env_value(value: Option<&OsStr>) -> bool {
    let Some(raw) = value.and_then(OsStr::to_str) else {
        return false;
    };
    let trimmed = raw.trim();
    trimmed == "1" || trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("yes")
}

/// Check the process environment for the diagnostic cache opt-out flag.
pub fn cache_disabled_by_env() -> bool {
    let raw = std::env::var_os(NO_CAPABILITY_CACHE_ENV);
    cache_disabled_by_env_value(raw.as_deref())
}

/// Capture the full zero-TTL stat identity of a canonicalized engine executable.
#[cfg(unix)]
pub fn capture_file_identity(canonical_path: &Path) -> Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;

    let path_str = canonical_path
        .to_str()
        .context("engine binary path is not UTF-8")?
        .to_owned();
    let meta = std::fs::symlink_metadata(canonical_path)
        .with_context(|| format!("stat engine binary {}", canonical_path.display()))?;
    ensure!(
        meta.is_file(),
        "engine binary {} is not a regular file",
        canonical_path.display()
    );
    Ok(FileIdentity::Unix(UnixFileIdentity {
        canonical_path: path_str,
        dev: meta.dev(),
        ino: meta.ino(),
        ctime: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        size: meta.size(),
    }))
}

/// Capture the full zero-TTL stat identity of a canonicalized engine executable
/// via `GetFileInformationByHandle` on Windows.
#[cfg(windows)]
pub fn capture_file_identity(canonical_path: &Path) -> Result<FileIdentity> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let path_str = canonical_path
        .to_str()
        .context("engine binary path is not UTF-8")?
        .to_owned();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(canonical_path)
        .with_context(|| format!("open engine binary {}", canonical_path.display()))?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` holds a live Windows file handle and `info` is a valid
    // mutable `BY_HANDLE_FILE_INFORMATION` structure for the duration of the call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("query file information for {}", canonical_path.display()));
    }
    ensure!(
        info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "engine binary {} is a reparse point",
        canonical_path.display()
    );
    ensure!(
        info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0,
        "engine binary {} is a directory",
        canonical_path.display()
    );
    Ok(FileIdentity::Windows(WindowsFileIdentity {
        canonical_path: path_str,
        volume_serial_number: info.dwVolumeSerialNumber,
        file_index_high: info.nFileIndexHigh,
        file_index_low: info.nFileIndexLow,
        file_size_high: info.nFileSizeHigh,
        file_size_low: info.nFileSizeLow,
        last_write_time_high: info.ftLastWriteTime.dwHighDateTime,
        last_write_time_low: info.ftLastWriteTime.dwLowDateTime,
        creation_time_high: info.ftCreationTime.dwHighDateTime,
        creation_time_low: info.ftCreationTime.dwLowDateTime,
    }))
}

#[cfg(not(any(unix, windows)))]
pub fn capture_file_identity(_canonical_path: &Path) -> Result<FileIdentity> {
    anyhow::bail!("engine capability cache stat identity is unsupported on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_v1_capabilities() -> CachedCapabilities {
        CachedCapabilities {
            engine_contract_version: 1,
            run_budget_version: 1,
            flag: "--max-turns".to_owned(),
            minimum: 1,
            maximum: u32::MAX,
            default: 10,
            exhausted_outcome: "turn_budget_exhausted".to_owned(),
            one_shot_exhausted_exit_code: 1,
            stream_eof_exit_code: 0,
        }
    }

    #[test]
    fn schema_round_trips_unix_and_windows_identities() -> Result<()> {
        let unix = FileIdentity::Unix(UnixFileIdentity {
            canonical_path: "/opt/coven/coven-code".to_owned(),
            dev: 7,
            ino: 42,
            ctime: 1_700_000_000,
            ctime_nsec: 123,
            mtime: 1_700_000_001,
            mtime_nsec: 456,
            size: 1024,
        });
        let windows = FileIdentity::Windows(WindowsFileIdentity {
            canonical_path: r"C:\coven\coven-code.exe".to_owned(),
            volume_serial_number: 11,
            file_index_high: 22,
            file_index_low: 33,
            file_size_high: 0,
            file_size_low: 4096,
            last_write_time_high: 44,
            last_write_time_low: 55,
            creation_time_high: 66,
            creation_time_low: 77,
        });

        for identity in [&unix, &windows] {
            let record = CapabilityCacheRecord::new(
                identity.clone(),
                sample_v1_capabilities(),
                Some("0.9.4".to_owned()),
            );
            let encoded = serde_json::to_string(&record)?;
            let decoded: CapabilityCacheRecord = serde_json::from_str(&encoded)?;
            assert_eq!(decoded, record);
            assert!(decoded.matches_identity(identity));
        }
        assert!(
            !CapabilityCacheRecord::new(unix.clone(), sample_v1_capabilities(), None)
                .matches_identity(&windows)
        );
        Ok(())
    }

    #[test]
    fn env_opt_out_recognizes_truthy_values_only() {
        for truthy in ["1", "true", "TRUE", " yes "] {
            assert!(cache_disabled_by_env_value(Some(OsStr::new(truthy))));
        }
        for falsy in ["", "0", "false", "no", "off"] {
            assert!(!cache_disabled_by_env_value(Some(OsStr::new(falsy))));
        }
        assert!(!cache_disabled_by_env_value(None));
    }

    #[test]
    fn capture_file_identity_is_stable_and_detects_replacement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("coven-code");
        std::fs::write(&path, b"v1-engine-bytes")?;
        let canonical = path.canonicalize()?;

        let first = capture_file_identity(&canonical)?;
        let second = capture_file_identity(&canonical)?;
        assert_eq!(first, second);

        // Replacing with different content changes size/mtime/inode.
        std::fs::write(&canonical, b"v2-engine-bytes-longer")?;
        let after = capture_file_identity(&canonical)?;
        assert_ne!(first, after);
        Ok(())
    }

    #[test]
    fn cache_file_path_lives_under_coven_home_cache() {
        let home = Path::new("/tmp/coven-home");
        assert_eq!(
            cache_file_path(home),
            PathBuf::from("/tmp/coven-home/cache/engine-capabilities-v1.json")
        );
    }
}
