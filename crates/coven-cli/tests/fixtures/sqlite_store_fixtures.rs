use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

pub const STORE_FILE_NAME: &str = "coven.sqlite3";

pub fn sha256_file(path: &Path) -> Result<[u8; 32]> {
    let bytes = fs::read(path).with_context(|| format!("read {} for digest", path.display()))?;
    Ok(Sha256::digest(&bytes).into())
}

/// Exclusive creation of a 4,096-byte synthetic non-SQLite store file matching
/// the issue #2325 reproduction fixture. Never overwrites an existing file.
pub fn create_synthetic_unreadable_store(home: &Path) -> Result<PathBuf> {
    let path = home.join(STORE_FILE_NAME);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| format!("exclusively create {}", path.display()))?;
    file.write_all(&[b'A'; 4096])
        .with_context(|| format!("write synthetic unreadable bytes to {}", path.display()))?;
    file.sync_all()?;
    Ok(path)
}

/// Creates a store whose 100-byte SQLite header is valid while its root schema
/// B-tree page header is corrupted so SQLite returns `SQLITE_CORRUPT` (11).
pub fn create_corrupt_sqlite_store(home: &Path, private_marker: &str) -> Result<PathBuf> {
    let path = home.join(STORE_FILE_NAME);
    let conn = Connection::open(&path)?;
    conn.execute(
        "CREATE TABLE synthetic_private_rows(secret TEXT NOT NULL)",
        [],
    )?;
    conn.execute(
        "INSERT INTO synthetic_private_rows(secret) VALUES (?1)",
        [private_marker],
    )?;
    conn.close().map_err(|(_, err)| err)?;
    let mut bytes = fs::read(&path)?;
    anyhow::ensure!(
        bytes.len() >= 108,
        "expected full SQLite page for corruption fixture"
    );
    bytes[100] = 0xFF;
    bytes[101] = 0xFF;
    fs::write(&path, bytes)?;
    Ok(path)
}

pub fn create_healthy_rollback_store(home: &Path, private_marker: &str) -> Result<PathBuf> {
    let path = home.join(STORE_FILE_NAME);
    let conn = Connection::open(&path)?;
    conn.execute_batch("PRAGMA journal_mode = DELETE;")?;
    conn.execute(
        "CREATE TABLE synthetic_private_rows(secret TEXT NOT NULL)",
        [],
    )?;
    conn.execute(
        "INSERT INTO synthetic_private_rows(secret) VALUES (?1)",
        [private_marker],
    )?;
    conn.close().map_err(|(_, err)| err)?;
    Ok(path)
}

pub fn create_healthy_wal_store(home: &Path, private_marker: &str) -> Result<PathBuf> {
    let path = home.join(STORE_FILE_NAME);
    let conn = Connection::open(&path)?;
    conn.execute_batch("PRAGMA journal_mode = WAL;")?;
    conn.execute(
        "CREATE TABLE synthetic_private_rows(secret TEXT NOT NULL)",
        [],
    )?;
    conn.execute(
        "INSERT INTO synthetic_private_rows(secret) VALUES (?1)",
        [private_marker],
    )?;
    conn.close().map_err(|(_, err)| err)?;
    Ok(path)
}

pub fn assert_sqlite_integrity_ok(path: &Path) -> Result<()> {
    let conn = Connection::open(path)?;
    let verdict: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    anyhow::ensure!(
        verdict == "ok",
        "SQLite integrity check failed for {}: {verdict}",
        path.display()
    );
    Ok(())
}

#[cfg(unix)]
pub struct PermissionRestoreGuard {
    path: PathBuf,
    restore_mode: u32,
}

#[cfg(unix)]
impl PermissionRestoreGuard {
    pub fn restrict(path: PathBuf, mode: u32, restore_mode: u32) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        Ok(Self { path, restore_mode })
    }
}

#[cfg(unix)]
impl Drop for PermissionRestoreGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.restore_mode));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{ErrorCode, OpenFlags};
    use std::time::Duration;

    #[test]
    fn store_fixtures_produce_expected_deterministic_sqlite_codes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let notadb_home = dir.path().join("notadb");
        let corrupt_home = dir.path().join("corrupt");
        let rollback_home = dir.path().join("rollback");
        let wal_home = dir.path().join("wal");
        for home in [&notadb_home, &corrupt_home, &rollback_home, &wal_home] {
            fs::create_dir(home)?;
        }

        let notadb = create_synthetic_unreadable_store(&notadb_home)?;
        assert_eq!(fs::metadata(&notadb)?.len(), 4096);
        let notadb_digest = sha256_file(&notadb)?;
        let conn = Connection::open_with_flags(&notadb, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let err = conn
            .query_row("SELECT count(*) FROM main.sqlite_schema", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect_err("synthetic unreadable store must fail schema read");
        assert_eq!(err.sqlite_error_code(), Some(ErrorCode::NotADatabase));
        drop(conn);
        assert_eq!(sha256_file(&notadb)?, notadb_digest);

        let corrupt = create_corrupt_sqlite_store(&corrupt_home, "private-corrupt-row")?;
        let corrupt_conn = Connection::open_with_flags(&corrupt, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let corrupt_err = corrupt_conn
            .query_row("SELECT count(*) FROM main.sqlite_schema", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect_err("corrupt store must fail schema read");
        assert_eq!(
            corrupt_err.sqlite_error_code(),
            Some(ErrorCode::DatabaseCorrupt)
        );

        let rollback = create_healthy_rollback_store(&rollback_home, "private-rollback-row")?;
        assert_sqlite_integrity_ok(&rollback)?;
        let writer = Connection::open(&rollback)?;
        writer.execute_batch("BEGIN EXCLUSIVE;")?;
        let reader = Connection::open_with_flags(&rollback, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        reader.busy_timeout(Duration::from_millis(50))?;
        let busy_err = reader
            .query_row("SELECT count(*) FROM main.sqlite_schema", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect_err("exclusive lock must produce SQLITE_BUSY");
        assert_eq!(busy_err.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
        writer.execute_batch("ROLLBACK;")?;

        let wal = create_healthy_wal_store(&wal_home, "private-wal-row")?;
        assert_sqlite_integrity_ok(&wal)?;
        assert_eq!(fs::read_dir(&wal_home)?.count(), 1);

        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            let guard = PermissionRestoreGuard::restrict(wal.clone(), 0o000, 0o600)?;
            let err = Connection::open_with_flags(&wal, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect_err("chmod 000 store must fail to open");
            assert_eq!(err.sqlite_error_code(), Some(ErrorCode::CannotOpen));
            drop(guard);
            assert_sqlite_integrity_ok(&wal)?;
        }
        Ok(())
    }
}
