use super::{ledger, LedgerEntry};
use crate::fs_security;
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::path::Path;

pub(super) type Migration = (i64, &'static str, &'static str);
pub(super) const MIGRATIONS: &[Migration] = &[(1, "initial", include_str!("001_initial.sql"))];

fn backup(path: &Path, version: i64) -> Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".pre-v{version}.bak"));
    let dest = Path::new(&name);
    fs_security::validate_existing_private_file(dest)?;
    ensure!(
        !dest.try_exists()?,
        "refusing to overwrite backup {}",
        dest.display()
    );
    // The migration already owns the WAL writer reservation. A separate
    // reader can VACUUM outside that transaction with no intervening appends.
    Connection::open(path)?.execute(
        "VACUUM INTO ?1",
        [dest.to_str().context("graph backup path is not UTF-8")?],
    )?;
    fs_security::set_private_file(dest)
}

pub(super) fn apply(
    conn: &mut Connection,
    path: &Path,
    existing: bool,
    versions: &[Migration],
) -> Result<()> {
    let current: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        current <= versions.len() as i64,
        "graph schema v{current} is newer than this binary"
    );
    ensure!(current >= 0, "invalid graph schema version");
    if current > 0 {
        let count: i64 =
            conn.query_row("SELECT count(*) FROM schema_migrations", [], |r| r.get(0))?;
        ensure!(count == current, "inconsistent migration history");
    }
    for (index, &(version, name, sql)) in versions.iter().enumerate() {
        ensure!(version == index as i64 + 1, "unordered graph migrations");
        let checksum = super::hex_digest(Sha256::digest(sql.as_bytes()));
        if version <= current {
            let stored: (String, String) = conn
                .query_row(
                    "SELECT name, checksum FROM schema_migrations WHERE version=?1",
                    [version],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .context("missing migration history")?;
            ensure!(
                stored.0 == name && stored.1 == checksum,
                "migration v{version} name or checksum mismatch"
            );
            continue;
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if existing {
            backup(path, version)?;
        }
        let ts = chrono::Utc::now().timestamp();
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO schema_migrations(version,name,applied_at,checksum) VALUES(?1,?2,?3,?4)",
            params![version, name, ts, checksum],
        )?;
        tx.pragma_update(None, "user_version", version)?;
        ledger::append_in(
            &tx,
            LedgerEntry {
                op: "migration",
                target_type: "system",
                target_id: &version.to_string(),
                actor_type: "system",
                actor_id: None,
                claim_id: None,
                detail: serde_json::json!({"name":name,"checksum":checksum}),
            },
            ts,
        )?;
        tx.commit()?;
    }
    Ok(())
}
