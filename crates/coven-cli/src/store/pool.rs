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
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAX_READ_CONNECTIONS: usize = 16;
const DEFAULT_WRITE_BUDGET: Duration = Duration::from_secs(5);
const OBSERVER_BUSY_TIMEOUT: Duration = Duration::ZERO;

static NEXT_OBSERVER_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StoreRevision {
    observer_generation: u64,
    data_version: i64,
}

#[cfg(test)]
impl StoreRevision {
    pub(crate) fn observer_generation(self) -> u64 {
        self.observer_generation
    }

    pub(crate) fn data_version(self) -> i64 {
        self.data_version
    }
}

struct RevisionObserver {
    path: PathBuf,
    generation: u64,
    conn: Connection,
}

fn next_observer_generation() -> u64 {
    NEXT_OBSERVER_GENERATION.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default)]
pub(crate) struct StorePool {
    readers: Mutex<Vec<(PathBuf, Connection)>>,
    writer: FairMutex<Option<(PathBuf, Connection)>>,
    revision_observer: Mutex<Option<RevisionObserver>>,
}

impl StorePool {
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

    /// Observe SQLite's own commit revision for `path` using a single pooled
    /// read-only observer connection (`PRAGMA data_version`).
    ///
    /// Reading database state through SQLite instead of opening `.sqlite3`,
    /// `-wal`, or `-shm` files directly preserves POSIX `fcntl` advisory locks
    /// held by every other SQLite connection in this process. Returns `Ok(None)`
    /// when the store does not exist yet, the observer slot is already busy, or
    /// SQLite reports contention/error so callers fall through to a normal read.
    pub(crate) fn observe_store_revision(&self, path: &Path) -> Result<Option<StoreRevision>> {
        let Some(mut slot) = self.revision_observer.try_lock() else {
            return Ok(None);
        };
        let observer = match slot.take() {
            Some(observer)
                if observer.path == path
                    && validate_reusable_connection(&observer.conn, path, true)
                        .unwrap_or(false) =>
            {
                observer
            }
            _ => match open_revision_observer(path)? {
                Some(observer) => observer,
                None => return Ok(None),
            },
        };
        let data_version: i64 = match observer
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))
        {
            Ok(version) => version,
            Err(_) => return Ok(None),
        };
        if !observer.conn.is_autocommit() || !observer.conn.is_readonly("main").unwrap_or(false) {
            return Ok(None);
        }
        let revision = StoreRevision {
            observer_generation: observer.generation,
            data_version,
        };
        *slot = Some(observer);
        Ok(Some(revision))
    }

    /// Drop all idle pooled connections (for example before `VACUUM`).
    pub(crate) fn clear(&self) {
        self.readers.lock().clear();
        self.writer.lock().take();
        self.revision_observer.lock().take();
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

fn open_revision_observer(path: &Path) -> Result<Option<RevisionObserver>> {
    if !super::existing_store_file_present(path)? {
        return Ok(None);
    }
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        super::ensure_private_store_directory(parent)?;
    }
    let Some(conn) = super::open_existing_store_read_only(path)? else {
        return Ok(None);
    };
    conn.busy_timeout(OBSERVER_BUSY_TIMEOUT)?;
    if !validate_reusable_connection(&conn, path, true)? {
        return Ok(None);
    }
    Ok(Some(RevisionObserver {
        path: path.to_owned(),
        generation: next_observer_generation(),
        conn,
    }))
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

        std::fs::rename(&replacement, &path)?;
        let second_id: String = pool.with_read_connection(&path, |conn| {
            Ok(conn.query_row("SELECT id FROM sessions LIMIT 1", [], |row| row.get(0))?)
        })?;
        assert_eq!(second_id, "new");
        Ok(())
    }

    #[test]
    fn revision_observer_tracks_commits_with_read_only_connection() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let _init = super::super::open_store(&path)?;
        drop(_init);

        let pool = StorePool::default();
        let initial = pool
            .observe_store_revision(&path)?
            .expect("initialized store yields a revision");
        let unchanged = pool
            .observe_store_revision(&path)?
            .expect("repeated observation stays valid");
        assert_eq!(initial, unchanged);
        {
            let guard = pool.revision_observer.lock();
            let observer = guard.as_ref().expect("observer connection cached");
            assert!(observer.conn.is_readonly("main")?);
            assert!(observer.conn.execute_batch("CREATE TABLE nope(x)").is_err());
        }

        pool.with_write_connection(&path, |conn| {
            conn.execute(
                "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                 VALUES ('obs-1', '/tmp', 'codex', 'observer', 'running', '2026-05-01T00:00:00Z', '2026-05-01T00:00:00Z')",
                [],
            )?;
            Ok(())
        })?;

        let after_commit = pool
            .observe_store_revision(&path)?
            .expect("post-commit revision");
        assert_eq!(
            after_commit.observer_generation(),
            initial.observer_generation()
        );
        assert_ne!(after_commit.data_version(), initial.data_version());
        assert_ne!(after_commit, initial);
        assert_eq!(
            pool.observe_store_revision(&path)?,
            Some(after_commit),
            "subsequent unchanged observation keeps the post-commit revision"
        );
        Ok(())
    }

    #[test]
    fn revision_observer_handles_missing_store_and_busy_contention() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let pool = StorePool::default();

        assert_eq!(pool.observe_store_revision(&path)?, None);
        assert!(
            !path.exists(),
            "observing a missing store must never create the database file"
        );

        let writer = super::super::open_store(&path)?;
        let initial = pool
            .observe_store_revision(&path)?
            .expect("existing store yields revision");

        {
            let _held = pool.revision_observer.lock();
            assert_eq!(
                pool.observe_store_revision(&path)?,
                None,
                "busy observer slot must fall back immediately without blocking"
            );
        }
        assert_eq!(pool.observe_store_revision(&path)?, Some(initial));

        // Switch a cleared pool into rollback-journal mode and hold an
        // exclusive lock to confirm SQLITE_BUSY falls back immediately and
        // discards the observer slot.
        pool.clear();
        writer.execute_batch("PRAGMA journal_mode = DELETE;")?;
        let before_exclusive = pool
            .observe_store_revision(&path)?
            .expect("observer works in rollback-journal mode");
        assert!(before_exclusive.observer_generation() > initial.observer_generation());

        writer.execute_batch("BEGIN EXCLUSIVE;")?;
        assert_eq!(
            pool.observe_store_revision(&path)?,
            None,
            "exclusive writer lock must trigger immediate fallback"
        );
        assert!(
            pool.revision_observer.lock().is_none(),
            "busy error must discard the observer slot so a fresh generation opens later"
        );
        writer.execute_batch("ROLLBACK; PRAGMA journal_mode = WAL;")?;

        let reopened = pool
            .observe_store_revision(&path)?
            .expect("observer reopens after contention clears");
        assert!(
            reopened.observer_generation() > before_exclusive.observer_generation(),
            "reopened observer must receive a strictly newer generation"
        );
        Ok(())
    }

    #[test]
    fn revision_observer_recovers_from_dirty_transaction_and_clear() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let _init = super::super::open_store(&path)?;
        drop(_init);

        let pool = StorePool::default();
        let initial = pool
            .observe_store_revision(&path)?
            .expect("initial revision");

        {
            let guard = pool.revision_observer.lock();
            let observer = guard.as_ref().expect("observer present");
            observer.conn.execute_batch("BEGIN DEFERRED;")?;
            assert!(!observer.conn.is_autocommit());
        }

        let after_dirty = pool
            .observe_store_revision(&path)?
            .expect("dirty observer is replaced with a fresh connection");
        assert!(after_dirty.observer_generation() > initial.observer_generation());
        assert_ne!(after_dirty, initial);

        pool.clear();
        assert!(pool.revision_observer.lock().is_none());

        let after_clear = pool
            .observe_store_revision(&path)?
            .expect("observer reopens after pool clear");
        assert!(after_clear.observer_generation() > after_dirty.observer_generation());
        assert_ne!(after_clear, after_dirty);
        Ok(())
    }

    #[test]
    fn revision_observer_ignores_uncommitted_and_rolled_back_writes() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let writer = super::super::open_store(&path)?;
        let pool = StorePool::default();

        let baseline = pool
            .observe_store_revision(&path)?
            .expect("baseline revision");

        writer.execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
             VALUES ('uncommitted', '/tmp', 'codex', 'pending', 'running', '2026-05-01T00:00:00Z', '2026-05-01T00:00:00Z');",
        )?;
        assert_eq!(
            pool.observe_store_revision(&path)?,
            Some(baseline),
            "uncommitted write must not advance the observed store revision"
        );

        writer.execute_batch("ROLLBACK;")?;
        assert_eq!(
            pool.observe_store_revision(&path)?,
            Some(baseline),
            "rolled-back write must not advance the observed store revision"
        );

        writer.execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
             VALUES ('committed', '/tmp', 'codex', 'done', 'running', '2026-05-01T00:00:00Z', '2026-05-01T00:00:00Z');
             COMMIT;",
        )?;
        let committed = pool
            .observe_store_revision(&path)?
            .expect("committed revision");
        assert_eq!(
            committed.observer_generation(),
            baseline.observer_generation()
        );
        assert_ne!(committed.data_version(), baseline.data_version());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn revision_observer_reopens_on_replaced_store_and_rejects_symlinks() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let replacement = home.path().join("replacement.sqlite3");
        let target = home.path().join("symlink-target.sqlite3");

        drop(super::super::open_store(&path)?);
        drop(super::super::open_store(&replacement)?);
        drop(super::super::open_store(&target)?);

        let pool = StorePool::default();
        let before_replace = pool
            .observe_store_revision(&path)?
            .expect("initial revision");

        std::fs::rename(&replacement, &path)?;
        let after_replace = pool
            .observe_store_revision(&path)?
            .expect("replaced store yields fresh revision");
        assert!(
            after_replace.observer_generation() > before_replace.observer_generation(),
            "replaced store file must reopen the observer with a newer generation"
        );
        assert_ne!(after_replace, before_replace);

        std::fs::remove_file(&path)?;
        assert_eq!(
            pool.observe_store_revision(&path)?,
            None,
            "deleted store must clear the observer and fall back to None"
        );
        assert!(pool.revision_observer.lock().is_none());

        std::os::unix::fs::symlink(&target, &path)?;
        assert!(
            pool.observe_store_revision(&path).is_err(),
            "symlinked store path must fail closed"
        );
        Ok(())
    }
}
