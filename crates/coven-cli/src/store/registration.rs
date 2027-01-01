//! The daemon handles each socket on its own thread. Let registration requests
//! take turns on one configured connection instead of racing SQLite's busy
//! handler on a fresh connection each. No work survives a timed-out waiter.
use anyhow::{ensure, Context, Result};
use parking_lot::{FairMutex, FairMutexGuard};
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WRITE_BUDGET: Duration = Duration::from_secs(5);
const MAX_TURN_WAIT: Duration = Duration::from_millis(128);

#[derive(Default)]
pub(crate) struct RegistrationWriter {
    connection: FairMutex<Option<(PathBuf, Connection)>>,
    turns: WriteTurns,
    #[cfg(unix)]
    inputs: parking_lot::Mutex<Vec<InputConnection>>,
    #[cfg(unix)]
    input_open: FairMutex<()>,
}

/// One per live runtime. Registrations, direct input leases, Stop status and
/// event batches race for the same WAL writer on separate connections. Take
/// turns at transaction boundaries so SQLite's busy sleeps don't repeatedly
/// miss short gaps. A stalled holder must not block independent attempts for
/// the entire SQLite timeout. After the initial backoff window (128 ms, see
/// retry_delay), fall back to SQLite with only the remaining budget.
#[derive(Clone, Default)]
pub(crate) struct WriteTurns(Arc<FairMutex<()>>);

impl WriteTurns {
    pub(crate) fn try_enter(&self, remaining: Duration) -> Option<FairMutexGuard<'_, ()>> {
        self.0.try_lock_for(remaining.min(MAX_TURN_WAIT))
    }

    /// Only for the daemon's dedicated writable connections. The registration
    /// connection has its own deadline-aware busy handler.
    pub(crate) fn for_connection(
        &self,
        conn: &Connection,
    ) -> Result<Option<FairMutexGuard<'_, ()>>> {
        let started = Instant::now();
        let turn = self.try_enter(WRITE_BUDGET);
        conn.busy_timeout(WRITE_BUDGET.saturating_sub(started.elapsed()))?;
        Ok(turn)
    }

    /// After a live action we must still delete the lease or record the kill
    /// even if SQLite rejected the timeout configuration.
    pub(crate) fn after_action(&self, conn: &Connection) -> Option<FairMutexGuard<'_, ()>> {
        self.for_connection(conn).unwrap_or_else(|_| {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "could not configure SQLite wait after session action"
            );
            None
        })
    }
}

/// An input owns its connection from session lookup through lease release.
/// Only idle handles are shared. Never hold a mutex across a send or an
/// event acknowledgement. Keep opening fresh connections on platforms
/// where SQLite cannot detect a replaced file.
pub(crate) struct InputConnection {
    pub(crate) conn: Connection,
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(unix)]
    schema: i64,
}

impl InputConnection {
    pub(crate) fn open(path: &Path, writer: Option<&RegistrationWriter>) -> Result<Self> {
        Self::open_with(path, writer, super::open_store)
    }

    fn open_with(
        path: &Path,
        writer: Option<&RegistrationWriter>,
        open_store: impl FnOnce(&Path) -> Result<Connection>,
    ) -> Result<Self> {
        #[cfg(unix)]
        if let Some(input) = writer.and_then(|w| w.inputs.lock().pop()) {
            if input.path == path && input.reusable()? {
                return Ok(input);
            }
        }
        #[cfg(not(unix))]
        let _ = writer;
        // Concurrent cold connections compete while SQLite loads the schema.
        // Only input pool misses take this turn. A stalled opener must not
        // prevent another request from opening its own connection.
        // Allow for one open alongside readers (~10 ms in #2205) plus two
        // uncontended opens (~2 ms each) before a fourth opens independently.
        #[cfg(unix)]
        let _opening = writer.and_then(|w| w.input_open.try_lock_for(Duration::from_millis(16)));
        let conn = open_store(path)?;
        Ok(Self {
            #[cfg(unix)]
            path: path.to_owned(),
            #[cfg(unix)]
            schema: conn.query_row("PRAGMA main.schema_version", [], |row| row.get(0))?,
            conn,
        })
    }

    #[cfg(unix)]
    fn reusable(&self) -> Result<bool> {
        use rustix::fs::{access, Access};

        validate_connection(&self.path, &self.conn, "input")?;
        access(&self.path, Access::READ_OK | Access::WRITE_OK)
            .context("input store is no longer writable")?;
        // The last lease release charged time spent waiting for its turn.
        // Restore the normal lookup budget before touching the database.
        self.conn.busy_timeout(WRITE_BUDGET)?;
        // Schema changes require a new connection with updated Ward checks
        // and connection-local triggers, including after VACUUM.
        let schema: i64 = self
            .conn
            .query_row("PRAGMA main.schema_version", [], |row| row.get(0))?;
        Ok(schema == self.schema)
    }

    #[cfg(unix)]
    pub(crate) fn recycle(self, writer: &RegistrationWriter) {
        // Bound retained resources without limiting concurrent inputs.
        const MAX_IDLE: usize = 4;
        if self.conn.is_autocommit() && matches!(self.conn.is_readonly("main"), Ok(false)) {
            let mut inputs = writer.inputs.lock();
            if inputs.len() < MAX_IDLE {
                inputs.push(self);
            }
        }
    }
}

fn validate_connection(path: &Path, conn: &Connection, purpose: &str) -> Result<()> {
    super::ensure_private_store_directory(path.parent().context("missing store directory")?)?;
    ensure!(
        super::existing_store_file_present(path)?,
        "{purpose} store disappeared"
    );
    // An open handle can refer to an unlinked file on Unix.
    #[cfg(unix)]
    {
        let mut moved = -1;
        conn.file_control(
            rusqlite::DEFAULT_NAME,
            rusqlite::FileControl::HasMoved(&mut moved),
        )?;
        ensure!(moved == 0, "{purpose} store was replaced");
    }
    #[cfg(not(unix))]
    let _ = conn;
    Ok(())
}

impl RegistrationWriter {
    pub(crate) fn with_turns(turns: WriteTurns) -> Self {
        Self {
            turns,
            ..Self::default()
        }
    }

    pub(crate) fn turns(&self) -> &WriteTurns {
        &self.turns
    }

    pub(crate) fn with_connection<T>(
        &self,
        path: &Path,
        register: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        self.with_budget(path, WRITE_BUDGET, register)
    }

    fn with_budget<T>(
        &self,
        path: &Path,
        budget: Duration,
        register: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let started = Instant::now();
        let mut slot = self
            .connection
            .try_lock_for(budget)
            .context("timed out waiting for session registration")?;
        // Taking the connection also discards it on errors or unwind. Never
        // lend a caller another request's failed transaction or busy handler.
        let mut conn = match slot.take() {
            Some((previous, conn)) if previous == path => {
                validate_connection(path, &conn, "registration")?;
                conn
            }
            _ => super::open_store(path)?,
        };
        ensure!(
            started.elapsed() < budget,
            "timed out opening session registration store"
        );
        conn.busy_handler(Some(move |attempt| {
            let Some(left) = budget.checked_sub(started.elapsed()) else {
                return false;
            };
            let Some(delay) = retry_delay(attempt, left) else {
                return false;
            };
            std::thread::sleep(delay);
            started.elapsed() < budget
        }))?;
        let _turn = self
            .turns
            .try_enter(budget.saturating_sub(started.elapsed()));
        ensure!(
            started.elapsed() < budget,
            "timed out waiting for session registration"
        );
        let result = register(&conn)?;
        ensure!(conn.is_autocommit(), "unfinished registration transaction");
        *slot = Some((path.to_owned(), conn));
        Ok(result)
    }
}

// Preserve SQLite's initial backoff for short conflicts. After 128 ms its
// 50–100 ms sleeps can miss many write opportunities while all registrations
// queue behind this one. Only the holder of this store's registration mutex
// retries. Charge the sleep and time already queued to the same deadline.
fn retry_delay(attempt: i32, remaining: Duration) -> Option<Duration> {
    const INITIAL_MS: [u64; 9] = [1, 2, 5, 10, 15, 20, 25, 25, 25];
    if remaining.is_zero() || !(0..1024).contains(&attempt) {
        return None;
    }
    let ms = INITIAL_MS.get(attempt as usize).copied().unwrap_or(5);
    Some(remaining.min(Duration::from_millis(ms)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn input_open_turn_only_covers_cold_setup_in_one_runtime() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("store.sqlite3");
        let writer = RegistrationWriter::with_turns(WriteTurns::default());
        let independent = RegistrationWriter::default();
        let verify = |path: &Path| -> Result<Connection> {
            assert!(writer.input_open.try_lock().is_none());
            assert!(independent.input_open.try_lock().is_some());
            assert!(writer.inputs.try_lock().is_some());
            assert!(writer.connection.try_lock().is_some());
            assert!(writer.turns.try_enter(Duration::ZERO).is_some());
            super::super::open_store(path)
        };
        let input = InputConnection::open_with(&path, Some(&writer), verify)?;
        assert!(writer.input_open.try_lock().is_some());
        input.recycle(&writer);
        let _reused = InputConnection::open_with(&path, Some(&writer), |_| {
            panic!("an idle input handle should bypass cold setup")
        })?;
        let failed = InputConnection::open_with(&path, Some(&writer), |_| {
            anyhow::bail!("failed input open")
        });
        assert!(failed.is_err());
        assert!(writer.input_open.try_lock().is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn stalled_input_opener_allows_a_fresh_connection() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("store.sqlite3");
        let writer = RegistrationWriter::default();
        let first = InputConnection::open(&path, Some(&writer))?;
        first.conn.execute_batch("CREATE TEMP TABLE marker(n)")?;
        std::thread::scope(|scope| -> Result<()> {
            let held = writer.input_open.lock();
            let (send, recv) = std::sync::mpsc::channel();
            let writer = &writer;
            scope.spawn(move || {
                let result = InputConnection::open(&path, Some(writer));
                let _ = send.send(result);
            });
            // Only a hang guard. The opener must finish while the turn is held.
            let result = recv.recv_timeout(Duration::from_secs(30));
            drop(held);
            let other = result??;
            assert!(!other.conn.table_exists(Some("temp"), "marker")?);
            assert!(other.conn.is_autocommit());
            Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn idle_input_handles_are_exclusive_bounded_and_clean() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("store.sqlite3");
        let writer = RegistrationWriter::default();
        let open = || InputConnection::open(&path, Some(&writer));
        let first = open()?;
        first.conn.execute_batch("CREATE TEMP TABLE marker(n);")?;
        let other = open()?;
        assert!(!other.conn.table_exists(Some("temp"), "marker")?);
        first.conn.busy_timeout(Duration::ZERO)?;
        first.recycle(&writer);
        let again = open()?;
        assert!(again.conn.table_exists(Some("temp"), "marker")?);
        let timeout: u32 = again
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))?;
        assert_eq!(u128::from(timeout), WRITE_BUDGET.as_millis());
        again
            .conn
            .execute_batch("BEGIN IMMEDIATE; CREATE TABLE unfinished(n)")?;
        again.recycle(&writer);
        assert!(writer.inputs.lock().is_empty());
        assert!(!other.conn.table_exists(None::<&str>, "unfinished")?);
        let mut held = Vec::new();
        for _ in 0..6 {
            held.push(open()?);
        }
        for input in held {
            input.recycle(&writer);
        }
        assert_eq!(writer.inputs.lock().len(), 4);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn input_handles_reopen_for_a_changed_schema_and_refuse_symlinks() -> Result<()> {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir()?;
        let path = home.path().join("store.sqlite3");
        let writer = RegistrationWriter::default();
        let open = || InputConnection::open(&path, Some(&writer));
        let first = open()?;
        first.conn.execute_batch("CREATE TEMP TABLE marker(n);")?;
        first.recycle(&writer);
        super::super::open_store(&path)?.execute_batch("CREATE TABLE added(n)")?;
        let fresh = open()?;
        assert!(!fresh.conn.table_exists(Some("temp"), "marker")?);
        assert!(fresh.conn.table_exists(None::<&str>, "added")?);
        fresh.recycle(&writer);
        let other = home.path().join("other");
        std::fs::rename(&path, &other)?;
        symlink(&other, &path)?;
        assert!(open().is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn idle_input_does_not_pin_a_snapshot_or_cross_store_paths() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("first.sqlite3");
        let other = home.path().join("other.sqlite3");
        let writer = RegistrationWriter::default();
        let open = |path: &Path| InputConnection::open(path, Some(&writer));
        let first = open(&path)?;
        first.conn.execute_batch("CREATE TEMP TABLE marker(n);")?;
        first.recycle(&writer);
        super::super::vacuum_store_path(&path)?;
        let fresh = open(&path)?;
        assert!(!fresh.conn.table_exists(Some("temp"), "marker")?);
        fresh
            .conn
            .execute_batch("CREATE TEMP TABLE second_marker(n);")?;
        fresh.recycle(&writer);
        let separate = open(&other)?;
        assert!(!separate.conn.table_exists(Some("temp"), "second_marker")?);
        assert!(other.is_file());
        Ok(())
    }

    #[test]
    fn registration_only_owns_the_shared_turn_during_the_write() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("store.sqlite3");
        let turns = WriteTurns::default();
        let writer = RegistrationWriter::with_turns(turns.clone());
        let independent = WriteTurns::default();
        let verify = |_: &Connection| -> Result<()> {
            assert!(turns.try_enter(Duration::ZERO).is_none());
            assert!(independent.try_enter(Duration::ZERO).is_some());
            Ok(())
        };
        writer.with_connection(&path, verify)?;
        assert!(turns.try_enter(Duration::ZERO).is_some());
        let failed: Result<()> = writer.with_connection(&path, |conn| {
            verify(conn)?;
            anyhow::bail!("failed registration")
        });
        assert!(failed.is_err());
        assert!(turns.try_enter(Duration::ZERO).is_some());
        Ok(())
    }

    #[test]
    fn a_busy_turn_still_allows_sqlite_to_attempt_cleanup() -> Result<()> {
        let turns = WriteTurns::default();
        let _held = turns.try_enter(Duration::ZERO).unwrap();
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("CREATE TABLE session_input_leases (id TEXT PRIMARY KEY); INSERT INTO session_input_leases VALUES ('active')")?;
        let turn = turns.after_action(&conn);
        assert!(turn.is_none());
        let timeout: u32 = conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
        assert!(u128::from(timeout) <= (WRITE_BUDGET - MAX_TURN_WAIT).as_millis());
        super::super::release_session_input_lease(&conn, "active")?;
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM session_input_leases", [], |row| {
                row.get(0)
            })?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[test]
    fn registration_samples_short_write_gaps_after_the_initial_backoff() {
        let budget = Duration::from_secs(5);
        let mut elapsed = Duration::ZERO;
        for (attempt, ms) in (0..).zip([1, 2, 5, 10, 15, 20, 25, 25, 25]) {
            let delay = retry_delay(attempt, budget - elapsed).unwrap();
            assert_eq!(delay, Duration::from_millis(ms));
            elapsed += delay;
        }
        // A competing writer yields for one millisecond every 50 ms. SQLite's
        // next two 50 ms waits and subsequent 100 ms waits skip every gap.
        let first_gap = Duration::from_millis(143);
        for attempt in 9..12 {
            elapsed += retry_delay(attempt, budget - elapsed).unwrap();
        }
        assert_eq!(elapsed, first_gap);
        assert_eq!(retry_delay(100, budget), Some(Duration::from_millis(5)));
    }

    #[test]
    fn registration_retries_cannot_replenish_the_remaining_budget() {
        let left = Duration::from_micros(350);
        for attempt in [0, 8, 9, 100] {
            assert_eq!(retry_delay(attempt, left), Some(left));
            assert_eq!(retry_delay(attempt, Duration::ZERO), None);
        }
        assert_eq!(retry_delay(-1, left), None);
        assert_eq!(retry_delay(1024, left), None);
    }

    #[test]
    fn registration_discards_a_blocked_write_before_retrying() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("store.sqlite3");
        let writer = RegistrationWriter::default();
        writer.with_connection(&path, |conn| {
            conn.execute_batch("CREATE TABLE admitted(id INTEGER PRIMARY KEY)")?;
            Ok(())
        })?;
        let blocker = super::super::open_store(&path)?;
        blocker.execute_batch("BEGIN IMMEDIATE")?;
        let insert = |conn: &Connection| -> Result<()> {
            conn.execute("INSERT INTO admitted VALUES (1)", [])?;
            Ok(())
        };
        let error = writer
            .with_budget(&path, Duration::from_secs(1), insert)
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(|e| e.sqlite_error_code()),
            Some(rusqlite::ErrorCode::DatabaseBusy),
            "{error:#}"
        );
        assert!(writer.connection.lock().is_none());
        blocker.execute_batch("ROLLBACK")?;
        let count = || {
            blocker.query_row("SELECT count(*) FROM admitted", [], |row| {
                row.get::<_, i64>(0)
            })
        };
        assert_eq!(count()?, 0);
        writer.with_connection(&path, insert)?;
        assert_eq!(count()?, 1);
        Ok(())
    }

    #[test]
    fn registration_wait_is_bounded_before_opening_a_store() {
        let writer = RegistrationWriter::default();
        let _held = writer.connection.lock();
        let result: Result<()> = writer.with_budget(Path::new("unused"), Duration::ZERO, |_| {
            panic!("a timed-out waiter must never execute")
        });
        assert!(result.unwrap_err().to_string().contains("registration"));
    }

    #[test]
    fn registration_reuses_only_clean_connections_for_the_same_path() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("one.sqlite3");
        let other = home.path().join("two.sqlite3");
        let writer = RegistrationWriter::default();
        writer.with_connection(&path, |conn| {
            conn.execute_batch("CREATE TEMP TABLE seen(value);")?;
            Ok(())
        })?;
        writer.with_connection(&path, |conn| {
            assert!(conn.is_autocommit());
            conn.execute_batch("INSERT INTO seen VALUES (1)")?;
            Ok(())
        })?;
        writer.with_connection(&other, |conn| {
            assert!(!conn.table_exists(Some("temp"), "seen")?);
            Ok(())
        })?;
        let failed: Result<()> = writer.with_connection(&other, |conn| {
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE rolled_back(value)")?;
            anyhow::bail!("injected failure")
        });
        assert!(failed.is_err());
        writer.with_connection(&other, |conn| {
            assert!(conn.is_autocommit());
            assert!(!conn.table_exists(None::<&str>, "rolled_back")?);
            Ok(())
        })
    }

    #[test]
    fn registration_rejects_an_uncommitted_success() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("store.sqlite3");
        let writer = RegistrationWriter::default();
        let result = writer.with_connection(&path, |conn| {
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE uncommitted(value)")?;
            Ok(())
        });
        assert!(result.unwrap_err().to_string().contains("unfinished"));
        let conn = super::super::open_store(&path)?;
        assert!(!conn.table_exists(None::<&str>, "uncommitted")?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn registration_rejects_a_different_regular_file_at_the_same_path() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("one.sqlite3");
        let writer = RegistrationWriter::default();
        writer.with_connection(&path, |_| Ok(()))?;
        std::fs::rename(&path, home.path().join("old.sqlite3"))?;
        std::fs::write(&path, [])?;
        let result = writer.with_connection(&path, |_| Ok(()));
        assert!(result.unwrap_err().to_string().contains("replaced"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn registration_rechecks_permissions_and_replacement_before_reuse() -> Result<()> {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let home = tempfile::tempdir()?;
        let path = home.path().join("one.sqlite3");
        let other = home.path().join("two.sqlite3");
        let writer = RegistrationWriter::default();
        writer.with_connection(&path, |_| Ok(()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        writer.with_connection(&path, |_| Ok(()))?;
        assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        std::fs::rename(&path, &other)?;
        symlink(&other, &path)?;
        assert!(writer.with_connection(&path, |_| Ok(())).is_err());
        Ok(())
    }
}
