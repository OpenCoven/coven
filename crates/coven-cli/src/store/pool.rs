//! Daemon-owned SQLite connection pool for warm read-only queries and
//! serialized short write transactions.
//!
//! Opening a fresh SQLite handle on every HTTP request reparses `sqlite_master`,
//! starts with a cold page cache, and (for writable connections) runs PRAGMAs,
//! schema lookups, and per-connection TEMP trigger DDL. Keeping a bounded pool
//! of warm read-only connections and one reusable checked writable connection
//! eliminates that per-request overhead while preserving every file-identity,
//! permission, WAL-freshness, and autocommit invariant.

use anyhow::{bail, ensure, Context, Result};
use parking_lot::{FairMutex, Mutex};
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_READ_CONNECTIONS: usize = 16;
const DEFAULT_WRITE_BUDGET: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct StorePool {
    observer: Mutex<Option<RevisionObserver>>,
    readers: Mutex<Vec<(PathBuf, Connection)>>,
    writer: FairMutex<Option<(PathBuf, Connection)>>,
}

// SQLite data_version is comparable only on the same connection. This
// dedicated read-only handle never performs writes or holds a transaction.
struct RevisionObserver {
    path: PathBuf,
    conn: Connection,
    generation: uuid::Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StoreRevision {
    generation: uuid::Uuid,
    version: i64,
}

impl StorePool {
    /// Never open and close the database or shared-memory file outside
    /// SQLite. On POSIX, closing even a different file descriptor can drop
    /// this process's SQLite locks and let another process unlink a live WAL.
    pub(crate) fn revision(&self, path: &Path) -> Option<StoreRevision> {
        // Under contention, let the caller take the normal query path.
        let mut slot = self.observer.try_lock()?;
        let observer = match slot.take() {
            Some(old)
                if old.path == path
                    && validate_reusable_connection(&old.conn, path, true).ok()? =>
            {
                old
            }
            _ => {
                let conn = super::open_existing_store_read_only(path).ok()??;
                conn.busy_timeout(Duration::ZERO).ok()?;
                RevisionObserver {
                    path: path.to_owned(),
                    conn,
                    generation: uuid::Uuid::new_v4(),
                }
            }
        };
        let version = observer
            .conn
            .query_row("PRAGMA main.data_version", [], |row| row.get(0))
            .ok()?;
        let revision = StoreRevision {
            generation: observer.generation,
            version,
        };
        *slot = Some(observer);
        Some(revision)
    }

    /// Run a read-only query against a warm pooled connection for `path`.
    ///
    /// Cold (uninitialized) stores fall back to `open_store` once so first-open
    /// schema initialization still succeeds, and that writable connection is
    /// never placed in the read pool. Every pooled connection is returned only
    /// when `is_autocommit()` and `is_readonly("main")` hold, so idle handles
    /// never pin old WAL snapshots and always observe the latest commits.
    pub(crate) fn with_read_connection<T>(
        &self,
        path: &Path,
        read: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        if !super::store_was_initialized(path) {
            let mut conn = super::open_store(path)?;
            return read(&mut conn);
        }

        let mut conn = match self.pop_reader(path) {
            Some(conn) if validate_reusable_connection(&conn, path, true)? => conn,
            _ => super::open_event_page(path)?,
        };

        let result = read(&mut conn);
        if result.is_ok() && conn.is_autocommit() && conn.is_readonly("main").unwrap_or(false) {
            self.return_reader(path, conn);
        }
        result
    }

    /// Run a short writable operation against one reusable checked connection.
    ///
    /// Takes ownership of the connection before calling `write`, so errors,
    /// panics, or unfinished transactions automatically discard the handle
    /// instead of lending another request a tainted transaction state.
    pub(crate) fn with_write_connection<T>(
        &self,
        path: &Path,
        write: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        self.with_write_budget(path, DEFAULT_WRITE_BUDGET, write)
    }

    fn with_write_budget<T>(
        &self,
        path: &Path,
        budget: Duration,
        write: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let started = Instant::now();
        let mut slot = self
            .writer
            .try_lock_for(budget)
            .context("timed out waiting for store write connection")?;
        let mut conn = match slot.take() {
            Some((previous, conn))
                if previous == path && validate_reusable_connection(&conn, path, false)? =>
            {
                conn
            }
            _ => super::open_store(path)?,
        };
        let remaining = budget
            .checked_sub(started.elapsed())
            .context("timed out opening store write connection")?;
        conn.busy_timeout(remaining)?;
        let result = write(&mut conn)?;
        ensure!(conn.is_autocommit(), "unfinished store write transaction");
        *slot = Some((path.to_owned(), conn));
        Ok(result)
    }

    /// Drop all idle pooled connections (for example before `VACUUM`).
    pub(crate) fn clear(&self) {
        self.observer.lock().take();
        self.readers.lock().clear();
        self.writer.lock().take();
    }

    fn pop_reader(&self, path: &Path) -> Option<Connection> {
        let mut readers = self.readers.lock();
        let index = readers.iter().rposition(|(cached, _)| cached == path)?;
        Some(readers.swap_remove(index).1)
    }

    fn return_reader(&self, path: &Path, conn: Connection) {
        let mut readers = self.readers.lock();
        if readers.len() < MAX_READ_CONNECTIONS {
            readers.push((path.to_owned(), conn));
        }
    }
}

/// Confirm that a pooled connection still refers to the live, private store
/// file at `path` and is not stuck inside an open transaction.
///
/// Missing or unpermitted store paths fail closed (`Err`). Replaced files
/// (`HasMoved != 0`) or dirty handles return `Ok(false)` so the caller discards
/// the handle and opens a fresh connection to the current file.
fn validate_reusable_connection(
    conn: &Connection,
    path: &Path,
    expect_readonly: bool,
) -> Result<bool> {
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        super::ensure_private_store_directory(parent)?;
    }
    if !super::existing_store_file_present(path)? {
        bail!("store disappeared at {}", path.display());
    }
    if !conn.is_autocommit() {
        return Ok(false);
    }
    if expect_readonly && !conn.is_readonly("main")? {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        let mut moved = -1;
        conn.file_control(
            rusqlite::DEFAULT_NAME,
            rusqlite::FileControl::HasMoved(&mut moved),
        )?;
        if moved != 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_falls_back_without_creating_a_store_or_blocking_reads() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let pool = StorePool::default();
        assert!(pool.revision(&path).is_none());
        assert!(!path.exists());

        drop(super::super::open_store(&path)?);
        let initial = pool.revision(&path).expect("first observer");
        assert_eq!(pool.revision(&path), Some(initial));
        {
            let guard = pool.observer.lock();
            let conn = &guard.as_ref().expect("observer retained").conn;
            assert!(conn.is_readonly("main")?);
            assert!(conn.is_autocommit());
            assert!(pool.revision(&path).is_none());
            pool.with_read_connection(&path, |reader| {
                let count: i64 =
                    reader.query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))?;
                assert_eq!(count, 0);
                Ok(())
            })?;
            // An unfinished transaction must never pin later reads to an old snapshot.
            conn.execute_batch("BEGIN")?;
        }
        let fresh = pool.revision(&path).expect("discard dirty handle");
        assert_ne!(fresh.generation, initial.generation);
        assert!(pool
            .revision(&home.path().join("missing.sqlite3"))
            .is_none());
        assert!(pool.observer.lock().is_none());
        let reopened = pool.revision(&path).expect("reopen");
        assert_ne!(reopened.generation, fresh.generation);
        pool.clear();
        assert!(pool.observer.lock().is_none());
        assert_ne!(
            pool.revision(&path).expect("after clear").generation,
            reopened.generation
        );
        Ok(())
    }

    #[test]
    fn observer_sees_commits_but_ignores_uncommitted_and_rolled_back_rows() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let pool = StorePool::default();
        let writer = super::super::open_store(&path)?;
        writer.execute_batch("CREATE TABLE probe(n INTEGER)")?;
        let before = pool.revision(&path).expect("before transaction");
        writer.execute_batch("BEGIN; INSERT INTO probe VALUES (1)")?;
        assert_eq!(pool.revision(&path), Some(before));
        writer.execute_batch("ROLLBACK")?;
        assert_eq!(pool.revision(&path), Some(before));
        writer.execute("INSERT INTO probe VALUES (2)", [])?;
        let after = pool.revision(&path).expect("after commit");
        assert_eq!(after.generation, before.generation);
        assert_ne!(after.version, before.version);
        Ok(())
    }

    #[test]
    fn read_pool_enforces_read_only_and_sees_fresh_wal_commits() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let _init = super::super::open_store(&path)?;
        drop(_init);

        let pool = StorePool::default();
        pool.with_read_connection(&path, |conn| {
            assert!(conn.is_readonly("main")?);
            assert!(conn.execute_batch("CREATE TABLE nope(x)").is_err());
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
            assert_eq!(count, 0);
            Ok(())
        })?;
        assert_eq!(pool.readers.lock().len(), 1);

        // Commit a new row from a separate writer and confirm the reused pooled
        // reader observes it immediately with no stale WAL snapshot.
        pool.with_write_connection(&path, |conn| {
            conn.execute(
                "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                 VALUES ('s-1', '/tmp', 'codex', 'title', 'running', '2026-05-01T00:00:00Z', '2026-05-01T00:00:00Z')",
                [],
            )?;
            Ok(())
        })?;

        pool.with_read_connection(&path, |conn| {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
            assert_eq!(count, 1);
            Ok(())
        })?;
        assert_eq!(pool.readers.lock().len(), 1);
        Ok(())
    }

    #[test]
    fn read_pool_discards_on_error_and_respects_clear() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let _init = super::super::open_store(&path)?;
        drop(_init);

        let pool = StorePool::default();
        pool.with_read_connection(&path, |_| Ok(()))?;
        assert_eq!(pool.readers.lock().len(), 1);

        let err: Result<()> = pool.with_read_connection(&path, |_| bail!("injected read failure"));
        assert!(err.is_err());
        assert_eq!(pool.readers.lock().len(), 0);

        pool.with_read_connection(&path, |_| Ok(()))?;
        pool.with_write_connection(&path, |_| Ok(()))?;
        assert_eq!(pool.readers.lock().len(), 1);
        assert!(pool.writer.lock().is_some());

        pool.clear();
        assert_eq!(pool.readers.lock().len(), 0);
        assert!(pool.writer.lock().is_none());
        Ok(())
    }

    #[test]
    fn write_pool_rejects_uncommitted_success_and_bounds_wait() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let pool = StorePool::default();

        let result = pool.with_write_connection(&path, |conn| {
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE uncommitted(value)")?;
            Ok(())
        });
        assert!(result.is_err());
        assert!(pool.writer.lock().is_none());

        let _held = pool.writer.lock();
        let timed_out: Result<()> = pool.with_write_budget(&path, Duration::ZERO, |_| {
            panic!("timed-out waiter must not run")
        });
        assert!(timed_out.is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn read_pool_reopens_when_store_file_is_replaced() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let replacement = home.path().join("replacement.sqlite3");

        {
            let conn = super::super::open_store(&path)?;
            conn.execute(
                "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                 VALUES ('old', '/tmp', 'codex', 'old', 'running', '2026-05-01T00:00:00Z', '2026-05-01T00:00:00Z')",
                [],
            )?;
        }
        {
            let conn = super::super::open_store(&replacement)?;
            conn.execute(
                "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                 VALUES ('new', '/tmp', 'codex', 'new', 'running', '2026-05-01T00:00:00Z', '2026-05-01T00:00:00Z')",
                [],
            )?;
        }

        let pool = StorePool::default();
        let first_id: String = pool.with_read_connection(&path, |conn| {
            Ok(conn.query_row("SELECT id FROM sessions LIMIT 1", [], |row| row.get(0))?)
        })?;
        assert_eq!(first_id, "old");
        let old_revision = pool.revision(&path).expect("original observer");

        std::fs::rename(&replacement, &path)?;
        let second_id: String = pool.with_read_connection(&path, |conn| {
            Ok(conn.query_row("SELECT id FROM sessions LIMIT 1", [], |row| row.get(0))?)
        })?;
        assert_eq!(second_id, "new");
        assert_ne!(
            old_revision.generation,
            pool.revision(&path)
                .expect("replacement observer")
                .generation
        );
        Ok(())
    }
}
