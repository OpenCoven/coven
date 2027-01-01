// ledger.rs — where Coven Calls are stored.
//
// The store's `coven_calls` table is the authority: a call is recorded or
// closed when its SQLite transaction commits, and never before.
//
// `cave-coven-calls.json` is a compatibility copy of the whole history. Coven
// Code's `/coven calls` reads it, and an older Coven both reads and writes it.
// It is rewritten after each commit. Failing to write it is a warning and
// never fails the call, and the next change or daemon start tries again.
//
// `coven_calls_copy` says which change the file holds and what the file looked
// like when it was written. A file that looks different was written by someone
// else, so its records are taken in before the file is written again.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

use super::{
    calls_path, is_running, load_file, lock_ledger, save_file, CallFilter, CovenCallRecord,
    CovenCallStatus, CovenCallsFile,
};

pub(crate) const COVEN_CALLS_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS coven_calls (
        seq INTEGER PRIMARY KEY NOT NULL,
        id TEXT NOT NULL UNIQUE,
        caller_familiar_id TEXT NOT NULL,
        callee_familiar_id TEXT NOT NULL,
        request TEXT NOT NULL,
        status TEXT NOT NULL,
        created_at TEXT NOT NULL,
        ended_at TEXT,
        session_id TEXT,
        parent_session_id TEXT,
        artifact TEXT,
        artifact_truncated INTEGER
    );
    CREATE INDEX IF NOT EXISTS idx_coven_calls_session
        ON coven_calls(session_id, status);
    CREATE INDEX IF NOT EXISTS idx_coven_calls_caller
        ON coven_calls(caller_familiar_id);
    CREATE INDEX IF NOT EXISTS idx_coven_calls_callee
        ON coven_calls(callee_familiar_id);

    CREATE TABLE IF NOT EXISTS coven_calls_copy (
        singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
        revision INTEGER NOT NULL,
        copied_revision INTEGER NOT NULL,
        copied_file TEXT
    );
    INSERT OR IGNORE INTO coven_calls_copy (singleton, revision, copied_revision)
        VALUES (1, 0, 0);
";

const COLUMNS: &str = "id, caller_familiar_id, callee_familiar_id, request, status, created_at,
    ended_at, session_id, parent_session_id, artifact, artifact_truncated";

/// Records imported in one transaction: at most about 2 MB of results.
const IMPORT_BATCH: usize = 100;

// A writer that cannot finish importing the older file must still commit.
// Keep its row after all import batches, even across a restart. Sequence
// numbers are private to this table. Call IDs and artifacts never change.
const DEFERRED: i64 = 1 << 62;

/// How a call ended. Applies only to a call that is still `running`.
pub(super) struct Closing<'a> {
    pub status: CovenCallStatus,
    pub ended_at: &'a str,
    pub artifact: Option<&'a str>,
    pub artifact_truncated: bool,
}

/// Which change of the table the file holds.
struct CopyState {
    revision: i64,
    copied_revision: i64,
    copied_file: Option<String>,
}

// ── Writes ───────────────────────────────────────────────────────────────────

/// Record a new call.
pub(super) fn record(coven_home: &Path, conn: &Connection, call: &CovenCallRecord) -> Result<()> {
    // Records someone else left in the file are older than this one and keep
    // their place before it. A file that cannot be taken in does not stop the
    // call from being recorded.
    let mut defer = false;
    let taken_in = written_by_someone_else(coven_home, conn).and_then(|foreign| {
        if foreign {
            let _writing = lock_ledger(coven_home).inspect_err(|_| defer = true)?;
            import(coven_home, conn, &mut defer)?;
        }
        Ok(())
    });
    let transaction = begin(conn)?;
    if defer {
        let last: i64 = transaction.query_row(
            "SELECT coalesce(max(seq), ?1) FROM coven_calls WHERE seq >= ?1",
            [DEFERRED],
            |row| row.get(0),
        )?;
        insert_at(
            &transaction,
            call,
            Some(
                last.checked_add(1)
                    .context("Coven Calls sequence exhausted")?,
            ),
        )?;
    } else {
        insert_at(&transaction, call, None)?;
    }
    bump_revision(&transaction)?;
    transaction
        .commit()
        .context("failed to commit a Coven Call")?;
    warn_stale_copy(taken_in.and_then(|()| refresh_copy(coven_home, conn)));
    Ok(())
}

/// Whether `coven_calls` holds any rows for a session, and whether any are still open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionCallPresence {
    /// No call row references this session.
    None,
    /// At least one call row for this session is still `running`.
    Open,
    /// One or more call rows reference this session and all are already terminal.
    ClosedOnly,
}

/// Inspect the call rows for `session_id` using the covering index
/// `idx_coven_calls_session(session_id, status)`. Never opens the JSON copy.
pub(super) fn session_call_presence(
    conn: &Connection,
    session_id: &str,
) -> Result<SessionCallPresence> {
    let mut statement =
        conn.prepare_cached("SELECT status FROM coven_calls WHERE session_id = ?1")?;
    let mut rows = statement.query([session_id])?;
    let mut saw_any = false;
    while let Some(row) = rows.next()? {
        saw_any = true;
        let status: String = row.get(0)?;
        if status == CovenCallStatus::Running.as_str() {
            return Ok(SessionCallPresence::Open);
        }
    }
    Ok(if saw_any {
        SessionCallPresence::ClosedOnly
    } else {
        SessionCallPresence::None
    })
}

/// Whether `settle_session` must reconcile the compatibility copy after
/// inspecting or closing a session's call in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettlementCopyAction {
    /// No call for this session changed or awaits copy publication.
    Skip,
    /// Acquire the copy lock and publish if the copy still lags the store.
    Refresh,
}

/// Decide whether a settlement call must reconcile the compatibility copy.
///
/// A writer that closed the call always publishes. A second writer that sees an
/// already-closed call (or lost the close race on a terminal session) reconciles
/// only when the store's revision is ahead of `copied_revision`, closing the
/// window between a concurrent winner's SQLite commit and its file rename.
pub(super) fn settlement_copy_action(
    presence: SessionCallPresence,
    closed_by_caller: bool,
    session_is_terminal: bool,
    copy_revision_behind: bool,
) -> SettlementCopyAction {
    if closed_by_caller {
        return SettlementCopyAction::Refresh;
    }
    match presence {
        SessionCallPresence::None => SettlementCopyAction::Skip,
        SessionCallPresence::ClosedOnly if copy_revision_behind => SettlementCopyAction::Refresh,
        SessionCallPresence::Open if session_is_terminal && copy_revision_behind => {
            SettlementCopyAction::Refresh
        }
        SessionCallPresence::Open | SessionCallPresence::ClosedOnly => SettlementCopyAction::Skip,
    }
}

/// Whether the store has committed a change that has not yet been recorded as
/// copied to the compatibility file. Pure SQLite read; never opens the file.
pub(super) fn copy_revision_is_behind(conn: &Connection) -> Result<bool> {
    let state = copy_state(conn)?;
    Ok(state.revision != state.copied_revision)
}

/// Close the `running` call of `session_id`. Returns whether one changed.
pub(super) fn close_session_call(
    conn: &Connection,
    session_id: &str,
    closing: &Closing<'_>,
) -> Result<bool> {
    close_where(conn, "session_id", session_id, closing)
}

/// Close one call by its id. Returns whether it changed.
#[cfg(test)]
pub(super) fn close_call(
    coven_home: &Path,
    conn: &Connection,
    call_id: &str,
    closing: &Closing<'_>,
) -> Result<bool> {
    let changed = close_where(conn, "id", call_id, closing)?;
    if changed {
        warn_stale_copy(refresh_copy(coven_home, conn));
    }
    Ok(changed)
}

fn close_where(
    conn: &Connection,
    column: &str,
    value: &str,
    closing: &Closing<'_>,
) -> Result<bool> {
    let transaction = begin(conn)?;
    let changed = transaction
        .execute(
            &format!(
                "UPDATE coven_calls
                 SET status = ?2, ended_at = ?3, artifact = ?4, artifact_truncated = ?5
                 WHERE {column} = ?1 AND status = 'running'"
            ),
            params![
                value,
                closing.status.as_str(),
                closing.ended_at,
                closing.artifact,
                closing.artifact_truncated.then_some(true),
            ],
        )
        .context("failed to close a Coven Call")?;
    if changed == 0 {
        return Ok(false);
    }
    bump_revision(&transaction)?;
    transaction
        .commit()
        .context("failed to commit a closed Coven Call")?;
    Ok(true)
}

// ── Reads ────────────────────────────────────────────────────────────────────

/// The calls `filter` selects, oldest first. Nothing is written.
///
/// Records in a file someone else wrote are part of the answer even though
/// the table does not hold them yet. With no store, or one from before the
/// table existed, the file is all there is.
pub(super) fn read(
    coven_home: &Path,
    conn: Option<&Connection>,
    filter: CallFilter<'_>,
) -> Result<Vec<CovenCallRecord>> {
    let mut deferred = 0;
    let mut calls = match conn {
        Some(conn) if table_exists(conn)? => {
            // One snapshot, so the rows and what the copy is said to hold
            // belong together.
            let snapshot = conn.unchecked_transaction()?;
            if !written_by_someone_else(coven_home, &snapshot)? {
                return select(&snapshot, filter);
            }
            deferred = snapshot.query_row(
                "SELECT count(*) FROM coven_calls WHERE seq >= ?1",
                [DEFERRED],
                |row| row.get::<_, i64>(0),
            )?;
            select(&snapshot, CallFilter::default())?
        }
        _ => Vec::new(),
    };
    let deferred = usize::try_from(deferred)?;
    let first_deferred = calls.len() - deferred;
    let mut places: HashMap<String, usize> = calls
        .iter()
        .enumerate()
        .map(|(place, call)| (call.id.clone(), place))
        .collect();
    for incoming in load_file(&calls_path(coven_home))?.calls {
        match places.get(&incoming.id) {
            None => {
                places.insert(incoming.id.clone(), calls.len());
                calls.push(incoming);
            }
            Some(place) if closes(&calls[*place], &incoming) => {
                let call = &mut calls[*place];
                call.status = incoming.status;
                call.ended_at = incoming.ended_at;
                call.artifact = incoming.artifact;
                call.artifact_truncated = incoming.artifact_truncated;
            }
            Some(_) => {}
        }
    }
    // Newly discovered file rows precede the calls recorded while it was locked.
    calls[first_deferred..].rotate_left(deferred);
    calls.retain(|call| filter.matches(call));
    Ok(calls)
}

fn select(conn: &Connection, filter: CallFilter<'_>) -> Result<Vec<CovenCallRecord>> {
    let mut conditions = Vec::new();
    let mut values = Vec::new();
    if let Some(id) = filter.call_id {
        values.push(id);
        conditions.push(format!("id = ?{}", values.len()));
    }
    if let Some(id) = filter.session_id {
        values.push(id);
        conditions.push(format!("session_id = ?{}", values.len()));
    }
    if let Some(id) = filter.familiar_id {
        values.push(id);
        let at = values.len();
        conditions.push(format!(
            "(caller_familiar_id = ?{at} OR callee_familiar_id = ?{at})"
        ));
    }
    let condition = if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conditions.join(" AND "))
    };
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM coven_calls {condition} ORDER BY seq"
    ))?;
    let calls = statement
        .query_map(rusqlite::params_from_iter(values), from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to read Coven Calls")?;
    Ok(calls)
}

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CovenCallRecord> {
    Ok(CovenCallRecord {
        id: row.get(0)?,
        caller_familiar_id: row.get(1)?,
        callee_familiar_id: row.get(2)?,
        request: row.get(3)?,
        status: row.get(4)?,
        created_at: row.get(5)?,
        ended_at: row.get(6)?,
        session_id: row.get(7)?,
        parent_session_id: row.get(8)?,
        artifact: row.get(9)?,
        artifact_truncated: row.get(10)?,
        status_source: None,
    })
}

fn table_exists(conn: &Connection) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'coven_calls_copy')",
        [],
        |row| row.get(0),
    )
    .context("failed to look for the Coven Calls table")
}

// ── The copy ─────────────────────────────────────────────────────────────────

/// Bring the file and the table together: take in what someone else wrote to
/// the file, then write the file if it does not hold the newest change.
pub(super) fn refresh_copy(coven_home: &Path, conn: &Connection) -> Result<()> {
    refresh_with(coven_home, conn, save_file)
}

#[cfg(test)]
pub(super) fn refresh_copy_with(
    coven_home: &Path,
    conn: &Connection,
    publish: impl FnMut(&Path, &CovenCallsFile) -> Result<String>,
) -> Result<()> {
    refresh_with(coven_home, conn, publish)
}

fn refresh_with(
    coven_home: &Path,
    conn: &Connection,
    mut publish: impl FnMut(&Path, &CovenCallsFile) -> Result<String>,
) -> Result<()> {
    let _writing = lock_ledger(coven_home)?;
    let path = calls_path(coven_home);
    loop {
        // Another writer may have copied this change along with its own. And
        // one that gave up waiting for the lock relies on this one to look
        // again after writing.
        if is_current(&path, &import(coven_home, conn, &mut false)?)? {
            return Ok(());
        }
        let snapshot = conn.unchecked_transaction()?;
        let revision = copy_state(&snapshot)?.revision;
        let calls = select(&snapshot, CallFilter::default())?;
        drop(snapshot);
        let published = publish(&path, &CovenCallsFile { version: 1, calls })?;
        let transaction = begin(conn)?;
        finish_deferred(&transaction)?;
        transaction
            .execute(
                "UPDATE coven_calls_copy SET copied_revision = ?1, copied_file = ?2",
                params![revision, published],
            )
            .context("failed to note which Coven Calls were copied")?;
        transaction.commit()?;
    }
}

/// Whether the file and the table already agree. Does not open the file.
pub(super) fn copy_is_current(coven_home: &Path, conn: &Connection) -> Result<bool> {
    is_current(&calls_path(coven_home), &copy_state(conn)?)
}

fn is_current(path: &Path, state: &CopyState) -> Result<bool> {
    Ok(state.revision == state.copied_revision && file_identity(path)? == state.copied_file)
}

/// Say that the copy is behind. The call itself is safe in the store.
pub(super) fn warn_stale_copy(result: Result<()>) {
    if let Err(error) = result {
        // Not `eprintln!`: it panics when stderr is closed, and this runs on
        // the daemon's settlement worker.
        let _ = writeln!(
            io::stderr(),
            "[coven-calls] warn: the call is stored, but its copy in {} was not updated: {error:#}",
            super::CALLS_FILE
        );
    }
}

/// Take in the records of a file someone else wrote. A file that does not
/// parse changes nothing. The caller holds the ledger lock.
///
/// The records go in a batch at a time, so that a long history does not keep
/// everyone else from writing to the store. The file counts as taken in only
/// with the last batch. Until then reads still add its records themselves,
/// and an import that was cut short starts over without repeating a call.
fn import(coven_home: &Path, conn: &Connection, incomplete: &mut bool) -> Result<CopyState> {
    let path = calls_path(coven_home);
    // Looked at before the file is read. A writer that does not take the lock
    // can replace it in between, and the next look then differs from this one.
    let identity = file_identity(&path)?;
    let before = copy_state(conn)?;
    if identity.is_none() || identity == before.copied_file {
        return Ok(before);
    }
    let file = load_file(&path)?;
    // Only a valid history reserves its place. A damaged file repaired
    // later is a new input and follows calls already stored.
    *incomplete = true;
    // Whether the file already says exactly what the table says.
    let mut same = true;
    for batch in file.calls.chunks(IMPORT_BATCH) {
        let transaction = begin(conn)?;
        for call in batch {
            same &= import_call(&transaction, call)?;
        }
        transaction
            .commit()
            .context("failed to commit imported Coven Calls")?;
    }
    // A session may have exited before its batch was visible. After all
    // batches commit, either this pass or the normal exit callback sees it.
    // A crash before the import marker commits retries this pass on restart.
    for call in &file.calls {
        if is_running(call) {
            if let Some(session) = call.session_id.as_deref() {
                let _ = super::settle_in_store(coven_home, conn, session, None)?;
            }
        }
    }
    let transaction = begin(conn)?;
    finish_deferred(&transaction)?;
    let stored: i64 = transaction
        .query_row("SELECT count(*) FROM coven_calls", [], |row| row.get(0))
        .context("failed to count Coven Calls")?;
    same &= usize::try_from(stored) == Ok(file.calls.len());
    // A call recorded or closed between two batches is not in the file.
    same &= copy_state(&transaction)?.revision == before.revision;
    bump_revision(&transaction)?;
    transaction
        .execute(
            "UPDATE coven_calls_copy
             SET copied_file = ?1,
                 copied_revision = CASE WHEN ?2 THEN revision ELSE copied_revision END",
            params![identity, same],
        )
        .context("failed to note the imported Coven Calls file")?;
    let state = copy_state(&transaction)?;
    transaction
        .commit()
        .context("failed to note the imported Coven Calls file")?;
    *incomplete = false;
    Ok(state)
}

/// Take in one record. Returns whether the table now says what it says.
fn import_call(conn: &Connection, call: &CovenCallRecord) -> Result<bool> {
    let stored = conn
        .prepare_cached(&format!("SELECT {COLUMNS} FROM coven_calls WHERE id = ?1"))?
        .query_row([&call.id], from_row)
        .optional()
        .context("failed to look up an imported Coven Call")?;
    let Some(stored) = stored else {
        insert(conn, call)?;
        return Ok(true);
    };
    if !closes(&stored, call) {
        return Ok(stored == *call);
    }
    conn.execute(
        "UPDATE coven_calls
         SET status = ?2, ended_at = ?3, artifact = ?4, artifact_truncated = ?5
         WHERE id = ?1",
        params![
            call.id,
            call.status,
            call.ended_at,
            call.artifact,
            call.artifact_truncated,
        ],
    )
    .context("failed to close an imported Coven Call")?;
    // Only how it ended was taken from the file.
    Ok(false)
}

/// Whether `incoming` ends a call the table still has as `running`. A closed
/// call is never changed, and never opened again.
fn closes(stored: &CovenCallRecord, incoming: &CovenCallRecord) -> bool {
    is_running(stored) && !is_running(incoming)
}

/// Whether the file exists and is not the one this table was last copied to.
fn written_by_someone_else(coven_home: &Path, conn: &Connection) -> Result<bool> {
    let identity = file_identity(&calls_path(coven_home))?;
    Ok(identity.is_some() && identity != copy_state(conn)?.copied_file)
}

/// What the file looks like without opening it. Every writer replaces the
/// file, so a new one differs in its identity, its time or its size.
pub(super) fn file_identity(path: &Path) -> Result<Option<String>> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect {}", path.display()))
        }
    };
    // Opening a pipe would wait for a writer that may never come.
    anyhow::ensure!(
        metadata.is_file(),
        "{} is not a regular file",
        path.display()
    );
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos());
    #[cfg(unix)]
    let file = std::os::unix::fs::MetadataExt::ino(&metadata);
    #[cfg(not(unix))]
    let file = 0_u64;
    Ok(Some(format!("{}:{modified}:{file}", metadata.len())))
}

fn copy_state(conn: &Connection) -> Result<CopyState> {
    conn.query_row(
        "SELECT revision, copied_revision, copied_file FROM coven_calls_copy WHERE singleton = 1",
        [],
        |row| {
            Ok(CopyState {
                revision: row.get(0)?,
                copied_revision: row.get(1)?,
                copied_file: row.get(2)?,
            })
        },
    )
    .context("failed to read the state of the Coven Calls copy")
}

fn begin(conn: &Connection) -> Result<Transaction<'_>> {
    Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("failed to start writing Coven Calls")
}

fn bump_revision(conn: &Connection) -> Result<()> {
    conn.execute("UPDATE coven_calls_copy SET revision = revision + 1", [])
        .context("failed to count a Coven Calls change")?;
    Ok(())
}

fn last_imported(conn: &Connection) -> Result<i64> {
    Ok(conn
        .prepare_cached("SELECT coalesce(max(seq), 0) FROM coven_calls WHERE seq < ?1")?
        .query_row([DEFERRED], |row| row.get(0))?)
}

// Under the write transaction, move the deferred suffix behind the final
// imported row before marking the copy current. A rollback keeps the suffix.
fn finish_deferred(conn: &Connection) -> Result<()> {
    let last = last_imported(conn)?;
    conn.execute(
        "UPDATE coven_calls SET seq = (seq - ?1) + ?2 WHERE seq >= ?1",
        params![DEFERRED, last],
    )?;
    Ok(())
}

fn insert(conn: &Connection, call: &CovenCallRecord) -> Result<()> {
    insert_at(conn, call, Some(last_imported(conn)? + 1))
}

fn insert_at(conn: &Connection, call: &CovenCallRecord, seq: Option<i64>) -> Result<()> {
    conn.prepare_cached(&format!(
        "INSERT INTO coven_calls ({COLUMNS}, seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
    ))?
    .execute(params![
        call.id,
        call.caller_familiar_id,
        call.callee_familiar_id,
        call.request,
        call.status,
        call.created_at,
        call.ended_at,
        call.session_id,
        call.parent_session_id,
        call.artifact,
        call.artifact_truncated,
        seq,
    ])
    .context("failed to store a Coven Call")?;
    Ok(())
}

// ── Reset ────────────────────────────────────────────────────────────────────

/// Make the file hold every call before `coven reset` moves it or the store
/// away. Returns whether the store holds calls that reset must then forget.
pub(crate) fn prepare_reset(coven_home: &Path) -> Result<bool> {
    let Some(conn) = open_for_reset(coven_home)? else {
        return Ok(false);
    };
    let path = calls_path(coven_home);
    // Reset refuses symlinked state. Writing the copy would replace the link.
    if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        anyhow::bail!("{} is a symbolic link", path.display());
    }
    refresh_copy(coven_home, &conn)?;
    Ok(true)
}

/// Remove every call from the store, after reset moved the file that holds
/// them to its backup.
pub(crate) fn forget_after_reset(coven_home: &Path) -> Result<()> {
    let Some(conn) = open_for_reset(coven_home)? else {
        return Ok(());
    };
    let transaction = begin(&conn)?;
    transaction.execute_batch(
        "DELETE FROM coven_calls;
         UPDATE coven_calls_copy SET copied_revision = revision, copied_file = NULL;",
    )?;
    transaction
        .commit()
        .context("failed to clear Coven Calls from the store")
}

/// The store, if it exists and has the table. Reset must not create a store
/// or bring one up to date.
fn open_for_reset(coven_home: &Path) -> Result<Option<Connection>> {
    let path = crate::api::store_path(coven_home);
    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
        anyhow::bail!("{} is a symbolic link", path.display());
    }
    match crate::store::open_existing_store_read_only(&path)? {
        Some(conn) if table_exists(&conn)? => {}
        _ => return Ok(None),
    }
    crate::store::open_initialized_store(&path).map(Some)
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod tests;
