use super::GraphStore;
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;
use sha2::{Digest, Sha256};

const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The store assigns the sequence, timestamp and chain links.
pub struct LedgerEntry<'a> {
    pub op: &'a str,
    pub target_type: &'a str,
    pub target_id: &'a str,
    pub actor_type: &'a str,
    pub actor_id: Option<&'a str>,
    pub claim_id: Option<&'a str>,
    pub detail: Value,
}

impl LedgerEntry<'_> {
    // v1 hashes the previous lowercase hex digest as ASCII followed by
    // compact UTF-8 JSON in schema order. The last element is the exact
    // stored detail string, so even whitespace changes invalidate the link.
    pub(super) fn hash(&self, prev: &str, seq: i64, ts: i64, detail: &str) -> Result<String> {
        let row = serde_json::to_vec(&(
            seq,
            ts,
            self.op,
            self.target_type,
            self.target_id,
            self.actor_type,
            self.actor_id,
            self.claim_id,
            detail,
        ))?;
        Ok(super::hex_digest(
            Sha256::new()
                .chain_update(prev.as_bytes())
                .chain_update(row)
                .finalize(),
        ))
    }
}

impl GraphStore {
    /// Reserve the write lock before reading the tip, including across processes.
    pub fn append(&mut self, entry: LedgerEntry<'_>) -> Result<i64> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let seq = append_in(&tx, entry, chrono::Utc::now().timestamp())?;
        tx.commit()?;
        Ok(seq)
    }

    /// Return the first missing or invalid sequence, or None for a valid chain.
    /// This checks internal consistency. It cannot authenticate a rewritten database.
    pub fn verify_chain(&self) -> Result<Option<i64>> {
        let snapshot = self.conn.unchecked_transaction()?;
        let mut stmt = snapshot.prepare(
            "SELECT seq, ts, op, target_type, target_id, actor_type, actor_id, claim_id,
                    detail, prev_hash, entry_hash
             FROM ledger ORDER BY seq",
        )?;
        let mut rows = stmt.query([])?;
        let mut prev = GENESIS.to_owned();
        let mut expected = 1;
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            if seq != expected {
                return Ok(Some(expected));
            }
            let valid = (|| -> Result<bool> {
                let field = |i: usize| -> Result<&str> { Ok(row.get_ref(i)?.as_str()?) };
                let entry = LedgerEntry {
                    op: field(2)?,
                    target_type: field(3)?,
                    target_id: field(4)?,
                    actor_type: field(5)?,
                    actor_id: row.get_ref(6)?.as_str_or_null()?,
                    claim_id: row.get_ref(7)?.as_str_or_null()?,
                    detail: Value::Null,
                };
                Ok(field(9)? == prev
                    && entry.hash(&prev, seq, row.get(1)?, field(8)?)? == field(10)?)
            })();
            if !matches!(valid, Ok(true)) {
                return Ok(Some(seq));
            }
            prev = row.get(10)?;
            expected += 1;
        }
        let high: i64 = snapshot.query_row(
            "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name='ledger'),0)",
            [],
            |r| r.get(0),
        )?;
        Ok((high >= expected).then_some(expected))
    }
}

/// Also used inside each migration transaction, after its DDL succeeds.
pub(super) fn append_in(tx: &Transaction<'_>, mut entry: LedgerEntry<'_>, ts: i64) -> Result<i64> {
    let (last, prev): (i64, String) = tx
        .query_row(
            "SELECT seq,entry_hash FROM ledger ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .unwrap_or_else(|| (0, GENESIS.to_owned()));
    entry.detail.sort_all_objects();
    let detail = serde_json::to_string(&entry.detail)?;
    let seq = last
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("ledger sequence exhausted"))?;
    let hash = entry.hash(&prev, seq, ts, &detail)?;
    tx.execute(
        "INSERT INTO ledger(ts, op, target_type, target_id, actor_type, actor_id,
                             claim_id, detail, prev_hash, entry_hash)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            ts,
            entry.op,
            entry.target_type,
            entry.target_id,
            entry.actor_type,
            entry.actor_id,
            entry.claim_id,
            detail,
            prev,
            hash,
        ],
    )?;
    ensure!(tx.last_insert_rowid() == seq, "ledger sequence gap");
    Ok(seq)
}
