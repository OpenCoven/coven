//! A direct CLI launch outlives daemon restarts. Its owner holds an OS lock
//! from before publication of the fresh ledger ID through terminal persistence.
//! A stopped supervisor keeps the lock. Process death releases it even without
//! unwinding. No PID, heartbeat or provider conversation ID is involved.

use anyhow::{Context, Result};
use fs2::FileExt;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::path::{Path, PathBuf};

#[must_use]
pub(crate) struct Owner {
    file: File,
    path: PathBuf,
}

impl Drop for Owner {
    fn drop(&mut self) {
        // A launch (including --continue) never reuses a ledger ID. Removal
        // is housekeeping only: an unlocked file cannot keep a row alive.
        let _ = std::fs::remove_file(&self.path);
        let _ = FileExt::unlock(&self.file);
    }
}

fn path(home: &Path, id: &str) -> PathBuf {
    // The probe also handles IDs read from older stores. Never interpolate
    // a stored ID directly into a path.
    let digest = Sha256::digest(id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    home.join(format!("direct-session-{digest}.lock"))
}

fn try_lock(path: PathBuf) -> Result<Option<Owner>> {
    let file = crate::state_lock::open_lock_file(&path)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(Owner { file, path })),
        Err(error) if crate::state_lock::is_lock_contended(&error) => Ok(None),
        Err(error) => Err(error).context("locking direct session owner"),
    }
}

pub(crate) fn claim(home: &Path, id: &str) -> Result<Owner> {
    try_lock(path(home, id))?.context("direct session ID already owned")
}

/// Only probe rows already observed in the ledger. An absent marker is the
/// existing daemon/legacy case. A failed probe is inconclusive: defer this
/// row without blocking recovery of unrelated sessions.
pub(super) fn recover(
    conn: &Connection,
    id: &str,
    settle: impl FnOnce() -> Result<usize>,
) -> Result<usize> {
    let store = conn.path();
    if store == Some("") {
        // In-memory stores cannot be shared with a CLI process.
        return settle();
    }
    let Some(home) = store.and_then(|s| Path::new(s).parent()) else {
        eprintln!("coven: unknown ledger path; deferring recovery of one session");
        return Ok(0);
    };
    let marker = path(home, id);
    match marker.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return settle(),
        Ok(meta) if meta.is_file() => match try_lock(marker) {
            Ok(Some(_abandoned)) => return settle(),
            Ok(None) => return Ok(0),
            Err(_) => {}
        },
        _ => {}
    }
    eprintln!("coven: cannot verify direct session ownership; deferring recovery of one session");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contention_and_invalid_evidence_defer_but_stale_contents_do_not() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = crate::store::open_store(&home.path().join("coven.sqlite3"))?;
        let id = "../not-a-path";
        let file = path(home.path(), id);
        assert_eq!(file.parent(), Some(home.path()));
        let live = claim(home.path(), id)?;
        assert!(claim(home.path(), id).is_err());
        assert_eq!(recover(&conn, id, || panic!("live owner"))?, 0);
        drop(live);
        std::fs::create_dir(&file)?;
        assert_eq!(recover(&conn, id, || panic!("uncertain owner"))?, 0);
        std::fs::remove_dir(&file)?;
        // A leftover file, even one naming a currently live PID, is not a lock.
        std::fs::write(&file, std::process::id().to_string())?;
        // An interrupted recovery releases its probe. The next sweep must
        // still be able to settle this row with or without a leftover file.
        assert!(recover(&conn, id, || anyhow::bail!("interrupted")).is_err());
        assert_eq!(recover(&conn, id, || Ok(1))?, 1);
        assert!(!file.exists());
        Ok(())
    }
}
