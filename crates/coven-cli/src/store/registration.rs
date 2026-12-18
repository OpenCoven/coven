//! The daemon handles each socket on its own thread. Let registration requests
//! take turns on one configured connection instead of racing SQLite's busy
//! handler on a fresh connection each. No work survives a timed-out waiter.
use anyhow::{ensure, Context, Result};
use parking_lot::FairMutex;
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct RegistrationWriter(FairMutex<Option<(PathBuf, Connection)>>);

impl RegistrationWriter {
    pub(crate) fn with_connection<T>(
        &self,
        path: &Path,
        register: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        self.with_budget(path, Duration::from_secs(5), register)
    }

    fn with_budget<T>(
        &self,
        path: &Path,
        budget: Duration,
        register: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let started = Instant::now();
        let mut slot = self
            .0
            .try_lock_for(budget)
            .context("timed out waiting for session registration")?;
        // Taking the connection also discards it on errors or unwind. Never
        // lend a caller another request's failed transaction or busy handler.
        let mut conn = match slot.take() {
            Some((previous, conn)) if previous == path => {
                super::ensure_private_store_directory(
                    path.parent().context("missing store directory")?,
                )?;
                ensure!(
                    super::existing_store_file_present(path)?,
                    "registration store disappeared"
                );
                // An open handle can refer to an unlinked file on Unix.
                #[cfg(unix)]
                {
                    let mut moved = -1;
                    conn.file_control(
                        rusqlite::DEFAULT_NAME,
                        rusqlite::FileControl::HasMoved(&mut moved),
                    )?;
                    ensure!(moved == 0, "registration store was replaced");
                }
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
        assert!(writer.0.lock().is_none());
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
        let _held = writer.0.lock();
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
