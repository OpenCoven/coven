//! Private SQLite graph and provenance log, independent of the vector index.
mod ledger;
mod migrations;
#[cfg(test)]
mod tests;

pub use ledger::LedgerEntry;

use crate::fs_security;
use anyhow::Result;
use rusqlite::Connection;
use std::{fs::OpenOptions, path::Path, time::Duration};

pub struct GraphStore {
    conn: Connection,
}

/// Default graph location, separate from archival.sqlite3.
pub fn default_graph_path() -> std::path::PathBuf {
    crate::default_memory_dir().join("graph.sqlite3")
}

impl GraphStore {
    /// Open the graph database in a dedicated private memory directory.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, migrations::MIGRATIONS)
    }

    fn open_with(path: &Path, versions: &[migrations::Migration]) -> Result<Self> {
        fs_security::ensure_private_parent(path)?;
        // Serialize initial creation, permissions and schema checks across
        // openers. SQLite manages the lifetime of its own WAL locks.
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".migrate.lock");
        let lock_path = Path::new(&lock_path);
        fs_security::validate_existing_private_file(lock_path)?;
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = opts.create(true).truncate(false).open(lock_path)?;
        lock.lock()?;
        fs_security::validate_existing_private_file(path)?;
        let existing = path.try_exists()?;
        if !existing {
            opts.create_new(true).open(path)?;
        }
        fs_security::set_private_file(path)?;
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;
             PRAGMA recursive_triggers=ON;",
        )?;
        migrations::apply(&mut conn, path, existing, versions)?;
        fs_security::set_private_file(path)?;
        Ok(Self { conn })
    }
}

/// Generate a canonical ULID. Ordering of graph operations always uses ledger seq.
pub fn new_ulid() -> String {
    // Keep 80 random bits from a UUID v4 by skipping its version/variant bytes.
    let random = uuid::Uuid::new_v4().into_bytes();
    let mut bits = [0u8; 16];
    bits[..6].copy_from_slice(&chrono::Utc::now().timestamp_millis().to_be_bytes()[2..]);
    bits[6..12].copy_from_slice(&random[..6]);
    bits[12..].copy_from_slice(&random[12..]);
    let value = u128::from_be_bytes(bits);
    // Crockford Base32 omits I, L, O and U.
    const ALPHABET: [char; 32] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H',
        'J', 'K', 'M', 'N', 'P', 'Q', 'R', 'S', 'T', 'V', 'W', 'X', 'Y', 'Z',
    ];
    (0..26)
        .rev()
        .map(|i| ALPHABET[((value >> (5 * i)) & 31) as usize])
        .collect()
}

fn hex_digest(hash: sha2::digest::Output<sha2::Sha256>) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}
