//! Latest continuation confirmation belongs to the mutable engine history,
//! not to any one of the ledger rows that may name that history.
//!
//! A run that reserves a history also holds an OS lock keyed by it for as
//! long as its process lives. The OS releases that lock however the process
//! ends, including a hard kill, so a later start can tell a reservation whose
//! run is still live from one whose run ended without retaining a receipt.
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use super::Receipt;

const OWNER_DIR: &str = "run-budget-owners";
pub(crate) const STILL_RUNNING: &str =
    "Another run of this engine history is still running; wait for it to finish or stop it, then retry.";
pub(crate) const UNCONFIRMED: &str =
    "The latest engine history was not confirmed saved, or is still running; continuation is unavailable.";
pub(crate) const RECOVERED_EVENT: &str = "engine_continuation_recovered";
/// Recorded on the ledger row of the budgeted resume that first observes an
/// engine history v1 had no row for. The engine already holds a save of such
/// a history, which no receipt says.
pub(crate) const OBSERVED_EVENT: &str = "engine_continuation_observed";

/// Proof that this process is the live run of one engine history.
pub struct Owner {
    file: std::fs::File,
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

pub struct Claim {
    pub engine_session_id: String,
    /// No run of this history ever retained a receipt, so the engine never
    /// confirmed saving any of it: start it as a new engine conversation
    /// under the same id instead of resuming a save that may not exist.
    pub start_new: bool,
    ledger_session_id: String,
    _owner: Owner,
}

fn owner_path(coven_home: &Path, engine_session_id: &str) -> PathBuf {
    let digest = Sha256::new()
        .chain_update(b"opencoven:run-budget:owner:")
        .chain_update(engine_session_id.as_bytes())
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    coven_home.join(OWNER_DIR).join(format!("{digest}.lock"))
}

/// `None` while another live process owns this history.
fn take_owner(coven_home: &Path, engine_session_id: &str) -> Result<Option<Owner>> {
    crate::daemon::ensure_windows_supervised_or_private_coven_home(coven_home)?;
    let path = owner_path(coven_home, engine_session_id);
    let directory = path.parent().context("run owner lock has no parent")?;
    std::fs::create_dir_all(directory).with_context(|| {
        format!(
            "failed to create run owner directory {}",
            directory.display()
        )
    })?;
    let file = crate::state_lock::open_lock_file(&path)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(Owner { file })),
        Err(error) if crate::state_lock::is_lock_contended(&error) => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("failed to take run owner lock {}", path.display()))
        }
    }
}

pub fn start_fresh(
    conn: &Connection,
    coven_home: &Path,
    record: &crate::store::SessionRecord,
) -> Result<Owner> {
    let owner = take_owner(coven_home, &record.id)?.context(STILL_RUNNING)?;
    crate::store::durable_transaction(conn, || {
        crate::store::insert_session(conn, record)?;
        // Before the engine's first result, legacy aliases fall back to this
        // ledger id (also the requested fresh engine id). Fence that alias
        // before publishing initialization, including unbudgeted resumes.
        conn.execute(
            "INSERT INTO engine_continuations (engine_session_id, latest_ledger_id, resumable, updated_at) VALUES (?1, ?1, 0, ?2)",
            params![record.id, record.updated_at],
        )?;
        Ok(())
    })?;
    Ok(owner)
}

/// Whether the run holding this reservation retained a receipt for it. Every
/// `retain` writes its receipt event in the transaction that settles the row.
fn retained(conn: &Connection, ledger_session_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ?1 AND kind = 'engine_run_budget')",
        [ledger_session_id],
        |row| row.get(0),
    )
    .context("reading the latest engine receipt")
}

/// Whether the engine is known to hold a save of this history: a run of it
/// retained a receipt, or v1 first observed it as an existing history.
fn history_saved(conn: &Connection, engine_session_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM events
         WHERE kind IN ('engine_run_budget', 'engine_continuation_observed')
         AND json_extract(payload_json, '$.engine_session_id') = ?1)",
        [engine_session_id],
        |row| row.get(0),
    )
    .context("reading engine receipts")
}

pub fn start(
    conn: &Connection,
    coven_home: &Path,
    record: &crate::store::SessionRecord,
    engine_session_id: &str,
    require_confirmed: bool,
    negotiated: &mut Option<super::Negotiated>,
) -> Result<Option<Claim>> {
    // Take ownership before reading the reservation, so that a run starting
    // meanwhile is either seen live here or sees this one as live.
    let owner = take_owner(coven_home, engine_session_id)?;
    let previous: Option<(String, bool)> = conn.query_row(
        "SELECT latest_ledger_id, resumable FROM engine_continuations WHERE engine_session_id = ?1",
        [engine_session_id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let Some((previous_ledger, resumable)) = previous else {
        if !require_confirmed {
            // Preserve the pre-extension path only for an unbudgeted legacy
            // request. Once v1 has observed this engine history, all aliases
            // use its latest confirmation, including unbudgeted ordinary
            // resumes.
            crate::store::insert_session(conn, record)?;
            return Ok(None);
        }
        // v1 has never observed this history: it was created before the
        // extension, or by an unbudgeted run that retained no receipt. It
        // cannot hold an exhausted budget or an unconfirmed v1 save, so a
        // budgeted resume is not replaying unfinished budgeted work. Start
        // observing it here, pending like a fresh history, and resume the
        // engine's own save. An engine that answers under another identity
        // is still refused when its receipt is checked (#1854). The event
        // records that a save exists, so a recovery of this row resumes it.
        let owner = owner.context(STILL_RUNNING)?;
        if negotiated.is_none() {
            *negotiated = Some(super::negotiate(crate::engine::ENGINE_HARNESS_ID, None)?);
        }
        crate::store::durable_transaction(conn, || {
            crate::store::insert_session(conn, record)?;
            conn.execute(
                "INSERT INTO engine_continuations (engine_session_id, latest_ledger_id, resumable, updated_at) VALUES (?1, ?2, 0, ?3)",
                params![engine_session_id, record.id, record.updated_at],
            )?;
            crate::store::insert_json_event(
                conn,
                &record.id,
                OBSERVED_EVENT,
                &serde_json::json!({ "engine_session_id": engine_session_id }),
                &record.updated_at,
            )?;
            Ok(())
        })?;
        return Ok(Some(Claim {
            engine_session_id: engine_session_id.to_owned(),
            start_new: false,
            ledger_session_id: record.id.clone(),
            _owner: owner,
        }));
    };
    let owner = owner.context(STILL_RUNNING)?;
    // A pending reservation nobody owns belongs to a run that ended (stopped,
    // killed or crashed) before retaining any receipt. The engine saves its
    // history atomically, once per finished query, so what it last saved is a
    // whole transcript: continue from it. A retained receipt that did not
    // confirm the save still refuses.
    let recovered = !resumable;
    ensure!(
        !recovered || !retained(conn, &previous_ledger)?,
        UNCONFIRMED
    );
    let start_new = recovered && !history_saved(conn, engine_session_id)?;
    if negotiated.is_none() {
        *negotiated = Some(super::negotiate(crate::engine::ENGINE_HARNESS_ID, None)?);
    }
    crate::store::durable_transaction(conn, || {
        let changed = conn.execute(
            "UPDATE engine_continuations SET latest_ledger_id = ?2, resumable = 0, updated_at = ?4
             WHERE engine_session_id = ?1 AND latest_ledger_id = ?3 AND resumable = ?5",
            params![
                engine_session_id,
                record.id,
                previous_ledger,
                record.updated_at,
                resumable
            ],
        )?;
        ensure!(
            changed == 1,
            "Engine continuation changed before launch; reload its latest state."
        );
        crate::store::insert_session(conn, record)?;
        if recovered {
            // A hard kill leaves its row running; its owner is gone.
            crate::store::update_session_status_if_current(
                conn,
                &previous_ledger,
                "running",
                "orphaned",
                None,
                &record.updated_at,
            )?;
            crate::store::insert_json_event(
                conn,
                &record.id,
                RECOVERED_EVENT,
                &serde_json::json!({
                    "engine_session_id": engine_session_id,
                    "unretained_ledger_id": previous_ledger,
                    "started_new": start_new,
                }),
                &record.updated_at,
            )?;
        }
        Ok(())
    })?;
    Ok(Some(Claim {
        engine_session_id: engine_session_id.to_owned(),
        start_new,
        ledger_session_id: record.id.clone(),
        _owner: owner,
    }))
}

pub fn retain(
    conn: &Connection,
    ledger_session_id: &str,
    receipt: &Receipt,
    claim: Option<&Claim>,
    resumable: bool,
) -> Result<()> {
    if let Some(claim) = claim {
        ensure!(
            claim.ledger_session_id == ledger_session_id
                && claim.engine_session_id == receipt.native_session_id,
            "Engine continuation identity changed during the run"
        );
    }
    let now = crate::api::current_timestamp();
    crate::store::durable_transaction(conn, || {
        let changed = conn.execute(
            "INSERT INTO engine_continuations (engine_session_id, latest_ledger_id, resumable, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(engine_session_id) DO UPDATE SET resumable = excluded.resumable, updated_at = excluded.updated_at
             WHERE engine_continuations.latest_ledger_id = excluded.latest_ledger_id",
            params![receipt.native_session_id, ledger_session_id, resumable && receipt.continuation.resumable, now],
        ).context("retaining latest engine continuation state")?;
        ensure!(
            changed == 1,
            "A different run owns the latest engine continuation"
        );
        crate::store::update_session_conversation_id(
            conn,
            ledger_session_id,
            &receipt.native_session_id,
            &now,
        )?;
        crate::store::insert_json_event(
            conn,
            ledger_session_id,
            "engine_run_budget",
            &serde_json::json!({
                "engine_session_id":receipt.native_session_id,
                "receipt":receipt,
                "consumer_resumable":resumable && receipt.continuation.resumable,
            }),
            &now,
        )
    })
}
