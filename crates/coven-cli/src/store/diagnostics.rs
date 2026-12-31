//! Typed SQLite store readability classifications for `coven doctor` and daemon
//! startup diagnostics.
//!
//! Every public diagnostic string in this module is fixed and static so
//! filesystem paths, row contents, table names, secrets, and raw SQLite error
//! messages can never leak into recovery logs, CLI error context, or doctor
//! JSON output.

use std::fmt;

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
#[cfg_attr(not(test), allow(dead_code))]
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

#[cfg_attr(not(test), allow(dead_code))]
impl StoreDiagnosticClass {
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
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreReadability {
    Healthy,
    Missing,
    Diagnosed(StoreDiagnosticClass),
}

#[cfg_attr(not(test), allow(dead_code))]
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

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
            // Never suggest destructive deletion or reset in any guidance string.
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
        assert_eq!(StoreReadability::Healthy.doctor_hint(), None);

        assert!(!StoreReadability::Missing.is_blocking());
        assert_eq!(StoreReadability::Missing.doctor_status(), "pass");
        assert_eq!(StoreReadability::Missing.prose_marker(), "OK");
        assert_eq!(StoreReadability::Missing.doctor_hint(), None);

        let busy = StoreReadability::Diagnosed(StoreDiagnosticClass::Busy);
        assert!(!busy.is_blocking());
        assert_eq!(busy.doctor_status(), "warn");
        assert_eq!(busy.prose_marker(), "--");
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
            assert!(state
                .doctor_hint()
                .is_some_and(|hint| hint.contains("preserve coven.sqlite3")));
        }
    }
}
