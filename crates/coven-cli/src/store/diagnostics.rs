//! Typed SQLite store readability classifications and read-only probe for
//! `coven doctor` and daemon startup diagnostics.
//!
//! Every public diagnostic string in this module is fixed and static so
//! filesystem paths, row contents, table names, secrets, and raw SQLite error
//! messages can never leak into recovery logs, CLI error context, or doctor
//! JSON output.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::STORE_FILE_NAME;

const DOCTOR_SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(250);

/// Typed marker for a non-regular or symlinked store file refused before
/// opening SQLite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreFileTypeError {
    Symlink,
    NotRegularFile,
}

impl fmt::Display for StoreFileTypeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Symlink => formatter.write_str("Coven store file is a symlink"),
            Self::NotRegularFile => formatter.write_str("Coven store path is not a regular file"),
        }
    }
}

impl std::error::Error for StoreFileTypeError {}

/// Fixed classification for a confirmed SQLite store readability or lock
/// condition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreDiagnosticClass {
    /// SQLite `SQLITE_NOTADB` (code 26): file is not a valid SQLite database.
    NotADatabase,
    /// SQLite `SQLITE_CORRUPT` (code 11): database disk image is malformed.
    Corrupt,
    /// OS permission denied or SQLite `SQLITE_PERM` (3) / `SQLITE_READONLY` (8).
    PermissionDenied,
    /// SQLite `SQLITE_BUSY` (5) or `SQLITE_LOCKED` (6): another writer or
    /// exclusive transaction currently holds the store lock.
    Busy,
    /// Non-regular file, symlink, `SQLITE_CANTOPEN` (14), `SQLITE_IOERR` (10),
    /// or other confirmed store readability failure.
    Unreadable,
}

impl StoreDiagnosticClass {
    #[cfg(test)]
    pub(crate) const ALL: [Self; 5] = [
        Self::NotADatabase,
        Self::Corrupt,
        Self::PermissionDenied,
        Self::Busy,
        Self::Unreadable,
    ];

    /// Fixed machine-readable failure code used in attempt-correlated daemon
    /// startup failure records.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::NotADatabase => "store-not-a-database",
            Self::Corrupt => "store-corrupt",
            Self::PermissionDenied => "store-permission-denied",
            Self::Busy => "store-busy",
            Self::Unreadable => "store-unreadable",
        }
    }

    /// True when the store is confirmed unreadable and should block `coven
    /// doctor` (exit 1). A busy/locked store is not confirmed damaged.
    pub(crate) const fn is_blocking(self) -> bool {
        !matches!(self, Self::Busy)
    }

    pub(crate) const fn doctor_status(self) -> &'static str {
        match self {
            Self::Busy => "warn",
            Self::NotADatabase | Self::Corrupt | Self::PermissionDenied | Self::Unreadable => {
                "fail"
            }
        }
    }

    pub(crate) const fn doctor_message(self) -> &'static str {
        match self {
            Self::NotADatabase => {
                "SQLite store is unreadable (not a valid SQLite database; SQLite error 26)"
            }
            Self::Corrupt => {
                "SQLite store is unreadable (database image is malformed; SQLite error 11)"
            }
            Self::PermissionDenied => "SQLite store is unreadable (permission denied)",
            Self::Busy => "SQLite store is busy (locked by another process; SQLite error 5)",
            Self::Unreadable => {
                "SQLite store is unreadable (invalid file type or storage I/O failure)"
            }
        }
    }

    pub(crate) const fn doctor_hint(self) -> &'static str {
        match self {
            Self::NotADatabase | Self::Corrupt => {
                "preserve coven.sqlite3 and any -wal/-shm/-journal sidecars before recovery; do not delete or reset the store automatically"
            }
            Self::PermissionDenied => {
                "preserve coven.sqlite3 and any -wal/-shm/-journal sidecars, then verify file and directory permissions before retrying"
            }
            Self::Busy => {
                "check `coven daemon status` or wait for the active writer to finish before retrying; the store is not confirmed damaged"
            }
            Self::Unreadable => {
                "preserve coven.sqlite3 and any -wal/-shm/-journal sidecars before recovery; verify the store and sidecars are regular readable files"
            }
        }
    }

    pub(crate) const fn startup_guidance(self) -> &'static str {
        match self {
            Self::NotADatabase => {
                "store-not-a-database — SQLite store is unreadable (not a valid SQLite database; SQLite error 26); preserve coven.sqlite3 and any -wal/-shm/-journal sidecars before recovery and do not delete or reset the store automatically"
            }
            Self::Corrupt => {
                "store-corrupt — SQLite store is unreadable (database image is malformed; SQLite error 11); preserve coven.sqlite3 and any -wal/-shm/-journal sidecars before recovery and do not delete or reset the store automatically"
            }
            Self::PermissionDenied => {
                "store-permission-denied — SQLite store cannot be accessed due to permissions; preserve coven.sqlite3 and any -wal/-shm/-journal sidecars, then verify file and directory permissions before starting the daemon"
            }
            Self::Busy => {
                "store-busy — SQLite store is locked by another process (SQLite error 5); check `coven daemon status` before attempting another start and do not delete or reset the store"
            }
            Self::Unreadable => {
                "store-unreadable — SQLite store could not be opened or read; preserve coven.sqlite3 and any -wal/-shm/-journal sidecars before recovery and verify the store is a regular readable file"
            }
        }
    }
}

/// Read-only store readability status reported by `coven doctor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreReadability {
    Healthy,
    Missing,
    Diagnosed(StoreDiagnosticClass),
}

impl StoreReadability {
    pub(crate) const fn is_blocking(self) -> bool {
        match self {
            Self::Healthy | Self::Missing => false,
            Self::Diagnosed(class) => class.is_blocking(),
        }
    }

    pub(crate) const fn doctor_status(self) -> &'static str {
        match self {
            Self::Healthy | Self::Missing => "pass",
            Self::Diagnosed(class) => class.doctor_status(),
        }
    }

    pub(crate) const fn prose_marker(self) -> &'static str {
        match self {
            Self::Healthy | Self::Missing => "OK",
            Self::Diagnosed(StoreDiagnosticClass::Busy) => "--",
            Self::Diagnosed(_) => "!!",
        }
    }

    pub(crate) const fn doctor_message(self) -> &'static str {
        match self {
            Self::Healthy => "SQLite store is readable",
            Self::Missing => "SQLite store is not initialized yet",
            Self::Diagnosed(class) => class.doctor_message(),
        }
    }

    pub(crate) const fn doctor_hint(self) -> Option<&'static str> {
        match self {
            Self::Healthy | Self::Missing => None,
            Self::Diagnosed(class) => Some(class.doctor_hint()),
        }
    }
}

/// Pure classifier mapping a typed SQLite or I/O error in an `anyhow::Error`
/// chain to a fixed [`StoreDiagnosticClass`]. Never inspects error message
/// text, so raw paths or SQLite strings cannot steer classification.
pub(crate) fn classify_store_error(error: &anyhow::Error) -> Option<StoreDiagnosticClass> {
    for cause in error.chain() {
        if cause.downcast_ref::<StoreFileTypeError>().is_some() {
            return Some(StoreDiagnosticClass::Unreadable);
        }
        if let Some(sqlite_error) = cause.downcast_ref::<rusqlite::Error>() {
            if let Some(class) = classify_rusqlite_error(sqlite_error) {
                return Some(class);
            }
        }
        if let Some(io_error) = cause.downcast_ref::<std::io::Error>() {
            match io_error.kind() {
                ErrorKind::PermissionDenied => return Some(StoreDiagnosticClass::PermissionDenied),
                ErrorKind::NotFound => return None,
                _ => return Some(StoreDiagnosticClass::Unreadable),
            }
        }
    }
    None
}

pub(crate) fn classify_rusqlite_error(error: &rusqlite::Error) -> Option<StoreDiagnosticClass> {
    let code = error.sqlite_error_code()?;
    match code {
        ErrorCode::NotADatabase => Some(StoreDiagnosticClass::NotADatabase),
        ErrorCode::DatabaseCorrupt => Some(StoreDiagnosticClass::Corrupt),
        ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => Some(StoreDiagnosticClass::Busy),
        ErrorCode::PermissionDenied | ErrorCode::ReadOnly => {
            Some(StoreDiagnosticClass::PermissionDenied)
        }
        ErrorCode::CannotOpen
        | ErrorCode::SystemIoFailure
        | ErrorCode::FileLockingProtocolFailed
        | ErrorCode::DiskFull => Some(StoreDiagnosticClass::Unreadable),
        _ => None,
    }
}

/// Refines [`classify_store_error`] with non-descriptor permission checks when
/// SQLite reports `SQLITE_CANTOPEN` (code 14) on an existing store whose OS
/// permissions deny access.
pub(crate) fn classify_store_error_for_path(
    store_path: &Path,
    error: &anyhow::Error,
    require_write: bool,
) -> Option<StoreDiagnosticClass> {
    let class = classify_store_error(error)?;
    if class == StoreDiagnosticClass::Unreadable
        && error_has_sqlite_code(error, ErrorCode::CannotOpen)
        && store_lacks_permissions(store_path, require_write)
    {
        return Some(StoreDiagnosticClass::PermissionDenied);
    }
    Some(class)
}

fn error_has_sqlite_code(error: &anyhow::Error, expected: ErrorCode) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            == Some(expected)
    })
}

pub(crate) fn sibling_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

#[cfg(unix)]
fn unix_access_denied(path: &Path, require_write: bool) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mode = if require_write {
        libc::R_OK | libc::W_OK
    } else {
        libc::R_OK
    };
    // SAFETY: `c_path` is a NUL-terminated C string; `access(2)` checks inode
    // permissions without opening a file descriptor or disturbing fcntl locks.
    if unsafe { libc::access(c_path.as_ptr(), mode) } == 0 {
        return false;
    }
    matches!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EACCES | libc::EPERM)
    )
}

#[cfg(not(unix))]
fn unix_access_denied(_path: &Path, _require_write: bool) -> bool {
    false
}

fn store_lacks_permissions(store_path: &Path, require_write: bool) -> bool {
    for candidate in [
        store_path.to_path_buf(),
        sibling_path(store_path, "-wal"),
        sibling_path(store_path, "-shm"),
        sibling_path(store_path, "-journal"),
    ] {
        match fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == ErrorKind::PermissionDenied => return true,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => continue,
            Ok(_) if unix_access_denied(&candidate, require_write) => return true,
            Ok(_) => {}
        }
    }
    if let Some(parent) = store_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
    {
        if unix_access_denied(parent, require_write) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, Default)]
struct SidecarState {
    wal_exists: bool,
    shm_exists: bool,
    hot_journal: bool,
}

fn inspect_sidecars(store_path: &Path) -> Result<SidecarState, StoreDiagnosticClass> {
    let mut state = SidecarState::default();
    for (suffix, flag) in [
        ("-wal", &mut state.wal_exists),
        ("-shm", &mut state.shm_exists),
        ("-journal", &mut state.hot_journal),
    ] {
        let sidecar = sibling_path(store_path, suffix);
        match fs::symlink_metadata(&sidecar) {
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                return Err(StoreDiagnosticClass::PermissionDenied);
            }
            Err(_) => return Err(StoreDiagnosticClass::Unreadable),
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(StoreDiagnosticClass::Unreadable);
                }
                if unix_access_denied(&sidecar, false) {
                    return Err(StoreDiagnosticClass::PermissionDenied);
                }
                *flag = if suffix == "-journal" {
                    meta.len() > 0
                } else {
                    true
                };
            }
        }
    }
    Ok(state)
}

/// Encode a canonicalized filesystem path as a SQLite `file:` URI with
/// `immutable=1`. Used exclusively on cleanly closed stores with no `-wal`,
/// `-shm`, or hot `-journal` sidecars so a read-only probe never creates
/// sidecar files on disk.
fn sqlite_immutable_uri(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let normalized = if cfg!(windows) {
        let stripped = raw
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!("//{rest}"))
            .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_owned))
            .unwrap_or_else(|| raw.to_owned());
        stripped.replace('\\', "/")
    } else {
        raw.to_owned()
    };
    let mut encoded = String::with_capacity(normalized.len() + 24);
    encoded.push_str("file:");
    if normalized.starts_with('/') {
        encoded.push_str("//");
    } else {
        encoded.push_str("///");
    }
    for ch in normalized.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            _ => encoded.push(ch),
        }
    }
    encoded.push_str("?immutable=1");
    Some(encoded)
}

/// Reads the 20-byte SQLite header through SQLite's own open `sqlite3_file`
/// handle without opening or closing any raw OS file descriptor (preserving
/// in-process POSIX `fcntl` locks) and returns `true` iff the database file
/// declares WAL format version `[2, 2]`.
fn sqlite_connection_header_is_wal(conn: &Connection) -> bool {
    use rusqlite::ffi;
    use std::ptr::NonNull;

    let mut file_slot: Option<NonNull<ffi::sqlite3_file>> = None;
    // SAFETY: `conn.handle()` is a valid live `sqlite3*`, `"main"` is a static
    // NUL-terminated schema name, and `Option<NonNull<sqlite3_file>>` has the
    // exact same ABI as `*mut sqlite3_file` for `SQLITE_FCNTL_FILE_POINTER`.
    let rc = unsafe {
        ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_FILE_POINTER,
            (&raw mut file_slot).cast(),
        )
    };
    if rc != ffi::SQLITE_OK {
        return false;
    }
    let Some(file_ptr) = file_slot else {
        return false;
    };
    // SAFETY: `file_ptr` is non-null and owned by the live `conn` for the
    // duration of this call.
    let methods = unsafe { file_ptr.as_ref().pMethods };
    let Some(methods_ptr) = NonNull::new(methods.cast_mut()) else {
        return false;
    };
    // SAFETY: `methods_ptr` is non-null and points to SQLite's static VFS
    // `sqlite3_io_methods` table for this open file.
    let Some(x_read) = (unsafe { methods_ptr.as_ref().xRead }) else {
        return false;
    };
    let mut header = [0_u8; 20];
    // SAFETY: `header` is 20 writable bytes and `file_ptr` is a live SQLite
    // file handle owned by `conn`.
    let read_rc = unsafe { x_read(file_ptr.as_ptr(), header.as_mut_ptr().cast(), 20, 0) };
    read_rc == ffi::SQLITE_OK && header[18..20] == [2, 2]
}

fn probe_immutable_closed_store(resolved_path: &Path) -> Result<Option<bool>, rusqlite::Error> {
    let Some(uri) = sqlite_immutable_uri(resolved_path) else {
        return Ok(None);
    };
    let conn = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;
    let _count: i64 = conn.query_row("SELECT count(*) FROM main.sqlite_schema", [], |row| {
        row.get(0)
    })?;
    Ok(Some(sqlite_connection_header_is_wal(&conn)))
}

fn probe_live_read_only_store(resolved_path: &Path) -> Result<(), rusqlite::Error> {
    let conn = Connection::open_with_flags(
        resolved_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(DOCTOR_SQLITE_BUSY_TIMEOUT)?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;
    let _count: i64 = conn.query_row("SELECT count(*) FROM main.sqlite_schema", [], |row| {
        row.get(0)
    })?;
    Ok(())
}

/// Inspects `COVEN_HOME/coven.sqlite3` and its sidecars read-only without
/// creating files, mutating database bytes, or opening raw file descriptors
/// that could disturb SQLite locks.
pub(crate) fn inspect_store_readability(coven_home: &Path) -> StoreReadability {
    let store_path = coven_home.join(STORE_FILE_NAME);
    match fs::symlink_metadata(&store_path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return StoreReadability::Missing,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return StoreReadability::Diagnosed(StoreDiagnosticClass::PermissionDenied);
        }
        Err(_) => return StoreReadability::Diagnosed(StoreDiagnosticClass::Unreadable),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return StoreReadability::Diagnosed(StoreDiagnosticClass::Unreadable);
            }
            if unix_access_denied(&store_path, false) {
                return StoreReadability::Diagnosed(StoreDiagnosticClass::PermissionDenied);
            }
        }
    }

    let sidecars = match inspect_sidecars(&store_path) {
        Ok(state) => state,
        Err(class) => return StoreReadability::Diagnosed(class),
    };

    // Resolve symlinked parent aliases (such as `/var` -> `/private/var` on
    // macOS) without ever resolving the database file leaf itself.
    let (Some(parent), Some(file_name)) = (store_path.parent(), store_path.file_name()) else {
        return StoreReadability::Diagnosed(StoreDiagnosticClass::Unreadable);
    };
    let canonical_parent = match parent.canonicalize() {
        Ok(dir) => dir,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            return StoreReadability::Diagnosed(StoreDiagnosticClass::PermissionDenied);
        }
        Err(_) => return StoreReadability::Diagnosed(StoreDiagnosticClass::Unreadable),
    };
    let resolved_path = canonical_parent.join(file_name);

    // When no WAL, SHM, or hot rollback journal exists, probe via SQLite's own
    // immutable read-only VFS first so a cleanly closed WAL database stays
    // closed (no `-wal`/`-shm` sidecars created). If the database is NOT in WAL
    // mode, fall through to an ordinary locking read-only probe so an active
    // rollback-journal exclusive lock is never missed. Never use immutable mode
    // when WAL/SHM/journal sidecars exist.
    if !sidecars.wal_exists && !sidecars.shm_exists && !sidecars.hot_journal {
        match probe_immutable_closed_store(&resolved_path) {
            Ok(Some(true)) => {
                // Re-verify no live WAL/SHM appeared concurrently.
                let after = inspect_sidecars(&store_path);
                if matches!(
                    after,
                    Ok(SidecarState {
                        wal_exists: false,
                        shm_exists: false,
                        hot_journal: false,
                    })
                ) {
                    return StoreReadability::Healthy;
                }
            }
            Ok(_) => {}
            Err(error) => {
                let class =
                    classify_rusqlite_error(&error).unwrap_or(StoreDiagnosticClass::Unreadable);
                if class == StoreDiagnosticClass::Unreadable
                    && error.sqlite_error_code() == Some(ErrorCode::CannotOpen)
                    && store_lacks_permissions(&store_path, false)
                {
                    return StoreReadability::Diagnosed(StoreDiagnosticClass::PermissionDenied);
                }
                return StoreReadability::Diagnosed(class);
            }
        }
    }

    match probe_live_read_only_store(&resolved_path) {
        Ok(()) => StoreReadability::Healthy,
        Err(error) => {
            let code = error.sqlite_error_code();
            if sidecars.hot_journal
                && matches!(
                    code,
                    Some(ErrorCode::ReadOnly | ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                )
            {
                return StoreReadability::Diagnosed(StoreDiagnosticClass::Busy);
            }
            let class = classify_rusqlite_error(&error).unwrap_or(StoreDiagnosticClass::Unreadable);
            if class == StoreDiagnosticClass::Unreadable
                && code == Some(ErrorCode::CannotOpen)
                && store_lacks_permissions(&store_path, false)
            {
                return StoreReadability::Diagnosed(StoreDiagnosticClass::PermissionDenied);
            }
            StoreReadability::Diagnosed(class)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn sqlite_failure(code: ErrorCode, raw_message: &str) -> anyhow::Error {
        let ffi_err = rusqlite::ffi::Error {
            code,
            extended_code: 0,
        };
        anyhow::Error::new(rusqlite::Error::SqliteFailure(
            ffi_err,
            Some(raw_message.to_owned()),
        ))
        .context("failed while opening /tmp/private-user-home/coven.sqlite3")
    }

    #[test]
    fn diagnostic_classes_have_unique_fixed_codes_and_safe_guidance() {
        let mut codes = HashSet::new();
        for class in StoreDiagnosticClass::ALL {
            assert!(
                codes.insert(class.code()),
                "duplicate diagnostic code: {}",
                class.code()
            );
            assert!(
                class.startup_guidance().starts_with(class.code()),
                "startup guidance should begin with fixed code: {}",
                class.startup_guidance()
            );
            assert!(!class.doctor_message().is_empty());
            assert!(!class.doctor_hint().is_empty());
            for text in [
                class.doctor_message(),
                class.doctor_hint(),
                class.startup_guidance(),
            ] {
                let lower = text.to_ascii_lowercase();
                assert!(
                    !lower.contains("rm ") && !lower.contains("coven reset"),
                    "destructive guidance forbidden: {text}"
                );
            }
        }
    }

    #[test]
    fn readability_blocking_and_markers_separate_busy_and_missing_from_unreadable() {
        assert!(!StoreReadability::Healthy.is_blocking());
        assert_eq!(StoreReadability::Healthy.doctor_status(), "pass");
        assert_eq!(StoreReadability::Healthy.prose_marker(), "OK");
        assert_eq!(
            StoreReadability::Healthy.doctor_message(),
            "SQLite store is readable"
        );
        assert_eq!(StoreReadability::Healthy.doctor_hint(), None);

        assert!(!StoreReadability::Missing.is_blocking());
        assert_eq!(StoreReadability::Missing.doctor_status(), "pass");
        assert_eq!(StoreReadability::Missing.prose_marker(), "OK");
        assert_eq!(
            StoreReadability::Missing.doctor_message(),
            "SQLite store is not initialized yet"
        );
        assert_eq!(StoreReadability::Missing.doctor_hint(), None);

        let busy = StoreReadability::Diagnosed(StoreDiagnosticClass::Busy);
        assert!(!busy.is_blocking());
        assert_eq!(busy.doctor_status(), "warn");
        assert_eq!(busy.prose_marker(), "--");
        assert!(busy.doctor_message().contains("SQLite error 5"));
        assert!(busy.doctor_hint().is_some());

        for class in [
            StoreDiagnosticClass::NotADatabase,
            StoreDiagnosticClass::Corrupt,
            StoreDiagnosticClass::PermissionDenied,
            StoreDiagnosticClass::Unreadable,
        ] {
            let state = StoreReadability::Diagnosed(class);
            assert!(state.is_blocking(), "{class:?} must be blocking");
            assert_eq!(state.doctor_status(), "fail");
            assert_eq!(state.prose_marker(), "!!");
            assert!(!state.doctor_message().is_empty());
            assert!(state
                .doctor_hint()
                .is_some_and(|hint| hint.contains("preserve coven.sqlite3")));
        }
    }

    #[test]
    fn classify_store_error_maps_typed_sqlite_and_io_errors_without_leaking_raw_strings() {
        let marker = "private-row-payload-never-leak";
        let cases = [
            (
                sqlite_failure(ErrorCode::NotADatabase, marker),
                Some(StoreDiagnosticClass::NotADatabase),
            ),
            (
                sqlite_failure(ErrorCode::DatabaseCorrupt, marker),
                Some(StoreDiagnosticClass::Corrupt),
            ),
            (
                sqlite_failure(ErrorCode::DatabaseBusy, marker),
                Some(StoreDiagnosticClass::Busy),
            ),
            (
                sqlite_failure(ErrorCode::DatabaseLocked, marker),
                Some(StoreDiagnosticClass::Busy),
            ),
            (
                sqlite_failure(ErrorCode::PermissionDenied, marker),
                Some(StoreDiagnosticClass::PermissionDenied),
            ),
            (
                sqlite_failure(ErrorCode::ReadOnly, marker),
                Some(StoreDiagnosticClass::PermissionDenied),
            ),
            (
                sqlite_failure(ErrorCode::CannotOpen, marker),
                Some(StoreDiagnosticClass::Unreadable),
            ),
            (
                sqlite_failure(ErrorCode::SystemIoFailure, marker),
                Some(StoreDiagnosticClass::Unreadable),
            ),
            (
                anyhow::Error::new(std::io::Error::new(ErrorKind::PermissionDenied, marker)),
                Some(StoreDiagnosticClass::PermissionDenied),
            ),
            (
                anyhow::Error::new(std::io::Error::new(ErrorKind::NotFound, marker)),
                None,
            ),
            (
                anyhow::Error::new(StoreFileTypeError::Symlink).context(marker),
                Some(StoreDiagnosticClass::Unreadable),
            ),
            (
                anyhow::Error::new(StoreFileTypeError::NotRegularFile).context(marker),
                Some(StoreDiagnosticClass::Unreadable),
            ),
            (anyhow::anyhow!("file is not a database: {marker}"), None),
        ];

        for (error, expected) in cases {
            let classified = classify_store_error(&error);
            assert_eq!(classified, expected, "unexpected mapping for {error:#}");
            if let Some(class) = classified {
                for text in [
                    class.code(),
                    class.doctor_message(),
                    class.doctor_hint(),
                    class.startup_guidance(),
                ] {
                    assert!(!text.contains(marker), "secret leaked in {text}");
                    assert!(!text.contains("private-user-home"), "path leaked in {text}");
                }
            }
        }
    }

    #[test]
    fn sqlite_immutable_uri_escapes_special_characters() {
        let uri = sqlite_immutable_uri(Path::new("/tmp/a%b?c#d/coven.sqlite3")).expect("utf8 uri");
        assert_eq!(uri, "file:///tmp/a%25b%3Fc%23d/coven.sqlite3?immutable=1");
    }

    fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes).into()
    }

    fn create_unreadable_synthetic_store(home: &Path) -> PathBuf {
        use std::io::Write;
        let path = home.join(STORE_FILE_NAME);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("exclusive creation of synthetic unreadable store");
        file.write_all(&[b'A'; 4096]).expect("write 4096 A bytes");
        path
    }

    fn create_corrupt_sqlite_store(home: &Path) -> PathBuf {
        let path = home.join(STORE_FILE_NAME);
        let conn = Connection::open(&path).expect("open valid sqlite store");
        conn.execute_batch(
            "CREATE TABLE sentinel(value TEXT NOT NULL);
             INSERT INTO sentinel VALUES ('private-row-content-never-leak');",
        )
        .expect("seed sentinel table");
        conn.close().expect("close store");
        let mut bytes = fs::read(&path).expect("read sqlite bytes");
        // Keep the 100-byte SQLite header intact and corrupt the root schema
        // B-tree page header so SQLite reports SQLITE_CORRUPT (11) rather than
        // SQLITE_NOTADB (26).
        assert!(bytes.len() >= 108);
        bytes[100] = 0xFF;
        bytes[101] = 0xFF;
        fs::write(&path, &bytes).expect("write corrupted sqlite page");
        path
    }

    #[test]
    fn inspect_store_readability_distinguishes_missing_healthy_wal_unreadable_and_corrupt() {
        // Missing store: stays absent, never created.
        let missing_home = tempfile::tempdir().expect("tempdir");
        let absent_subhome = missing_home.path().join("never-created");
        assert_eq!(
            inspect_store_readability(&absent_subhome),
            StoreReadability::Missing
        );
        assert!(!absent_subhome.exists());

        // Cleanly closed WAL store: healthy, no -wal/-shm created, bytes unchanged.
        let wal_home = tempfile::tempdir().expect("tempdir");
        let wal_db = wal_home.path().join(STORE_FILE_NAME);
        {
            let conn = Connection::open(&wal_db).expect("open wal store");
            conn.execute_batch(
                "PRAGMA journal_mode = WAL; CREATE TABLE t(id INTEGER PRIMARY KEY);",
            )
            .expect("init wal store");
        }
        assert_eq!(
            fs::read_dir(wal_home.path()).expect("read_dir").count(),
            1,
            "closed WAL store starts without sidecars"
        );
        let before_hash = sha256_bytes(&fs::read(&wal_db).expect("read wal db"));
        assert_eq!(
            inspect_store_readability(wal_home.path()),
            StoreReadability::Healthy
        );
        assert_eq!(
            fs::read_dir(wal_home.path()).expect("read_dir").count(),
            1,
            "doctor probe must not leave -wal or -shm on a closed WAL store"
        );
        assert_eq!(
            sha256_bytes(&fs::read(&wal_db).expect("read wal db")),
            before_hash
        );

        // Unreadable 4096-'A' synthetic store: NotADatabase (code 26), bytes unchanged.
        let notadb_home = tempfile::tempdir().expect("tempdir");
        let notadb_path = create_unreadable_synthetic_store(notadb_home.path());
        let notadb_hash = sha256_bytes(&fs::read(&notadb_path).expect("read notadb"));
        assert_eq!(
            inspect_store_readability(notadb_home.path()),
            StoreReadability::Diagnosed(StoreDiagnosticClass::NotADatabase)
        );
        assert_eq!(
            sha256_bytes(&fs::read(&notadb_path).expect("read notadb")),
            notadb_hash
        );
        assert_eq!(
            fs::read_dir(notadb_home.path()).expect("read_dir").count(),
            1
        );

        // Corrupt SQLite B-tree page: Corrupt (code 11), bytes unchanged.
        let corrupt_home = tempfile::tempdir().expect("tempdir");
        let corrupt_path = create_corrupt_sqlite_store(corrupt_home.path());
        let corrupt_hash = sha256_bytes(&fs::read(&corrupt_path).expect("read corrupt"));
        assert_eq!(
            inspect_store_readability(corrupt_home.path()),
            StoreReadability::Diagnosed(StoreDiagnosticClass::Corrupt)
        );
        assert_eq!(
            sha256_bytes(&fs::read(&corrupt_path).expect("read corrupt")),
            corrupt_hash
        );
    }

    #[test]
    fn inspect_store_readability_reports_busy_without_disturbing_in_process_exclusive_lock() {
        let home = tempfile::tempdir().expect("tempdir");
        let db = home.path().join(STORE_FILE_NAME);
        let writer = Connection::open(&db).expect("open rollback store");
        writer
            .execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY);")
            .expect("create table");
        writer
            .execute_batch("BEGIN EXCLUSIVE;")
            .expect("acquire exclusive lock");

        assert_eq!(
            inspect_store_readability(home.path()),
            StoreReadability::Diagnosed(StoreDiagnosticClass::Busy)
        );

        // Confirm the exclusive lock is still intact for a second connection
        // (proving no raw file descriptor close dropped POSIX fcntl locks).
        let other = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("open second reader");
        other
            .busy_timeout(Duration::from_millis(50))
            .expect("busy timeout");
        let err = other
            .query_row("SELECT count(*) FROM main.sqlite_schema", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect_err("exclusive lock must remain held after inspect_store_readability");
        assert!(
            matches!(
                err.sqlite_error_code(),
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
            ),
            "expected SQLITE_BUSY/LOCKED after probe, got {err:?}"
        );

        writer.execute_batch("ROLLBACK;").expect("rollback");
        assert_eq!(
            inspect_store_readability(home.path()),
            StoreReadability::Healthy
        );
    }

    #[test]
    fn inspect_store_readability_handles_live_wal_and_sidecar_anomalies() {
        // Live WAL with uncommitted + committed rows: readable, never immutable.
        let home = tempfile::tempdir().expect("tempdir");
        let db = home.path().join(STORE_FILE_NAME);
        let writer = Connection::open(&db).expect("open wal store");
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE items(id INTEGER PRIMARY KEY);
                 INSERT INTO items VALUES (1);
                 BEGIN IMMEDIATE;
                 INSERT INTO items VALUES (2);",
            )
            .expect("start active wal write");
        assert!(sibling_path(&db, "-wal").is_file());
        assert_eq!(
            inspect_store_readability(home.path()),
            StoreReadability::Healthy
        );
        writer.execute_batch("ROLLBACK;").expect("rollback");
        drop(writer);

        // Directory at coven.sqlite3 -> Unreadable.
        let dir_home = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir_home.path().join(STORE_FILE_NAME)).expect("dir at db path");
        assert_eq!(
            inspect_store_readability(dir_home.path()),
            StoreReadability::Diagnosed(StoreDiagnosticClass::Unreadable)
        );

        // Non-regular sidecar directory at coven.sqlite3-wal -> Unreadable.
        let sidecar_home = tempfile::tempdir().expect("tempdir");
        let sidecar_db = sidecar_home.path().join(STORE_FILE_NAME);
        {
            let conn = Connection::open(&sidecar_db).expect("open db");
            conn.execute_batch("CREATE TABLE t(id INTEGER);")
                .expect("init");
        }
        fs::create_dir(sibling_path(&sidecar_db, "-wal")).expect("dir at wal path");
        assert_eq!(
            inspect_store_readability(sidecar_home.path()),
            StoreReadability::Diagnosed(StoreDiagnosticClass::Unreadable)
        );
    }

    #[cfg(unix)]
    #[test]
    fn inspect_store_readability_and_path_classifier_detect_permission_denied() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses mode 0000 in POSIX access(2)/open(2).
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let home = tempfile::tempdir().expect("tempdir");
        let db = home.path().join(STORE_FILE_NAME);
        {
            let conn = Connection::open(&db).expect("open db");
            conn.execute_batch("CREATE TABLE t(id INTEGER);")
                .expect("init");
        }
        let before_hash = sha256_bytes(&fs::read(&db).expect("read db"));
        fs::set_permissions(&db, fs::Permissions::from_mode(0o000)).expect("chmod 000");

        let inspected = inspect_store_readability(home.path());
        let refined = classify_store_error_for_path(
            &db,
            &sqlite_failure(ErrorCode::CannotOpen, "unable to open database file"),
            true,
        );

        // Restore permissions before asserting so tempdir cleanup always succeeds.
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).expect("restore mode");

        assert_eq!(
            inspected,
            StoreReadability::Diagnosed(StoreDiagnosticClass::PermissionDenied)
        );
        assert_eq!(refined, Some(StoreDiagnosticClass::PermissionDenied));
        assert_eq!(sha256_bytes(&fs::read(&db).expect("read db")), before_hash);
    }

    #[cfg(unix)]
    #[test]
    fn inspect_store_readability_rejects_symlinks_resolves_parent_alias_and_checks_sidecar_permissions(
    ) {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let temp = tempfile::tempdir().expect("tempdir");
        let real_home = temp.path().join("real-home");
        fs::create_dir(&real_home).expect("create real home");
        let real_db = real_home.join(STORE_FILE_NAME);
        {
            let conn = Connection::open(&real_db).expect("open real db");
            conn.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t(id INTEGER);")
                .expect("init real db");
        }

        // Symlinked parent directory alias (like `/var` -> `/private/var`) must
        // still succeed while leaving the closed WAL store closed.
        let alias_home = temp.path().join("alias-home");
        symlink(&real_home, &alias_home).expect("symlink parent dir");
        assert_eq!(
            inspect_store_readability(&alias_home),
            StoreReadability::Healthy
        );
        assert_eq!(fs::read_dir(&real_home).expect("read_dir").count(), 1);

        // Symlinked database file leaf must be refused as Unreadable.
        let leaf_symlink_home = temp.path().join("leaf-symlink-home");
        fs::create_dir(&leaf_symlink_home).expect("create leaf symlink home");
        symlink(&real_db, leaf_symlink_home.join(STORE_FILE_NAME)).expect("symlink db leaf");
        assert_eq!(
            inspect_store_readability(&leaf_symlink_home),
            StoreReadability::Diagnosed(StoreDiagnosticClass::Unreadable)
        );

        // Symlinked `-wal` sidecar must be refused as Unreadable.
        let wal_symlink_home = temp.path().join("wal-symlink-home");
        fs::create_dir(&wal_symlink_home).expect("create wal symlink home");
        let wal_target = temp.path().join("external-wal");
        fs::write(&wal_target, b"synthetic").expect("write target");
        let wal_db = wal_symlink_home.join(STORE_FILE_NAME);
        {
            let conn = Connection::open(&wal_db).expect("open db");
            conn.execute_batch("CREATE TABLE t(id INTEGER);")
                .expect("init");
        }
        symlink(&wal_target, sibling_path(&wal_db, "-wal")).expect("symlink wal");
        assert_eq!(
            inspect_store_readability(&wal_symlink_home),
            StoreReadability::Diagnosed(StoreDiagnosticClass::Unreadable)
        );

        // Unreadable `-wal` sidecar (`chmod 000`) reports PermissionDenied.
        if unsafe { libc::geteuid() } != 0 {
            let perm_wal_home = temp.path().join("perm-wal-home");
            fs::create_dir(&perm_wal_home).expect("create perm wal home");
            let perm_db = perm_wal_home.join(STORE_FILE_NAME);
            {
                let conn = Connection::open(&perm_db).expect("open db");
                conn.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t(id INTEGER);")
                    .expect("init");
            }
            let wal_sidecar = sibling_path(&perm_db, "-wal");
            fs::write(&wal_sidecar, b"").expect("create wal sidecar");
            fs::set_permissions(&wal_sidecar, fs::Permissions::from_mode(0o000))
                .expect("chmod 000 wal");
            let inspected = inspect_store_readability(&perm_wal_home);
            fs::set_permissions(&wal_sidecar, fs::Permissions::from_mode(0o600))
                .expect("restore wal mode");
            assert_eq!(
                inspected,
                StoreReadability::Diagnosed(StoreDiagnosticClass::PermissionDenied)
            );
        }
    }

    #[test]
    fn inspect_store_readability_never_misclassifies_hot_rollback_journal_as_corrupt() {
        let home = tempfile::tempdir().expect("tempdir");
        let db = home.path().join(STORE_FILE_NAME);
        {
            let conn = Connection::open(&db).expect("open rollback db");
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE; CREATE TABLE items(id INTEGER PRIMARY KEY);",
            )
            .expect("init rollback db");
        }
        // Simulate a non-empty rollback journal present beside a healthy DB.
        let journal = sibling_path(&db, "-journal");
        fs::write(&journal, vec![0_u8; 512]).expect("write hot journal fixture");
        let journal_hash = sha256_bytes(&fs::read(&journal).expect("read journal"));
        let db_hash = sha256_bytes(&fs::read(&db).expect("read db"));

        let inspected = inspect_store_readability(home.path());
        assert!(
            matches!(
                inspected,
                StoreReadability::Healthy | StoreReadability::Diagnosed(StoreDiagnosticClass::Busy)
            ),
            "hot rollback journal must never report corruption or permission denied: {inspected:?}"
        );
        assert_eq!(sha256_bytes(&fs::read(&db).expect("read db")), db_hash);
        assert_eq!(
            sha256_bytes(&fs::read(&journal).expect("read journal")),
            journal_hash
        );
    }
}
