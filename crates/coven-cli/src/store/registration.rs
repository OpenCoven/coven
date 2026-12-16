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
        let conn = match slot.take() {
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
        let remaining = budget
            .checked_sub(started.elapsed())
            .context("timed out opening session registration store")?;
        conn.busy_timeout(remaining)?;
        let result = register(&conn)?;
        ensure!(conn.is_autocommit(), "unfinished registration transaction");
        *slot = Some((path.to_owned(), conn));
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
