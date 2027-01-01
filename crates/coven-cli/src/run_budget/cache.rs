//! Zero-TTL stat-validated cache for `--run-budget-capabilities` probes (#2310).
//!
//! Every cached entry is bound to the canonical path and full platform file
//! identity of the probed engine executable. Any stat mismatch, symlink,
//! parse error, or write error fails closed to a live probe without failing
//! the caller's turn.

use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

pub const CACHE_SCHEMA: &str = "coven.engine.capabilities_cache";
pub const CACHE_VERSION: u32 = 1;
pub const CACHE_DIR_NAME: &str = "cache";
pub const CACHE_FILE_NAME: &str = "engine-capabilities-v1.json";
pub const NO_CAPABILITY_CACHE_ENV: &str = "COVEN_NO_CAPABILITY_CACHE";
const MAX_CACHE_BYTES: u64 = 32 * 1024;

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

/// Outcome of a stat-cached capability resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeSource {
    CacheHit,
    LiveProbe { persisted: bool },
}

fn open_cache_file_no_follow(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(ErrorKind::InvalidInput.into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ErrorKind::InvalidInput.into());
        }
    }
    Ok(file)
}

fn ensure_non_symlink_dir(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    true
}

/// Strictly read-only lookup of a stat-verified capability cache record.
/// Fails closed (`None`) on any missing file, symlink, oversize payload,
/// parse error, schema mismatch, or stat-identity mismatch.
pub fn read_verified_record(
    coven_home: &Path,
    expected_identity: &FileIdentity,
) -> Option<CapabilityCacheRecord> {
    if !ensure_non_symlink_dir(coven_home) {
        return None;
    }
    let cache_dir = coven_home.join(CACHE_DIR_NAME);
    if !ensure_non_symlink_dir(&cache_dir) {
        return None;
    }
    let cache_path = cache_file_path(coven_home);
    let file = open_cache_file_no_follow(&cache_path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_CACHE_BYTES {
        return None;
    }
    let record: CapabilityCacheRecord = serde_json::from_slice(&bytes).ok()?;
    record.matches_identity(expected_identity).then_some(record)
}

/// Read a warm, stat-verified engine version from the capability cache without
/// writing or creating any files beneath `coven_home`.
pub fn read_cached_engine_version(
    coven_home: &Path,
    canonical_engine: &Path,
    no_cache: bool,
) -> Option<String> {
    if no_cache || cache_disabled_by_env() {
        return None;
    }
    let identity = capture_file_identity(canonical_engine).ok()?;
    let record = read_verified_record(coven_home, &identity)?;
    let version = record.engine_version?;
    if version.is_empty() || version.len() > 64 {
        return None;
    }
    Some(version)
}

/// Atomically persist a capability cache record with private file permissions,
/// refusing symlinks/reparse points at every owned directory and leaf path.
pub fn write_atomic_record(coven_home: &Path, record: &CapabilityCacheRecord) -> Result<()> {
    match fs::symlink_metadata(coven_home) {
        Ok(meta) => {
            ensure!(
                !meta.file_type().is_symlink() && meta.is_dir(),
                "refusing to write capability cache beneath non-directory or symlink {}",
                coven_home.display()
            );
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                ensure!(
                    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                    "refusing to write capability cache beneath reparse point {}",
                    coven_home.display()
                );
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(coven_home)
                .with_context(|| format!("create COVEN_HOME for cache {}", coven_home.display()))?;
        }
        Err(error) => return Err(error.into()),
    }

    let cache_dir = coven_home.join(CACHE_DIR_NAME);
    match fs::symlink_metadata(&cache_dir) {
        Ok(_) => {
            ensure!(
                ensure_non_symlink_dir(&cache_dir),
                "refusing to write capability cache into symlink or non-directory {}",
                cache_dir.display()
            );
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&cache_dir)
                    .with_context(|| {
                        format!("create capability cache dir {}", cache_dir.display())
                    })?;
            }
            #[cfg(not(unix))]
            {
                fs::DirBuilder::new().create(&cache_dir).with_context(|| {
                    format!("create capability cache dir {}", cache_dir.display())
                })?;
            }
        }
        Err(error) => return Err(error.into()),
    }

    let cache_path = cache_file_path(coven_home);
    match fs::symlink_metadata(&cache_path) {
        Ok(meta) => {
            ensure!(
                !meta.file_type().is_symlink() && meta.is_file(),
                "refusing to replace symlink or non-file capability cache {}",
                cache_path.display()
            );
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                ensure!(
                    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                    "refusing to replace reparse point capability cache {}",
                    cache_path.display()
                );
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let payload = serde_json::to_vec_pretty(record).context("serialize capability cache record")?;
    let mut temp_builder = tempfile::Builder::new();
    temp_builder
        .prefix(".engine-capabilities-v1-")
        .suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp_builder.permissions(fs::Permissions::from_mode(0o600));
    }
    let mut temp = temp_builder
        .tempfile_in(&cache_dir)
        .context("create temporary capability cache file")?;
    temp.write_all(&payload)
        .context("write temporary capability cache file")?;
    temp.as_file()
        .flush()
        .context("flush temporary capability cache file")?;
    temp.persist(&cache_path)
        .map_err(|error| error.error)
        .with_context(|| format!("persist capability cache {}", cache_path.display()))?;
    Ok(())
}

/// Resolve engine run-budget v1 capabilities using the stat-validated cache
/// with pre/post probe identity re-validation and fail-closed fallback.
pub fn resolve_capabilities_with_cache<F>(
    coven_home: Option<&Path>,
    canonical_engine: &Path,
    no_cache: bool,
    probe_fn: F,
) -> Result<(CachedCapabilities, ProbeSource)>
where
    F: FnOnce(&Path) -> Result<(CachedCapabilities, Option<String>)>,
{
    let use_cache = !no_cache && !cache_disabled_by_env() && coven_home.is_some();
    let before_identity = if use_cache {
        capture_file_identity(canonical_engine).ok()
    } else {
        None
    };

    if let (Some(home), Some(before)) = (coven_home.filter(|_| use_cache), before_identity.as_ref())
    {
        if let Some(record) = read_verified_record(home, before) {
            return Ok((record.capabilities, ProbeSource::CacheHit));
        }
    }

    let (caps, engine_version) = probe_fn(canonical_engine)?;
    ensure!(
        caps.is_valid_v1(),
        "Engine does not provide the required run-budget v1 contract; update the engine"
    );

    let mut persisted = false;
    if let (Some(home), Some(before)) = (coven_home.filter(|_| use_cache), before_identity) {
        if let Ok(after) = capture_file_identity(canonical_engine) {
            if after == before {
                let record = CapabilityCacheRecord::new(before, caps.clone(), engine_version);
                persisted = write_atomic_record(home, &record).is_ok();
            }
        }
    }

    Ok((caps, ProbeSource::LiveProbe { persisted }))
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

    #[test]
    fn cold_probe_persists_private_cache_and_warm_call_hits_without_spawning() -> Result<()> {
        let root = tempfile::tempdir()?;
        let coven_home = root.path().join("coven-home");
        let engine = root.path().join("coven-code");
        fs::write(&engine, b"fake-engine-binary")?;
        let canonical = engine.canonicalize()?;

        let mut probes = 0usize;
        let (first, source) =
            resolve_capabilities_with_cache(Some(&coven_home), &canonical, false, |_| {
                probes += 1;
                Ok((sample_v1_capabilities(), Some("0.9.4".to_owned())))
            })?;
        assert_eq!(first, sample_v1_capabilities());
        assert_eq!(source, ProbeSource::LiveProbe { persisted: true });
        assert_eq!(probes, 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::symlink_metadata(coven_home.join(CACHE_DIR_NAME))?
                .permissions()
                .mode()
                & 0o777;
            let file_mode = fs::symlink_metadata(cache_file_path(&coven_home))?
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        let (second, source) =
            resolve_capabilities_with_cache(Some(&coven_home), &canonical, false, |_| {
                probes += 1;
                Ok((sample_v1_capabilities(), Some("0.9.4".to_owned())))
            })?;
        assert_eq!(second, sample_v1_capabilities());
        assert_eq!(source, ProbeSource::CacheHit);
        assert_eq!(probes, 1, "warm cache hit must not invoke probe");

        assert_eq!(
            read_cached_engine_version(&coven_home, &canonical, false).as_deref(),
            Some("0.9.4")
        );
        assert_eq!(
            read_cached_engine_version(&coven_home, &canonical, true),
            None
        );
        Ok(())
    }

    #[test]
    fn binary_replacement_with_same_size_and_mtime_invalidates_cache() -> Result<()> {
        let root = tempfile::tempdir()?;
        let coven_home = root.path().join("coven-home");
        let engine = root.path().join("coven-code");
        fs::write(&engine, b"same-length-v1")?;
        let original_mtime = fs::metadata(&engine)?.modified()?;
        let canonical = engine.canonicalize()?;

        let mut probes = 0usize;
        let (_, source) =
            resolve_capabilities_with_cache(Some(&coven_home), &canonical, false, |_| {
                probes += 1;
                Ok((sample_v1_capabilities(), Some("0.9.4".to_owned())))
            })?;
        assert_eq!(source, ProbeSource::LiveProbe { persisted: true });
        assert_eq!(probes, 1);

        // Replace with a distinct inode carrying the exact same size and mtime.
        let replacement = root.path().join("coven-code-next");
        fs::write(&replacement, b"same-length-v2")?;
        fs::File::options()
            .write(true)
            .open(&replacement)?
            .set_modified(original_mtime)?;
        fs::rename(&replacement, &canonical)?;

        let (_, source) =
            resolve_capabilities_with_cache(Some(&coven_home), &canonical, false, |_| {
                probes += 1;
                Ok((sample_v1_capabilities(), Some("0.9.5".to_owned())))
            })?;
        assert_eq!(source, ProbeSource::LiveProbe { persisted: true });
        assert_eq!(probes, 2, "inode/ctime change must invalidate cache");
        assert_eq!(
            read_cached_engine_version(&coven_home, &canonical, false).as_deref(),
            Some("0.9.5")
        );
        Ok(())
    }

    #[test]
    fn mid_probe_binary_swap_rejects_cache_persistence() -> Result<()> {
        let root = tempfile::tempdir()?;
        let coven_home = root.path().join("coven-home");
        let engine = root.path().join("coven-code");
        fs::write(&engine, b"before-swap-v1")?;
        let canonical = engine.canonicalize()?;

        let (caps, source) =
            resolve_capabilities_with_cache(Some(&coven_home), &canonical, false, |path| {
                let swapped = root.path().join("swapped-engine");
                fs::write(&swapped, b"after-swap-v2-different")?;
                fs::rename(&swapped, path)?;
                Ok((sample_v1_capabilities(), Some("0.9.4".to_owned())))
            })?;
        assert_eq!(caps, sample_v1_capabilities());
        assert_eq!(
            source,
            ProbeSource::LiveProbe { persisted: false },
            "mid-probe swap must not persist a mismatched cache entry"
        );
        assert!(!cache_file_path(&coven_home).exists());
        Ok(())
    }

    #[test]
    fn corrupt_oversize_wrong_schema_and_invalid_caps_cache_fail_closed_to_probe() -> Result<()> {
        let root = tempfile::tempdir()?;
        let coven_home = root.path().join("coven-home");
        let engine = root.path().join("coven-code");
        fs::write(&engine, b"engine-bytes")?;
        let canonical = engine.canonicalize()?;
        let identity = capture_file_identity(&canonical)?;
        let cache_dir = coven_home.join(CACHE_DIR_NAME);
        fs::create_dir_all(&cache_dir)?;
        let cache_path = cache_file_path(&coven_home);

        let mut wrong_schema =
            CapabilityCacheRecord::new(identity.clone(), sample_v1_capabilities(), None);
        wrong_schema.schema = "coven.other".to_owned();

        let mut wrong_version =
            CapabilityCacheRecord::new(identity.clone(), sample_v1_capabilities(), None);
        wrong_version.version = 99;

        let mut invalid_caps = sample_v1_capabilities();
        invalid_caps.flag = "--bogus".to_owned();
        let invalid_record = CapabilityCacheRecord::new(identity, invalid_caps, None);

        let cases = vec![
            b"{not valid json".to_vec(),
            vec![b' '; (MAX_CACHE_BYTES as usize) + 64],
            serde_json::to_vec(&wrong_schema)?,
            serde_json::to_vec(&wrong_version)?,
            serde_json::to_vec(&invalid_record)?,
        ];

        for (index, payload) in cases.into_iter().enumerate() {
            fs::write(&cache_path, payload)?;
            let mut probes = 0usize;
            let (caps, source) =
                resolve_capabilities_with_cache(Some(&coven_home), &canonical, false, |_| {
                    probes += 1;
                    Ok((sample_v1_capabilities(), Some("0.9.4".to_owned())))
                })?;
            assert_eq!(caps, sample_v1_capabilities(), "case {index}");
            assert_eq!(probes, 1, "case {index} must fall back to live probe");
            assert_eq!(
                source,
                ProbeSource::LiveProbe { persisted: true },
                "case {index} should repair the cache atomically"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_cache_file_and_dir_fail_closed_without_touching_target() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let engine = root.path().join("coven-code");
        fs::write(&engine, b"engine-bytes")?;
        let canonical = engine.canonicalize()?;

        // Case 1: symlinked cache file pointing to an external decoy file.
        let home_file_link = root.path().join("home-file-link");
        fs::create_dir_all(home_file_link.join(CACHE_DIR_NAME))?;
        let decoy = root.path().join("decoy-target.json");
        fs::write(&decoy, b"untouched-decoy")?;
        symlink(&decoy, cache_file_path(&home_file_link))?;

        let mut probes = 0usize;
        let (caps, source) =
            resolve_capabilities_with_cache(Some(&home_file_link), &canonical, false, |_| {
                probes += 1;
                Ok((sample_v1_capabilities(), Some("0.9.4".to_owned())))
            })?;
        assert_eq!(caps, sample_v1_capabilities());
        assert_eq!(probes, 1);
        assert_eq!(source, ProbeSource::LiveProbe { persisted: false });
        assert_eq!(fs::read(&decoy)?, b"untouched-decoy");

        // Case 2: symlinked cache directory pointing to an external directory.
        let home_dir_link = root.path().join("home-dir-link");
        fs::create_dir_all(&home_dir_link)?;
        let external_dir = root.path().join("external-dir");
        fs::create_dir_all(&external_dir)?;
        symlink(&external_dir, home_dir_link.join(CACHE_DIR_NAME))?;

        let (caps, source) =
            resolve_capabilities_with_cache(Some(&home_dir_link), &canonical, false, |_| {
                probes += 1;
                Ok((sample_v1_capabilities(), Some("0.9.4".to_owned())))
            })?;
        assert_eq!(caps, sample_v1_capabilities());
        assert_eq!(probes, 2);
        assert_eq!(source, ProbeSource::LiveProbe { persisted: false });
        assert!(
            !external_dir.join(CACHE_FILE_NAME).exists(),
            "symlinked cache dir must never be written through"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unwritable_cache_dir_falls_back_cleanly_without_failing_probe() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses POSIX read-only directory mode checks.
        if unsafe { libc::geteuid() } == 0 {
            return Ok(());
        }

        let root = tempfile::tempdir()?;
        let coven_home = root.path().join("coven-home");
        let cache_dir = coven_home.join(CACHE_DIR_NAME);
        fs::create_dir_all(&cache_dir)?;
        fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o500))?;

        let engine = root.path().join("coven-code");
        fs::write(&engine, b"engine-bytes")?;
        let canonical = engine.canonicalize()?;

        let result = resolve_capabilities_with_cache(Some(&coven_home), &canonical, false, |_| {
            Ok((sample_v1_capabilities(), Some("0.9.4".to_owned())))
        });
        // Restore writable permissions before assertions so tempdir cleanup always succeeds.
        fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700))?;

        let (caps, source) = result?;
        assert_eq!(caps, sample_v1_capabilities());
        assert_eq!(source, ProbeSource::LiveProbe { persisted: false });
        Ok(())
    }

    #[test]
    fn no_cache_flag_bypasses_read_and_write() -> Result<()> {
        let root = tempfile::tempdir()?;
        let coven_home = root.path().join("coven-home");
        let engine = root.path().join("coven-code");
        fs::write(&engine, b"engine-bytes")?;
        let canonical = engine.canonicalize()?;

        let (_, source) =
            resolve_capabilities_with_cache(Some(&coven_home), &canonical, true, |_| {
                Ok((sample_v1_capabilities(), Some("0.9.4".to_owned())))
            })?;
        assert_eq!(source, ProbeSource::LiveProbe { persisted: false });
        assert!(
            !coven_home.exists(),
            "no_cache=true must neither read nor create COVEN_HOME"
        );
        Ok(())
    }
}
