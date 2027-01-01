//! A local support report, never authorization to write or migrate a store.
use std::{
    fs,
    io::ErrorKind,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::Result;
use coven_client::{ClientError, DaemonClient, DaemonEndpoint};
use coven_threads_core::{
    WARD_AUDIT_SCHEMA_STATE_CURRENT_V020, WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    WARD_AUDIT_SCHEMA_STATE_LEGACY_V013, WARD_AUDIT_SCHEMA_STATE_MISSING,
};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::{json, Value};

use crate::{daemon, engine, store, STORE_FILE_NAME};

pub(crate) fn run() -> Result<()> {
    let home = crate::coven_home_dir()?;
    let report = report(&home);
    println!("{report}");
    Ok(())
}

fn report(home: &Path) -> Value {
    let installed = engine::resolve().map(|resolved| {
        engine::engine_version_until(&resolved.path, Instant::now() + Duration::from_secs(2))
            .map(|(a, b, c)| format!("{a}.{b}.{c}"))
            .unwrap_or_else(|_| "unknown".to_owned())
    });
    json!({
        "format": "coven.runtime.compatibility.v1",
        "cli": env!("COVEN_VERSION_DESC"),
        "engine": {"installed": installed, "pinned": engine::pinned_version()},
        "daemon": daemon_report(home),
        "expectedProtocol": coven_client::PROTOCOL_VERSION,
        "wardAudit": audit_report(&home.join(STORE_FILE_NAME)),
    })
}

fn daemon_report(home: &Path) -> Value {
    let result =
        DaemonEndpoint::discover(home).and_then(|endpoint| DaemonClient::new(endpoint).health());
    match result {
        Ok(health) => {
            // Do not echo arbitrary strings supplied by the peer.
            let version = health.coven_version;
            let safe = version.len() <= 64
                && version
                    .bytes()
                    .all(|c| c.is_ascii_digit() || b"v.".contains(&c));
            json!({"state":"negotiated","protocol":health.api_version,"version":safe.then_some(version)})
        }
        Err(ClientError::ProtocolVersion { .. } | ClientError::StructuredErrorsUnavailable) => {
            json!({"state":"incompatible"})
        }
        Err(ClientError::Discovery(_) | ClientError::Io { .. })
            if matches!(daemon::read_status(home), Ok(None))
                && matches!(fs::symlink_metadata(home.join("coven.sock")), Err(e) if e.kind()==ErrorKind::NotFound) =>
        {
            json!({"state":"not_observed"})
        }
        Err(_) => json!({"state":"unverified"}),
    }
}

/// Structured read-only Ward audit schema classification shared by
/// `coven doctor --compatibility --json` and `coven bootstrap --json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AuditSchemaStatus {
    pub state: &'static str,
    pub code: &'static str,
    pub version: Option<&'static str>,
}

impl AuditSchemaStatus {
    const fn new(state: &'static str, code: &'static str, version: Option<&'static str>) -> Self {
        Self {
            state,
            code,
            version,
        }
    }
}

pub(crate) fn inspect_audit_schema_status(path: &Path) -> AuditSchemaStatus {
    match inspect(path) {
        Ok(status) => status,
        Err(error) => {
            let code = error
                .downcast_ref::<rusqlite::Error>()
                .and_then(|e| e.sqlite_error_code());
            match code {
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
                    AuditSchemaStatus::new("busy", "WARD_AUDIT_SCHEMA_STATE_BUSY", None)
                }
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
                    AuditSchemaStatus::new("damaged", "WARD_AUDIT_SCHEMA_STATE_DAMAGED", None)
                }
                _ if error.downcast_ref::<std::io::Error>().is_some() => {
                    AuditSchemaStatus::new("unverified", "WARD_AUDIT_SCHEMA_STATE_UNVERIFIED", None)
                }
                _ if error.downcast_ref::<rusqlite::Error>().is_none() => AuditSchemaStatus::new(
                    "inconsistent",
                    "WARD_AUDIT_SCHEMA_STATE_INCONSISTENT",
                    None,
                ),
                _ => {
                    AuditSchemaStatus::new("unverified", "WARD_AUDIT_SCHEMA_STATE_UNVERIFIED", None)
                }
            }
        }
    }
}

fn audit_report(path: &Path) -> Value {
    let status = inspect_audit_schema_status(path);
    match status.version {
        Some(version) => json!({"state": status.state, "version": version}),
        None => json!({"state": status.state}),
    }
}

fn inspect(path: &Path) -> Result<AuditSchemaStatus> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(AuditSchemaStatus::new(
                "absent",
                "WARD_AUDIT_SCHEMA_STATE_ABSENT",
                None,
            ))
        }
        Ok(info) if info.is_file() && info.len() > 0 => (),
        _ => {
            return Ok(AuditSchemaStatus::new(
                "unverified",
                "WARD_AUDIT_SCHEMA_STATE_UNVERIFIED",
                None,
            ))
        }
    }
    // The standard store opener also changes permissions. This probe must not.
    // SQLite NOFOLLOW checks every path component. Resolve directory aliases
    // such as /var on macOS, but never follow a substituted database leaf.
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(AuditSchemaStatus::new(
            "unverified",
            "WARD_AUDIT_SCHEMA_STATE_UNVERIFIED",
            None,
        ));
    };
    let Ok(parent) = parent.canonicalize() else {
        return Ok(AuditSchemaStatus::new(
            "unverified",
            "WARD_AUDIT_SCHEMA_STATE_UNVERIFIED",
            None,
        ));
    };
    let path = parent.join(name);
    inspect_snapshot(&path)
}

// SQLite can create -wal and -shm even with SQLITE_OPEN_READONLY. Give
// WAL databases a private scratch directory. Copy the WAL too: ignoring
// committed, uncheckpointed frames could report a stale schema.
fn sibling(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn stamp(path: &Path) -> std::io::Result<Option<(u64, std::time::SystemTime)>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(Some((m.len(), m.modified()?))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        _ => Err(ErrorKind::InvalidInput.into()),
    }
}

fn source(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

fn inspect_snapshot(path: &Path) -> Result<AuditSchemaStatus> {
    use std::io::{Read, Seek};
    let wal = sibling(path, "-wal");
    let journal = sibling(path, "-journal");
    if stamp(&journal)?.is_some_and(|(len, _)| len > 0) {
        return Ok(AuditSchemaStatus::new(
            "journal_present",
            "WARD_AUDIT_SCHEMA_STATE_JOURNAL_PRESENT",
            None,
        ));
    }
    let before = [stamp(path)?, stamp(&wal)?];
    let mut db = source(path)?;
    let mut header = [0; 20];
    if db.read_exact(&mut header).is_err() || header[18..] != [2, 2] {
        return inspect_connection(path);
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix("coven-audit-probe-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let scratch = builder.tempdir()?;
    let snapshot = scratch.path().canonicalize()?.join(STORE_FILE_NAME);
    db.rewind()?;
    let mut budget = 1024 * 1024 * 1024_u64;
    for (i, original) in [path, &wal].into_iter().enumerate() {
        if let Some((size, _)) = before[i] {
            if size > budget {
                return Ok(AuditSchemaStatus::new(
                    "snapshot_limit",
                    "WARD_AUDIT_SCHEMA_STATE_SNAPSHOT_LIMIT",
                    None,
                ));
            }
            budget -= size;
            let input = if i == 0 {
                db.try_clone()?
            } else {
                source(original)?
            };
            let name = if i == 0 {
                snapshot.clone()
            } else {
                sibling(&snapshot, "-wal")
            };
            let mut output = fs::File::create_new(name)?;
            if std::io::copy(&mut input.take(size), &mut output)? != size {
                return Ok(AuditSchemaStatus::new(
                    "busy",
                    "WARD_AUDIT_SCHEMA_STATE_BUSY",
                    None,
                ));
            }
        }
    }
    if before != [stamp(path)?, stamp(&wal)?] || stamp(&journal)?.is_some_and(|(len, _)| len > 0) {
        return Ok(AuditSchemaStatus::new(
            "busy",
            "WARD_AUDIT_SCHEMA_STATE_BUSY",
            None,
        ));
    }
    inspect_connection(&snapshot)
}

fn inspect_connection(path: &Path) -> Result<AuditSchemaStatus> {
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(Duration::from_millis(250))?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    let tx = conn.transaction()?;
    let fingerprint = store::inspect_audit_schema(&tx)?;
    Ok(match fingerprint.as_str() {
        WARD_AUDIT_SCHEMA_STATE_CURRENT_V030 => AuditSchemaStatus::new(
            "current",
            "WARD_AUDIT_SCHEMA_STATE_CURRENT_V030",
            Some("0.3.0"),
        ),
        WARD_AUDIT_SCHEMA_STATE_CURRENT_V020 => AuditSchemaStatus::new(
            "migration_required",
            "WARD_AUDIT_SCHEMA_STATE_CURRENT_V020",
            Some("0.2.0"),
        ),
        WARD_AUDIT_SCHEMA_STATE_LEGACY_V013 => AuditSchemaStatus::new(
            "migration_required",
            "WARD_AUDIT_SCHEMA_STATE_LEGACY_V013",
            Some("0.1.3"),
        ),
        WARD_AUDIT_SCHEMA_STATE_MISSING => {
            AuditSchemaStatus::new("missing_table", "WARD_AUDIT_SCHEMA_STATE_MISSING", None)
        }
        _ => AuditSchemaStatus::new("unknown", "WARD_AUDIT_SCHEMA_STATE_UNKNOWN", None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_unknown_damaged_and_busy_are_distinct() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(STORE_FILE_NAME);
        assert_eq!(audit_report(&path)["state"], "absent");
        assert!(!path.exists());
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE ward_audit(secret TEXT); INSERT INTO ward_audit VALUES('never print me')",
        )?;
        let before = fs::read(&path)?;
        assert_eq!(audit_report(&path), json!({"state":"unknown"}));
        conn.execute_batch("BEGIN EXCLUSIVE")?;
        assert_eq!(audit_report(&path)["state"], "busy");
        conn.execute_batch("ROLLBACK")?;
        drop(conn);
        assert!(before == fs::read(&path)?);
        fs::write(&path, b"not a sqlite database")?;
        assert_eq!(audit_report(&path)["state"], "damaged");
        Ok(())
    }

    #[test]
    fn current_and_migratable_stores_are_not_rewritten() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(STORE_FILE_NAME);
        let conn = Connection::open(&path)?;
        conn.execute_batch(coven_threads_core::WARD_AUDIT_SCHEMA_SQL)?;
        let before = fs::read(&path)?;
        assert_eq!(
            audit_report(&path),
            json!({"state":"current","version":"0.3.0"})
        );
        assert!(before == fs::read(&path)?);
        conn.execute_batch(coven_threads_core::WARD_AUDIT_ROLLBACK_V030_SQL)?;
        let before = fs::read(&path)?;
        assert_eq!(
            audit_report(&path),
            json!({"state":"migration_required","version":"0.2.0"})
        );
        assert!(before == fs::read(&path)?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn resolves_directory_aliases_but_never_a_database_symlink() -> Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let path = root.path().join(STORE_FILE_NAME);
        let conn = Connection::open(&path)?;
        conn.execute_batch(coven_threads_core::WARD_AUDIT_SCHEMA_SQL)?;
        let alias = root.path().join("alias");
        symlink(root.path(), &alias)?;
        assert_eq!(
            audit_report(&alias.join(STORE_FILE_NAME))["state"],
            "current"
        );
        let leaf = root.path().join("other.sqlite3");
        symlink(&path, &leaf)?;
        assert_eq!(audit_report(&leaf)["state"], "unverified");
        Ok(())
    }

    #[test]
    fn wal_frames_are_visible_and_closed_stores_stay_closed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(STORE_FILE_NAME);
        let conn = Connection::open(&path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")?;
        conn.execute_batch(coven_threads_core::WARD_AUDIT_SCHEMA_SQL)?;
        assert!(sibling(&path, "-wal").is_file());
        assert_eq!(audit_report(&path)["state"], "current");
        drop(conn);
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        assert_eq!(audit_report(&path)["state"], "current");
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn orphaned_references_never_report_current() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(STORE_FILE_NAME);
        let conn = Connection::open(&path)?;
        conn.execute_batch(coven_threads_core::WARD_AUDIT_SCHEMA_SQL)?;
        conn.execute_batch("PRAGMA foreign_keys=OFF; CREATE TABLE orphan(id INTEGER REFERENCES ward_audit(id)); INSERT INTO orphan VALUES(42)")?;
        assert_eq!(audit_report(&path)["state"], "inconsistent");
        Ok(())
    }

    #[test]
    fn structured_status_reports_exact_codes_for_current_and_legacy_schemas() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(STORE_FILE_NAME);
        assert_eq!(
            inspect_audit_schema_status(&path),
            AuditSchemaStatus::new("absent", "WARD_AUDIT_SCHEMA_STATE_ABSENT", None)
        );
        let conn = Connection::open(&path)?;
        conn.execute_batch(coven_threads_core::WARD_AUDIT_SCHEMA_SQL)?;
        assert_eq!(
            inspect_audit_schema_status(&path),
            AuditSchemaStatus::new(
                "current",
                "WARD_AUDIT_SCHEMA_STATE_CURRENT_V030",
                Some("0.3.0")
            )
        );
        conn.execute_batch(coven_threads_core::WARD_AUDIT_ROLLBACK_V030_SQL)?;
        assert_eq!(
            inspect_audit_schema_status(&path),
            AuditSchemaStatus::new(
                "migration_required",
                "WARD_AUDIT_SCHEMA_STATE_CURRENT_V020",
                Some("0.2.0")
            )
        );
        Ok(())
    }
}
