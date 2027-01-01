// coven_calls.rs — the Coven Calls delegation log.
//
// Every time one familiar dispatches a task to another, `emit_running`
// records a call in the store. When the callee session ends, `settle_session`
// closes the call by `sessionId` with the session's outcome, `endedAt` and
// the result. A closed call is never rewritten.
//
// A session can end without anyone settling its call (a killed launcher, a
// record written by an older Coven). `report_calls` therefore derives the
// status a reader is shown from the session itself and never repairs the
// record: see `docs/API-CONTRACT.md`, "Coven Calls".
//
// Calls are read through `GET /api/v1/coven-calls`. How they are stored, and
// why `~/.coven/cave-coven-calls.json` still holds a copy of all of them, is
// in `coven_calls/ledger.rs`.
//
// Data contract of the copy; the API returns the same records:
//
//   {
//     "version": 1,
//     "calls": [
//       {
//         "id": "<uuid>",
//         "callerFamiliarId": "nova",
//         "calleeFamiliarId": "sage",
//         "request": "<first 300 chars of prompt>",
//         "status": "running" | "completed" | "failed" | "cancelled",
//         "createdAt": "<ISO 8601>",
//         "endedAt": "<ISO 8601>",      // only on terminal records
//         "sessionId": "<uuid>",         // optional callee session linkback
//         "parentSessionId": "<uuid>",   // optional caller session
//         "artifact": "<string>",        // the callee's final assistant text
//         "artifactTruncated": true      // only when `artifact` was cut
//       }
//     ]
//   }
//
// The copy is replaced atomically (tmp file in the same directory +
// `fs::rename`), and its writers are serialized across threads and processes
// by a lock file beside it.

use crate::timestamp::Rfc3339;
use crate::timestamp::UtcTime;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod ledger;

pub(crate) use ledger::{forget_after_reset, prepare_reset, COVEN_CALLS_SCHEMA_SQL};

// ── Constants ────────────────────────────────────────────────────────────────

pub const CALLS_FILE: &str = "cave-coven-calls.json";
const CALLS_TMP_FILE: &str = ".cave-coven-calls.json.tmp";
const CALLS_LOCK_FILE: &str = ".cave-coven-calls.lock";

/// `statusSource` of a status derived from the callee session at read time.
const STATUS_SOURCE_SESSION: &str = "session";

/// Longest wait for another writer of the copy.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(2);

/// Longest JSONL frame a [`ReplyTap`] holds while looking for a reply.
const TAP_LINE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Newest output events read when looking for a session's final reply.
const ARTIFACT_SCAN_MAX_EVENTS: usize = 256;
/// Stored payload bytes read when looking for a session's final reply.
const ARTIFACT_SCAN_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum length of the `request` field (characters, not bytes).
const MAX_REQUEST_CHARS: usize = 300;

/// Named on every read of the ledger through the API. A response that
/// carries it checked each `running` record against its session and applied
/// the filters; one without it comes from a daemon that did neither.
pub const LIFECYCLE_CONTRACT: &str = "coven.calls.lifecycle.v1";

/// Maximum size of the `artifact` field, in UTF-8 bytes.
pub const MAX_ARTIFACT_BYTES: usize = 16 * 1024;

// ── Types ────────────────────────────────────────────────────────────────────

/// Terminal/running status of a delegation call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CovenCallStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    /// Reported, never stored: the ledger says `running` but the callee
    /// session cannot say how the call ended.
    Unknown,
}

impl CovenCallStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    /// The final outcome of a call whose callee session is in
    /// `session_status`, or `None` while the session has none.
    ///
    /// `idle` is a finished turn of a conversation that can take another.
    /// `orphaned` is not final: a late exit still overwrites it with the
    /// harness's real result, and daemon startup orphans every `running`
    /// row, including a live `coven run`.
    fn of_ended_session(session_status: &str) -> Option<Self> {
        match session_status {
            "completed" | "idle" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "killed" | "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// Single delegation event record. Matches `CovenCall` in coven-cave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CovenCallRecord {
    pub id: String,
    pub caller_familiar_id: String,
    pub callee_familiar_id: String,
    /// Prompt/task text, truncated to [`MAX_REQUEST_CHARS`] characters.
    pub request: String,
    pub status: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// `true` when `artifact` was cut at [`MAX_ARTIFACT_BYTES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_truncated: Option<bool>,
    /// The caller's own session, when the launcher named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// Report-only: `"session"` when `status` was derived from the callee
    /// session at read time instead of read from the ledger. Never stored.
    #[serde(default, skip_serializing_if = "Option::is_none", skip_deserializing)]
    pub status_source: Option<String>,
}

/// Top-level calls file wrapper.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CovenCallsFile {
    version: u32,
    calls: Vec<CovenCallRecord>,
}

impl Default for CovenCallsFile {
    fn default() -> Self {
        Self {
            version: 1,
            calls: Vec::new(),
        }
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Record a new `running` call and return its id. Opens the store itself, for
/// a caller that holds no connection to it.
///
/// # Arguments
/// * `coven_home`  — resolved `~/.coven` directory
/// * `caller_id`   — familiar that initiated the delegation
/// * `callee_id`   — target familiar (or `"unknown"` when resolution is deferred)
/// * `request`     — verbatim task text (truncated to 300 chars before storage)
/// * `session_id`  — callee daemon session id, if already known
pub fn emit_running(
    coven_home: &Path,
    caller_id: &str,
    callee_id: &str,
    request: &str,
    session_id: Option<&str>,
) -> Result<String> {
    let conn = crate::store::open_store(&crate::api::store_path(coven_home))?;
    emit_running_from(
        coven_home, &conn, caller_id, callee_id, request, session_id, None,
    )
}

/// [`emit_running`] for a launcher that has the store open and may name the
/// caller's own session.
pub fn emit_running_from(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    caller_id: &str,
    callee_id: &str,
    request: &str,
    session_id: Option<&str>,
    parent_session_id: Option<&str>,
) -> Result<String> {
    // Redacted like stored session output, and before the cut: a secret cut
    // in half is too short to recognize.
    let privacy = crate::privacy::load_config(coven_home).unwrap_or_default();
    let request = crate::privacy::redact_text_with_config(request, &privacy);

    let id = Uuid::new_v4().to_string();
    let record = CovenCallRecord {
        id: id.clone(),
        caller_familiar_id: caller_id.to_string(),
        callee_familiar_id: callee_id.to_string(),
        request: truncate(&request, MAX_REQUEST_CHARS),
        status: CovenCallStatus::Running.as_str().to_string(),
        created_at: now_iso(),
        ended_at: None,
        session_id: session_id.map(str::to_string),
        artifact: None,
        artifact_truncated: None,
        parent_session_id: parent_session_id.map(str::to_string),
        status_source: None,
    };

    ledger::record(coven_home, conn, &record)?;
    Ok(id)
}

/// Close an existing record with a final status (`completed`, `failed` or
/// `cancelled`), `endedAt` and optionally `artifact`. A record that is
/// already closed is left as it is.
///
/// Returns an error if no record with `call_id` exists.
#[cfg(test)]
pub fn emit_terminal(
    coven_home: &Path,
    call_id: &str,
    status: CovenCallStatus,
    ended_at: &str,
    artifact: Option<&str>,
) -> Result<()> {
    let conn = crate::store::open_store(&crate::api::store_path(coven_home))?;
    let one = CallFilter {
        call_id: Some(call_id),
        ..Default::default()
    };
    anyhow::ensure!(
        !ledger::read(coven_home, Some(&conn), one)?.is_empty(),
        "coven call not found: {call_id}"
    );
    let capped = artifact.map(cap_artifact);
    ledger::close_call(
        coven_home,
        &conn,
        call_id,
        &closing(status, ended_at, &capped),
    )?;
    Ok(())
}

/// Close the `running` call of a session that has ended: its status becomes
/// the session's outcome, `endedAt` the time the session ended, and
/// `artifact` the result. `artifact` is the result when the launcher already
/// holds it; otherwise it is read from the session's stored output. Returns
/// whether a record changed.
///
/// Nothing changes while the session is live, orphaned or not in the store,
/// when it has no call, or when its call is already closed. Every path that
/// ends a session can therefore call this without checking first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StoreSettlement {
    presence: ledger::SessionCallPresence,
    session_is_terminal: bool,
    closed_by_caller: bool,
}

pub fn settle_session(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    session_id: &str,
    artifact: Option<&str>,
) -> Result<bool> {
    settle_session_with(coven_home, conn, session_id, artifact, ledger::refresh_copy)
}

#[cfg(test)]
pub(crate) fn settle_session_with_refresh_hook(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    session_id: &str,
    artifact: Option<&str>,
    mut before_publish: impl FnMut(),
) -> Result<bool> {
    settle_session_with(coven_home, conn, session_id, artifact, |path, conn| {
        before_publish();
        ledger::refresh_copy(path, conn)
    })
}

fn settle_session_with(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    session_id: &str,
    artifact: Option<&str>,
    mut refresh: impl FnMut(&Path, &rusqlite::Connection) -> Result<()>,
) -> Result<bool> {
    let outcome = settle_in_store(coven_home, conn, session_id, artifact)?;
    let copy_revision_behind = match outcome.presence {
        ledger::SessionCallPresence::None => false,
        ledger::SessionCallPresence::ClosedOnly => ledger::copy_revision_is_behind(conn)?,
        ledger::SessionCallPresence::Open if outcome.closed_by_caller => true,
        ledger::SessionCallPresence::Open if outcome.session_is_terminal => {
            ledger::copy_revision_is_behind(conn)?
        }
        ledger::SessionCallPresence::Open => false,
    };
    if ledger::settlement_copy_action(
        outcome.presence,
        outcome.closed_by_caller,
        outcome.session_is_terminal,
        copy_revision_behind,
    ) == ledger::SettlementCopyAction::Refresh
    {
        ledger::warn_stale_copy(refresh(coven_home, conn));
    }
    Ok(outcome.closed_by_caller)
}

// Import already holds the copy lock. Reuse the same terminal status and
// artifact rules there, leaving the single copy rewrite to the importer.
fn settle_in_store(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    session_id: &str,
    artifact: Option<&str>,
) -> Result<StoreSettlement> {
    // The daemon asks this for every session that exits, and most have no
    // call: that costs one indexed lookup however many calls are stored.
    let presence = ledger::session_call_presence(conn, session_id)?;
    if presence != ledger::SessionCallPresence::Open {
        return Ok(StoreSettlement {
            presence,
            session_is_terminal: false,
            closed_by_caller: false,
        });
    }
    let Some(session) = crate::store::get_session(conn, session_id)? else {
        return Ok(StoreSettlement {
            presence,
            session_is_terminal: false,
            closed_by_caller: false,
        });
    };
    let Some(status) = CovenCallStatus::of_ended_session(&session.status) else {
        return Ok(StoreSettlement {
            presence,
            session_is_terminal: false,
            closed_by_caller: false,
        });
    };
    // Joining stored chunks can reconstruct a secret that no individual event
    // contained in full.
    let artifact = match artifact {
        Some(artifact) => Some(artifact.to_owned()),
        None => final_assistant_text(conn, session_id)?,
    };
    let privacy = crate::privacy::load_config(coven_home).unwrap_or_default();
    let artifact = artifact.map(|text| crate::privacy::redact_text_with_config(&text, &privacy));
    let capped = artifact.as_deref().map(cap_artifact);
    let closed_by_caller = ledger::close_session_call(
        conn,
        session_id,
        &closing(status, &session.updated_at, &capped),
    )?;
    Ok(StoreSettlement {
        presence,
        session_is_terminal: true,
        closed_by_caller,
    })
}

/// How a call ended, with its result already cut by [`cap_artifact`].
fn closing<'a>(
    status: CovenCallStatus,
    ended_at: &'a str,
    artifact: &'a Option<(String, bool)>,
) -> ledger::Closing<'a> {
    ledger::Closing {
        status,
        ended_at,
        artifact: artifact.as_ref().map(|(text, _)| text.as_str()),
        artifact_truncated: artifact.as_ref().is_some_and(|(_, cut)| *cut),
    }
}

/// Bring the store and the compatibility copy together when the daemon
/// starts: take in what an older Coven wrote while this one was not running,
/// and write a copy that an interrupted run left behind.
///
/// Taking in a long history takes longer than a client waits for the daemon
/// to answer, so that work is not part of starting. The returned thread is
/// `None` when there is nothing to do.
pub fn reconcile_copy_at_start(coven_home: &Path) -> Option<std::thread::JoinHandle<()>> {
    let current = crate::store::open_store(&crate::api::store_path(coven_home))
        .and_then(|conn| ledger::copy_is_current(coven_home, &conn));
    if matches!(current, Ok(true)) {
        return None;
    }
    let home = coven_home.to_path_buf();
    let started = std::thread::Builder::new()
        .name("coven-calls-copy".into())
        .spawn(move || warn_not_reconciled(reconcile_copy(&home)));
    match started {
        Ok(thread) => Some(thread),
        Err(error) => {
            warn_not_reconciled(Err(error.into()));
            None
        }
    }
}

fn reconcile_copy(coven_home: &Path) -> Result<()> {
    let conn = crate::store::open_store(&crate::api::store_path(coven_home))?;
    ledger::refresh_copy(coven_home, &conn)
}

fn warn_not_reconciled(result: Result<()>) {
    if let Err(error) = result {
        let _ = writeln!(
            io::stderr(),
            "[coven-calls] warn: the store and {CALLS_FILE} were not reconciled: {error:#}"
        );
    }
}

/// [`settle_session`] for a path that must not fail because the ledger
/// could not be written: the session has already ended.
pub fn settle_session_or_warn(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    session_id: &str,
    artifact: Option<&str>,
) {
    if let Err(error) = settle_session(coven_home, conn, session_id, artifact) {
        // Not `eprintln!`: it panics when stderr is closed, and this runs on
        // the daemon's settlement worker.
        let _ = writeln!(
            io::stderr(),
            "[coven-calls] warn: failed to close the call of session {session_id}: {error:#}"
        );
    }
}

/// The calls a reader is shown, oldest first.
///
/// A record the ledger still says is `running` is checked against its callee
/// session, and nothing is written:
/// - the session ended: the call reports that outcome and when it ended;
/// - the session is `orphaned` or not in the store: the call reports
///   `unknown`, because nothing can say how it ended;
/// - the session is live, or the record names no session: as recorded.
///
/// A status derived this way carries `statusSource: "session"`. With no
/// store, `conn` is `None` and no session is in it.
pub fn report_calls(
    coven_home: &Path,
    conn: Option<&rusqlite::Connection>,
    filter: CallFilter<'_>,
) -> Result<Vec<CovenCallRecord>> {
    let mut calls = ledger::read(coven_home, conn, filter)?;
    for call in calls.iter_mut().filter(|call| is_running(call)) {
        let Some(session_id) = call.session_id.as_deref() else {
            continue;
        };
        let session = match conn {
            Some(conn) => crate::store::get_session(conn, session_id)?,
            None => None,
        };
        let derived = match session.as_ref().map(|session| session.status.as_str()) {
            Some("created" | "running") => continue,
            Some(status) => CovenCallStatus::of_ended_session(status),
            None => None,
        };
        call.status = derived
            .unwrap_or(CovenCallStatus::Unknown)
            .as_str()
            .to_string();
        call.ended_at = match (derived, session, conn) {
            (Some(_), Some(session), Some(conn)) => session_ended_at(conn, &session)?,
            _ => None,
        };
        call.status_source = Some(STATUS_SOURCE_SESSION.to_string());
    }
    Ok(calls)
}

/// When an ended session ended, for a call that was not closed at the time.
///
/// The session's exit event says so when there is one. Otherwise it is the
/// session's last update, unless the session was archived since: archiving
/// rewrites that time, and then nothing says when the session ended.
fn session_ended_at(
    conn: &rusqlite::Connection,
    session: &crate::store::SessionRecord,
) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    let newest_event = conn
        .query_row(
            "SELECT kind, created_at FROM events WHERE session_id = ?1
             ORDER BY created_at DESC LIMIT 1",
            [&session.id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .context("failed to read the session's newest event")?;
    Ok(match newest_event {
        Some((kind, exited_at)) if kind == "exit" => Some(exited_at),
        _ if session.archived_at.is_none() => Some(session.updated_at.clone()),
        _ => None,
    })
}

/// Cut `text` to at most [`MAX_ARTIFACT_BYTES`] bytes on a character
/// boundary. Returns the text and whether it was cut.
pub(crate) fn cap_artifact(text: &str) -> (String, bool) {
    if text.len() <= MAX_ARTIFACT_BYTES {
        return (text.to_string(), false);
    }
    let mut end = MAX_ARTIFACT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

/// The closed calls of the compatibility copy, for a store that cannot be
/// opened. `None` when a selected call needs its session to say how it ended.
pub fn closed_calls_in_copy(
    coven_home: &Path,
    filter: CallFilter<'_>,
) -> Result<Option<Vec<CovenCallRecord>>> {
    let calls = ledger::read(coven_home, None, filter)?;
    let decided = calls
        .iter()
        .all(|call| !is_running(call) || call.session_id.is_none());
    Ok(decided.then_some(calls))
}

/// Every call as stored, with no status derived from a session.
#[cfg(test)]
pub fn load_calls(coven_home: &Path) -> Result<Vec<CovenCallRecord>> {
    let conn = crate::store::open_existing_store_read_only(&crate::api::store_path(coven_home))?;
    ledger::read(coven_home, conn.as_ref(), CallFilter::default())
}

/// Stable codes of the refusals of `coven run --caller-familiar`. Each one
/// ends the error message in parentheses, and none of them starts a session.
pub mod rejection {
    /// `--caller-familiar` without `--familiar`: a call needs a callee.
    pub const REQUIRES_FAMILIAR: &str = "caller_familiar_requires_familiar";
    /// The caller and the callee are the same familiar.
    pub const IS_CALLEE: &str = "caller_familiar_is_callee";
    /// The caller is not declared in familiars.toml.
    pub const UNKNOWN_CALLER: &str = "unknown_caller_familiar";
    /// The callee is not declared in familiars.toml.
    pub const UNKNOWN_FAMILIAR: &str = "unknown_familiar";
    /// `--parent-session` names no session in the store.
    pub const UNKNOWN_PARENT: &str = "unknown_parent_session";
    /// `--parent-session` names a session of a familiar other than the caller.
    pub const PARENT_MISMATCH: &str = "parent_session_familiar_mismatch";
    /// The ledger could not be written, so the harness was not started.
    pub const RECORD_FAILED: &str = "call_record_failed";

    pub fn error(code: &str, message: impl std::fmt::Display) -> anyhow::Error {
        anyhow::anyhow!("{message} ({code})")
    }
}

/// A call `coven run --caller-familiar` has checked and may record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCall {
    pub caller_familiar_id: String,
    pub callee_familiar_id: String,
    pub parent_session_id: Option<String>,
}

/// Check the call a `coven run` asks to record. `callee` is the familiar the
/// run was resolved for, if any. `Ok(None)` means no call was asked for.
///
/// Coven records who called whom; it does not decide who may. This checks
/// only that the record would be well formed.
pub fn check_run_call(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    callee: Option<&str>,
    caller: Option<&str>,
    parent_session: Option<&str>,
) -> Result<Option<RunCall>> {
    let Some(caller) = caller.map(str::trim) else {
        return Ok(None);
    };
    let Some(callee) = callee else {
        return Err(rejection::error(
            rejection::REQUIRES_FAMILIAR,
            "--caller-familiar records a call to a familiar; pass the callee with --familiar <ID>",
        ));
    };
    if caller == callee {
        return Err(rejection::error(
            rejection::IS_CALLEE,
            format!("familiar `{caller}` cannot call itself"),
        ));
    }
    if caller.is_empty() || crate::familiar_identity::resolve(coven_home, caller)?.is_none() {
        return Err(rejection::error(
            rejection::UNKNOWN_CALLER,
            format!("caller familiar `{caller}` is not declared in familiars.toml"),
        ));
    }
    if let Some(parent) = parent_session {
        let Some(session) = crate::store::get_session(conn, parent)? else {
            return Err(rejection::error(
                rejection::UNKNOWN_PARENT,
                format!("parent session `{parent}` is not in the local store"),
            ));
        };
        if session
            .familiar_id
            .as_deref()
            .is_some_and(|owner| owner != caller)
        {
            return Err(rejection::error(
                rejection::PARENT_MISMATCH,
                format!("parent session `{parent}` does not belong to caller familiar `{caller}`"),
            ));
        }
    }
    Ok(Some(RunCall {
        caller_familiar_id: caller.to_string(),
        callee_familiar_id: callee.to_string(),
        parent_session_id: parent_session.map(str::to_string),
    }))
}

/// Which calls a read returns. Empty means all of them.
#[derive(Debug, Clone, Copy, Default)]
pub struct CallFilter<'a> {
    /// Only the call whose callee session is this id.
    pub session_id: Option<&'a str>,
    /// Only calls this familiar made or received.
    pub familiar_id: Option<&'a str>,
    /// Only the call with this id.
    pub call_id: Option<&'a str>,
}

/// A call `coven run` recorded for its own session, until the run has given
/// that session a final status.
pub struct OpenRunCall<'a> {
    coven_home: &'a Path,
    conn: &'a rusqlite::Connection,
    session_id: &'a str,
}

impl<'a> OpenRunCall<'a> {
    pub fn new(coven_home: &'a Path, conn: &'a rusqlite::Connection, session_id: &'a str) -> Self {
        Self {
            coven_home,
            conn,
            session_id,
        }
    }

    /// Close the call now that the session has its final status. `reply` is
    /// the result when the run holds it; otherwise it is read from the
    /// session's stored output.
    pub fn settle(&self, reply: Option<&str>) {
        settle_session_or_warn(self.coven_home, self.conn, self.session_id, reply);
    }
}

/// A run that returns without giving its session a final status has stopped
/// on an error, and nothing else will end that session: it would stay
/// `running`, and its call with it. A session that already has its final
/// status, and a call that is already closed, are left as they are.
impl Drop for OpenRunCall<'_> {
    fn drop(&mut self) {
        let _ = crate::store::update_session_terminal_if_active(
            self.conn,
            self.session_id,
            "failed",
            None,
            &UtcTime::now().nanos_z(),
        );
        self.settle(None);
    }
}

impl CallFilter<'_> {
    fn matches(&self, call: &CovenCallRecord) -> bool {
        self.call_id.is_none_or(|id| call.id == id)
            && self
                .session_id
                .is_none_or(|id| call.session_id.as_deref() == Some(id))
            && self
                .familiar_id
                .is_none_or(|id| call.caller_familiar_id == id || call.callee_familiar_id == id)
    }
}

// ── Private helpers ───────────────────────────────────────────────────────────

pub(crate) fn calls_path(coven_home: &Path) -> PathBuf {
    coven_home.join(CALLS_FILE)
}

fn is_running(call: &CovenCallRecord) -> bool {
    call.status == CovenCallStatus::Running.as_str()
}

/// Held while the copy is read and replaced. Released when dropped.
struct LedgerLock(fs::File);

impl Drop for LedgerLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn lock_ledger(coven_home: &Path) -> Result<LedgerLock> {
    if !coven_home.is_dir() {
        crate::durable_fs::create_dir_all(coven_home)
            .with_context(|| format!("failed to create dir {}", coven_home.display()))?;
    }
    let path = coven_home.join(CALLS_LOCK_FILE);
    let file = crate::state_lock::open_lock_file(&path)?;
    // A holder keeps the lock while it rewrites the copy. The wait is bounded
    // so a stopped holder cannot stall the daemon.
    let waiting_since = std::time::Instant::now();
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(LedgerLock(file)),
            Err(error) if crate::state_lock::is_lock_contended(&error) => {
                if waiting_since.elapsed() >= LOCK_WAIT {
                    anyhow::bail!(
                        "the Coven Calls copy stayed locked for {:?}: {}",
                        waiting_since.elapsed(),
                        path.display()
                    );
                }
                std::thread::sleep(LOCK_RETRY);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("failed to lock {}", path.display()))
            }
        }
    }
}

/// The text a session's harness last reported as its reply: the newest
/// `result` frame's `result`, or else the text of the newest top-level
/// `assistant` frame. `None` when the stored output holds neither, as with a
/// harness that prints plain text.
///
/// Only the newest output within a fixed budget is read, so a reply older
/// than that reads as absent rather than stale.
fn final_assistant_text(conn: &rusqlite::Connection, session_id: &str) -> Result<Option<String>> {
    // Identities and sizes only; payloads load one row at a time below.
    let mut statement = conn.prepare(
        "SELECT rowid, octet_length(payload_json), kind FROM events
         WHERE session_id = ?1 AND kind IN ('output', 'output_truncated') ORDER BY rowid DESC",
    )?;
    let mut rows = statement.query([session_id])?;
    let mut window = Vec::new();
    let mut bytes = ARTIFACT_SCAN_MAX_BYTES;
    while let Some(row) = rows.next()? {
        // Nothing before the newest gap can establish the final reply.
        if row.get::<_, String>(2)? == "output_truncated" {
            break;
        }
        let size = u64::try_from(row.get::<_, i64>(1)?).unwrap_or_default();
        if window.len() == ARTIFACT_SCAN_MAX_EVENTS || size > bytes {
            break;
        }
        bytes -= size;
        window.push(row.get::<_, i64>(0)?);
    }
    drop(rows);

    let mut lines = crate::main_session_transcript::OutputLines::default();
    let mut scan = ReplyScan::default();
    for seq in window.into_iter().rev() {
        let payload = crate::main_session_transcript::event_payload(conn, seq)?;
        for line in lines.feed(&payload) {
            scan.line(&line);
        }
    }
    // The session has ended, so EOF terminates any remaining output line.
    for line in lines.feed(r#"{"data":"\n"}"#) {
        scan.line(&line);
    }
    Ok(scan.reply())
}

/// Follows a harness's JSONL frames and keeps the reply it last reported.
#[derive(Default)]
struct ReplyScan {
    /// What the last finished turn reported.
    finished: Option<String>,
    /// The assistant text of the turn in progress.
    current: Option<String>,
}

impl ReplyScan {
    fn line(&mut self, line: &str) {
        match reply(line) {
            Some(Reply::User) => {
                self.finished = None;
                self.current = None;
            }
            Some(Reply::Assistant(text)) => self.current = Some(text),
            Some(Reply::TextDelta(text)) => {
                let current = self.current.get_or_insert_with(String::new);
                let mut end = text
                    .len()
                    .min(TAP_LINE_MAX_BYTES.saturating_sub(current.len()));
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                current.push_str(&text[..end]);
            }
            // A result frame ends a turn. Its own text is that turn's reply,
            // or else the assistant text of the same turn. A turn that
            // reported neither has no reply: an earlier turn's is not its.
            Some(Reply::Result(text)) => {
                self.finished = text
                    .or(self.current.take())
                    .filter(|text| !text.trim().is_empty());
            }
            None => {}
        }
    }

    fn reply(self) -> Option<String> {
        self.current
            .filter(|text| !text.trim().is_empty())
            .or(self.finished)
    }
}

/// A writer that passes a run's JSONL frames through unchanged and keeps the
/// reply the harness last reported in them. For a launcher whose run stores
/// no output events, so [`settle_session`] has nothing to read.
pub struct ReplyTap<W> {
    inner: W,
    line: Vec<u8>,
    /// The current line outgrew [`TAP_LINE_MAX_BYTES`] and is being skipped.
    oversized: bool,
    scan: std::rc::Rc<std::cell::RefCell<ReplyScan>>,
}

/// The reply a [`ReplyTap`] has seen, readable after the tap is dropped.
#[derive(Clone, Default)]
pub struct TappedReply(std::rc::Rc<std::cell::RefCell<ReplyScan>>);

impl TappedReply {
    pub fn tap<W: io::Write>(&self, inner: W) -> ReplyTap<W> {
        ReplyTap {
            inner,
            line: Vec::new(),
            oversized: false,
            scan: std::rc::Rc::clone(&self.0),
        }
    }

    pub fn take(&self) -> Option<String> {
        self.0.take().reply()
    }
}

impl<W: io::Write> io::Write for ReplyTap<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        for byte in &bytes[..written] {
            if *byte == b'\n' {
                if self.oversized {
                    // The skipped frame may have been the reply, so whatever
                    // was kept before it is no longer known to be the last.
                    *self.scan.borrow_mut() = ReplyScan::default();
                } else if let Ok(line) = std::str::from_utf8(&self.line) {
                    self.scan.borrow_mut().line(line);
                }
                self.line.clear();
                self.oversized = false;
            } else if !self.oversized {
                if self.line.len() == TAP_LINE_MAX_BYTES {
                    self.oversized = true;
                    self.line = Vec::new();
                } else {
                    self.line.push(*byte);
                }
            }
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

enum Reply {
    /// The start of a new top-level turn.
    User,
    /// The end of a turn, with the reply the frame carries, if any.
    Result(Option<String>),
    /// Assistant text, never empty.
    Assistant(String),
    /// A streamed piece of the current turn's reply.
    TextDelta(String),
}

fn reply(line: &str) -> Option<Reply> {
    let frame: serde_json::Value = serde_json::from_str(line).ok()?;
    let said = |text: &str| (!text.trim().is_empty()).then(|| text.to_string());
    let top_level = frame
        .get("parent_tool_use_id")
        .is_none_or(serde_json::Value::is_null);
    match frame.get("type")?.as_str()? {
        "user"
            if top_level
                && !frame
                    .get("message")
                    .and_then(|message| message.get("content"))
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|blocks| {
                        blocks.iter().any(|block| {
                            block.get("type").and_then(serde_json::Value::as_str)
                                == Some("tool_result")
                        })
                    }) =>
        {
            Some(Reply::User)
        }
        "text_delta" if top_level => frame
            .get("text")
            .and_then(serde_json::Value::as_str)
            .map(|text| Reply::TextDelta(text.to_owned())),
        "result" => Some(Reply::Result(
            frame
                .get("result")
                .and_then(serde_json::Value::as_str)
                .and_then(said),
        )),
        // A subagent's frame describes another conversation.
        "assistant" if top_level => {
            let blocks = frame.get("message")?.get("content")?.as_array()?;
            let text: Vec<&str> = blocks
                .iter()
                .filter(|block| block.get("type").and_then(|kind| kind.as_str()) == Some("text"))
                .filter_map(|block| block.get("text")?.as_str())
                .collect();
            said(&text.join("")).map(Reply::Assistant)
        }
        _ => None,
    }
}

fn parse_file(path: &Path, raw: &str) -> Result<CovenCallsFile> {
    serde_json::from_str(raw).with_context(|| format!("failed to parse {}", path.display()))
}

fn load_file(path: &Path) -> Result<CovenCallsFile> {
    match fs::read_to_string(path) {
        Ok(raw) => parse_file(path, &raw),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(CovenCallsFile::default()),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn save_file(path: &Path, file: &CovenCallsFile) -> Result<String> {
    // Ensure parent directory exists.
    if let Some(parent) = path.parent() {
        if !parent.is_dir() {
            crate::durable_fs::create_dir_all(parent)
                .with_context(|| format!("failed to create dir {}", parent.display()))?;
        }
    }

    // Atomic write: tmp in same dir → rename.
    let tmp = path.with_file_name(CALLS_TMP_FILE);
    let json = serde_json::to_string_pretty(file).context("serialise calls file")?;
    // Synced before it replaces the ledger: every reader and writer fails on
    // a ledger that a crash left half written.
    let mut staged =
        fs::File::create(&tmp).with_context(|| format!("failed to create {}", tmp.display()))?;
    staged
        .write_all(json.as_bytes())
        .and_then(|()| staged.sync_all())
        .with_context(|| format!("failed to write tmp {}", tmp.display()))?;
    drop(staged);
    // Identify the bytes we wrote, not a replacement that could arrive
    // immediately after publication. Windows finalizes mtime on close.
    let identity = ledger::file_identity(&tmp)?.context("staged calls copy disappeared")?;
    fs::rename(&tmp, path)
        .with_context(|| format!("failed to rename {} → {}", tmp.display(), path.display()))?;
    Ok(identity)
}

fn now_iso() -> String {
    UtcTime::now().millis_z()
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let t: String = s.chars().take(max_chars).collect();
        format!("{t}…")
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emit_running_creates_file_and_returns_id() {
        let dir = tempfile::tempdir().unwrap();
        let id = emit_running(dir.path(), "nova", "sage", "Research this", Some("sess-1")).unwrap();
        assert!(!id.is_empty(), "call id should be a non-empty string");

        let path = calls_path(dir.path());
        assert!(path.exists(), "calls file must exist after emit_running");
        let file = load_file(&path).unwrap();
        assert_eq!(file.version, 1);
        assert_eq!(file.calls.len(), 1);
        let r = &file.calls[0];
        assert_eq!(r.id, id);
        assert_eq!(r.caller_familiar_id, "nova");
        assert_eq!(r.callee_familiar_id, "sage");
        assert_eq!(r.request, "Research this");
        assert_eq!(r.status, "running");
        assert_eq!(r.session_id.as_deref(), Some("sess-1"));
        assert!(r.ended_at.is_none());
    }

    #[test]
    fn emit_terminal_patches_record() {
        let dir = tempfile::tempdir().unwrap();
        let id = emit_running(dir.path(), "nova", "sage", "Do a thing", None).unwrap();
        emit_terminal(
            dir.path(),
            &id,
            CovenCallStatus::Completed,
            "2026-06-05T12:00:00.000Z",
            Some("result.md"),
        )
        .unwrap();

        let calls = load_calls(dir.path()).unwrap();
        assert_eq!(calls.len(), 1);
        let r = &calls[0];
        assert_eq!(r.status, "completed");
        assert_eq!(r.ended_at.as_deref(), Some("2026-06-05T12:00:00.000Z"));
        assert_eq!(r.artifact.as_deref(), Some("result.md"));
    }

    #[test]
    fn emit_terminal_errors_on_missing_id() {
        let dir = tempfile::tempdir().unwrap();
        let err = emit_terminal(
            dir.path(),
            "no-such-id",
            CovenCallStatus::Failed,
            "2026-06-05T12:00:00.000Z",
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("not found"),
            "error should mention not found, got: {err}"
        );
    }

    #[test]
    fn load_calls_returns_empty_when_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let calls = load_calls(dir.path()).unwrap();
        assert!(calls.is_empty());
    }

    #[test]
    fn concurrent_emits_do_not_corrupt() {
        // Sequential writes on the same directory — both records must survive.
        let dir = tempfile::tempdir().unwrap();
        let id1 = emit_running(dir.path(), "nova", "sage", "Task A", Some("s1")).unwrap();
        let id2 = emit_running(dir.path(), "nova", "cody", "Task B", Some("s2")).unwrap();
        let calls = load_calls(dir.path()).unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().any(|c| c.id == id1), "id1 must be present");
        assert!(calls.iter().any(|c| c.id == id2), "id2 must be present");
    }

    #[test]
    fn request_is_truncated_to_300_chars() {
        let dir = tempfile::tempdir().unwrap();
        let long = "x".repeat(500);
        let _id = emit_running(dir.path(), "a", "b", &long, None).unwrap();
        let calls = load_calls(dir.path()).unwrap();
        let req = &calls[0].request;
        assert!(
            req.chars().count() <= 302,
            "request too long: {} chars",
            req.chars().count()
        );
        assert!(req.ends_with('…'));
    }
    /// The request excerpt is shown wherever the ledger is, so it passes the
    /// same redaction as the result and as stored session output. The key is
    /// built here so no key-shaped literal sits in the source.
    #[test]
    fn a_recorded_request_is_redacted_like_stored_output() {
        let dir = tempfile::tempdir().unwrap();
        let secret = format!("sk-ant-{}", "c".repeat(40));

        emit_running(
            dir.path(),
            "a",
            "b",
            &format!("Upload with {secret} and report back."),
            None,
        )
        .unwrap();

        let request = &load_calls(dir.path()).unwrap()[0].request;
        assert!(!request.contains(&secret), "{request}");
        assert!(request.starts_with("Upload with "), "{request}");
        assert!(request.ends_with(" and report back."), "{request}");
    }

    /// Cutting first would leave the start of a secret that the cut made too
    /// short to recognize.
    #[test]
    fn a_secret_that_crosses_the_request_limit_leaves_no_part_behind() {
        let dir = tempfile::tempdir().unwrap();
        let secret = format!("sk-ant-{}", "c".repeat(40));
        let prompt = format!(
            "{} {secret} trailing words",
            "x".repeat(MAX_REQUEST_CHARS - 12)
        );

        emit_running(dir.path(), "a", "b", &prompt, None).unwrap();

        let request = &load_calls(dir.path()).unwrap()[0].request;
        assert!(!request.contains("sk-ant-"), "{request}");
    }

    // ── Lifecycle (#1914) ────────────────────────────────────────────────────

    const STARTED: &str = "2026-12-06T10:00:00.000Z";
    const ENDED: &str = "2026-12-06T10:05:00.000Z";

    struct Home {
        dir: tempfile::TempDir,
        conn: rusqlite::Connection,
    }

    impl Home {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let conn = crate::store::open_store(&crate::api::store_path(dir.path())).unwrap();
            Self { dir, conn }
        }

        fn path(&self) -> &Path {
            self.dir.path()
        }

        /// A callee session in `status`, last updated at [`ENDED`].
        fn session(&self, id: &str, status: &str) {
            let mut record = crate::session_launch::new_session_record(
                crate::session_launch::NewSessionParams {
                    id: id.to_string(),
                    project_root: "/tmp/project".to_string(),
                    harness: "claude".to_string(),
                    title: "callee".to_string(),
                    status: status.to_string(),
                    now: STARTED.to_string(),
                    conversation_id: None,
                    familiar_id: Some("sage".to_string()),
                    execution_binding: None,
                    labels: Vec::new(),
                    visibility: None,
                },
            );
            record.updated_at = ENDED.to_string();
            crate::store::insert_session(&self.conn, &record).unwrap();
        }

        fn set_status(&self, id: &str, status: &str, at: &str) {
            crate::store::update_session_status(&self.conn, id, status, None, at).unwrap();
        }

        /// One stored chunk of the session's stdout.
        fn output(&self, session: &str, data: &str) {
            crate::store::insert_event_with_privacy(
                &self.conn,
                self.path(),
                &crate::store::EventRecord {
                    seq: 0,
                    id: Uuid::new_v4().to_string(),
                    session_id: session.to_string(),
                    kind: "output".to_string(),
                    payload_json: serde_json::json!({ "data": data }).to_string(),
                    created_at: ENDED.to_string(),
                },
            )
            .unwrap();
        }

        /// The marker the event writer stores where it dropped output.
        fn output_gap(&self, session: &str) {
            crate::store::insert_event_with_privacy(
                &self.conn,
                self.path(),
                &crate::store::EventRecord {
                    seq: 0,
                    id: Uuid::new_v4().to_string(),
                    session_id: session.to_string(),
                    kind: "output_truncated".to_string(),
                    payload_json: serde_json::json!({ "droppedBytes": 1 }).to_string(),
                    created_at: ENDED.to_string(),
                },
            )
            .unwrap();
        }

        fn call(&self, session: &str) -> String {
            emit_running(self.path(), "nova", "sage", "Research this", Some(session)).unwrap()
        }

        fn stored(&self, call_id: &str) -> CovenCallRecord {
            load_calls(self.path())
                .unwrap()
                .into_iter()
                .find(|call| call.id == call_id)
                .expect("call is in the ledger")
        }

        fn reported(&self, filter: CallFilter<'_>) -> Vec<CovenCallRecord> {
            report_calls(self.path(), Some(&self.conn), filter).unwrap()
        }

        fn reported_one(&self, call_id: &str) -> CovenCallRecord {
            self.reported(CallFilter::default())
                .into_iter()
                .find(|call| call.id == call_id)
                .expect("call is reported")
        }
    }

    fn assistant_frame(text: &str) -> String {
        serde_json::json!({
            "type": "assistant",
            "message": { "role": "assistant", "content": [{ "type": "text", "text": text }] },
        })
        .to_string()
            + "\n"
    }

    #[test]
    fn settling_closes_the_call_with_the_outcome_of_each_way_a_session_ends() {
        for (session_status, call_status) in [
            ("completed", "completed"),
            ("idle", "completed"),
            ("failed", "failed"),
            ("killed", "cancelled"),
            ("cancelled", "cancelled"),
        ] {
            let home = Home::new();
            home.session("sess-1", session_status);
            let call_id = home.call("sess-1");

            let changed = settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

            let call = home.stored(&call_id);
            assert!(changed, "session `{session_status}` must close its call");
            assert_eq!(call.status, call_status, "session `{session_status}`");
            assert_eq!(
                call.ended_at.as_deref(),
                Some(ENDED),
                "session `{session_status}`: the call ends when its session did"
            );
        }
    }

    #[test]
    fn settling_leaves_the_call_running_while_the_session_has_no_final_outcome() {
        // `orphaned` is not final: a late exit still overwrites it with the
        // harness's real result, and daemon startup orphans live `coven run`
        // sessions.
        for session_status in ["created", "running", "orphaned"] {
            let home = Home::new();
            home.session("sess-1", session_status);
            let call_id = home.call("sess-1");

            let changed = settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

            let call = home.stored(&call_id);
            assert!(
                !changed,
                "session `{session_status}` must not close its call"
            );
            assert_eq!(call.status, "running", "session `{session_status}`");
            assert!(call.ended_at.is_none(), "session `{session_status}`");
        }
    }

    #[test]
    fn settling_a_session_that_is_not_in_the_store_changes_nothing() {
        let home = Home::new();
        let call_id = home.call("sess-gone");

        let changed = settle_session(home.path(), &home.conn, "sess-gone", None).unwrap();

        assert!(!changed);
        assert_eq!(home.stored(&call_id).status, "running");
    }

    #[test]
    fn a_closed_call_is_never_rewritten() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        assert!(settle_session(home.path(), &home.conn, "sess-1", Some("first result")).unwrap());

        // The session row changes afterwards; the call must not follow it.
        home.set_status("sess-1", "failed", "2026-12-06T11:00:00.000Z");
        let changed = settle_session(home.path(), &home.conn, "sess-1", Some("second")).unwrap();
        emit_terminal(
            home.path(),
            &call_id,
            CovenCallStatus::Cancelled,
            "2026-12-06T12:00:00.000Z",
            Some("third"),
        )
        .unwrap();

        let call = home.stored(&call_id);
        assert!(!changed, "a second settle reports no change");
        assert_eq!(call.status, "completed");
        assert_eq!(call.ended_at.as_deref(), Some(ENDED));
        assert_eq!(call.artifact.as_deref(), Some("first result"));
    }

    #[test]
    fn settling_closes_only_the_call_of_that_session() {
        let home = Home::new();
        home.session("sess-1", "completed");
        home.session("sess-2", "completed");
        let first = home.call("sess-1");
        let second = home.call("sess-2");

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        assert_eq!(home.stored(&first).status, "completed");
        assert_eq!(home.stored(&second).status, "running");
    }

    #[test]
    fn import_settles_a_session_that_exited_before_its_call_was_visible() {
        let home = Home::new();
        let old = Home::new();
        let id = old.call("legacy");
        fs::copy(calls_path(old.path()), calls_path(home.path())).unwrap();
        home.session("legacy", "completed");
        home.output("legacy", &assistant_frame("Finished during import."));
        assert!(!settle_session(home.path(), &home.conn, "legacy", None).unwrap());
        reconcile_copy(home.path()).unwrap();
        let call = home.stored(&id);
        assert_eq!(call.status, "completed");
        assert_eq!(call.artifact.as_deref(), Some("Finished during import."));
        assert!(call.ended_at.is_some());
        assert_eq!(load_file(&calls_path(home.path())).unwrap().calls, [call]);
        assert!(!settle_session(home.path(), &home.conn, "legacy", None).unwrap());
    }

    #[test]
    fn the_artifact_is_the_sessions_final_assistant_text() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        // One line split across two stored chunks, then the final reply.
        let early = assistant_frame("Looking into it.");
        let (head, tail) = early.split_at(20);
        home.output("sess-1", head);
        home.output("sess-1", tail);
        home.output("sess-1", &assistant_frame("The answer is 42."));

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        let call = home.stored(&call_id);
        assert_eq!(call.artifact.as_deref(), Some("The answer is 42."));
        assert_eq!(call.artifact_truncated, None);
    }

    #[test]
    fn a_result_frame_is_preferred_over_the_last_assistant_frame() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        home.output("sess-1", &assistant_frame("Part one."));
        home.output(
            "sess-1",
            &(serde_json::json!({ "type": "result", "subtype": "success", "result": "Whole reply." })
                .to_string()
                + "\n"),
        );

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        assert_eq!(
            home.stored(&call_id).artifact.as_deref(),
            Some("Whole reply.")
        );
    }

    #[test]
    fn a_final_line_that_ends_without_a_newline_is_still_the_result() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        home.output("sess-1", &assistant_frame("Looking into it."));
        home.output("sess-1", assistant_frame("The answer is 42.").trim_end());

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        assert_eq!(
            home.stored(&call_id).artifact.as_deref(),
            Some("The answer is 42.")
        );
    }

    /// What was dropped may have been a later reply, so the one before the
    /// gap is not known to be the last.
    #[test]
    fn a_reply_followed_by_an_output_gap_is_not_the_result() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        home.output("sess-1", &assistant_frame("An earlier answer."));
        home.output_gap("sess-1");

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        let call = home.stored(&call_id);
        assert_eq!(call.status, "completed");
        assert_eq!(call.artifact, None);
    }

    #[test]
    fn a_reply_after_an_output_gap_is_the_result() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        home.output("sess-1", &assistant_frame("An earlier answer."));
        home.output_gap("sess-1");
        home.output("sess-1", &assistant_frame("The answer is 42."));

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        assert_eq!(
            home.stored(&call_id).artifact.as_deref(),
            Some("The answer is 42.")
        );
    }

    /// Each stored chunk is redacted on its own, and neither half of this key
    /// is recognizable. Joining them brings the key back.
    #[test]
    fn a_secret_split_across_two_stored_chunks_is_redacted_in_the_artifact() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        // Built here so no key-shaped literal sits in the source.
        let secret = format!("sk-ant-{}", "c".repeat(40));
        let frame = assistant_frame(&format!("Use the key {secret} for the upload."));
        let (head, tail) = frame.split_at(frame.find(&secret).unwrap() + "sk-a".len());
        home.output("sess-1", head);
        home.output("sess-1", tail);
        assert!(
            final_assistant_text(&home.conn, "sess-1")
                .unwrap()
                .is_some_and(|text| text.contains(&secret)),
            "the stored chunks must hold the whole key for this test to mean anything"
        );

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        let artifact = home.stored(&call_id).artifact.expect("artifact");
        assert!(!artifact.contains("sk-ant-"), "{artifact}");
        assert!(artifact.starts_with("Use the key "), "{artifact}");
        assert!(artifact.ends_with(" for the upload."), "{artifact}");
    }

    #[test]
    fn a_subagents_text_is_not_the_sessions_result() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        home.output("sess-1", &assistant_frame("The parent's reply."));
        home.output(
            "sess-1",
            &(serde_json::json!({
                "type": "assistant",
                "parent_tool_use_id": "toolu_1",
                "message": { "content": [{ "type": "text", "text": "A subagent's note." }] },
            })
            .to_string()
                + "\n"),
        );

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        assert_eq!(
            home.stored(&call_id).artifact.as_deref(),
            Some("The parent's reply.")
        );
    }

    #[test]
    fn a_session_that_reported_no_assistant_text_leaves_the_artifact_absent() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        home.output("sess-1", "plain terminal output, not a protocol frame\n");

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        let call = home.stored(&call_id);
        assert_eq!(call.status, "completed");
        assert_eq!(call.artifact, None);
    }

    #[test]
    fn a_result_the_launcher_already_holds_is_used_as_the_artifact() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");

        settle_session(
            home.path(),
            &home.conn,
            "sess-1",
            Some("Handed back directly."),
        )
        .unwrap();

        assert_eq!(
            home.stored(&call_id).artifact.as_deref(),
            Some("Handed back directly.")
        );
    }

    #[test]
    fn the_artifact_is_cut_at_the_documented_limit_on_a_character_boundary() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        // Three-byte characters, so the limit falls inside one.
        let long = "界".repeat(MAX_ARTIFACT_BYTES);

        settle_session(home.path(), &home.conn, "sess-1", Some(&long)).unwrap();

        let call = home.stored(&call_id);
        let artifact = call.artifact.expect("artifact is written");
        assert!(
            artifact.len() <= MAX_ARTIFACT_BYTES,
            "artifact is {} bytes, limit is {MAX_ARTIFACT_BYTES}",
            artifact.len()
        );
        assert!(
            artifact.len() > MAX_ARTIFACT_BYTES - 4,
            "artifact is {} bytes: cut further than one character short of the limit",
            artifact.len()
        );
        assert!(long.starts_with(&artifact), "the kept text is a prefix");
        assert_eq!(call.artifact_truncated, Some(true));
    }

    #[test]
    fn an_artifact_exactly_at_the_limit_is_kept_whole() {
        let exact = "x".repeat(MAX_ARTIFACT_BYTES);
        assert_eq!(cap_artifact(&exact), (exact.clone(), false));
        let over = "x".repeat(MAX_ARTIFACT_BYTES + 1);
        assert_eq!(cap_artifact(&over), (exact, true));
    }

    #[test]
    fn a_stale_running_record_reports_its_sessions_real_outcome() {
        for (session_status, reported) in [
            ("completed", "completed"),
            ("idle", "completed"),
            ("failed", "failed"),
            ("killed", "cancelled"),
        ] {
            let home = Home::new();
            home.session("sess-1", session_status);
            let call_id = home.call("sess-1");

            let call = home.reported_one(&call_id);

            assert_eq!(call.status, reported, "session `{session_status}`");
            assert_eq!(call.ended_at.as_deref(), Some(ENDED));
            assert_eq!(call.status_source.as_deref(), Some("session"));
            // Reading reports the truth; it does not repair the ledger.
            assert_eq!(home.stored(&call_id).status, "running");
        }
    }

    #[test]
    fn a_running_record_whose_session_is_missing_reports_unknown_never_success() {
        let home = Home::new();
        let call_id = home.call("sess-gone");

        let call = home.reported_one(&call_id);

        assert_eq!(call.status, "unknown");
        assert!(call.ended_at.is_none());
        assert_eq!(call.status_source.as_deref(), Some("session"));
        assert_eq!(home.stored(&call_id).status, "running");
    }

    #[test]
    fn a_running_record_whose_session_was_orphaned_reports_unknown() {
        let home = Home::new();
        home.session("sess-1", "orphaned");
        let call_id = home.call("sess-1");

        let call = home.reported_one(&call_id);

        assert_eq!(call.status, "unknown");
        assert!(call.ended_at.is_none());
    }

    #[test]
    fn a_running_record_whose_session_is_live_reports_running_as_recorded() {
        for session_status in ["created", "running"] {
            let home = Home::new();
            home.session("sess-1", session_status);
            let call_id = home.call("sess-1");

            let call = home.reported_one(&call_id);

            assert_eq!(call.status, "running", "session `{session_status}`");
            assert_eq!(call.status_source, None);
        }
    }

    #[test]
    fn a_closed_record_reports_what_the_ledger_says() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        settle_session(home.path(), &home.conn, "sess-1", Some("done")).unwrap();
        home.set_status("sess-1", "failed", "2026-12-06T11:00:00.000Z");

        let call = home.reported_one(&call_id);

        assert_eq!(call.status, "completed");
        assert_eq!(call.artifact.as_deref(), Some("done"));
        assert_eq!(call.status_source, None);
    }

    #[test]
    fn a_running_record_with_no_session_link_reports_as_recorded() {
        let home = Home::new();
        let call_id = emit_running(home.path(), "nova", "sage", "No link", None).unwrap();

        let call = home.reported_one(&call_id);

        assert_eq!(call.status, "running");
        assert_eq!(call.status_source, None);
    }

    #[test]
    fn calls_filter_by_callee_session_and_by_either_familiar() {
        let home = Home::new();
        let nova_sage = emit_running(home.path(), "nova", "sage", "A", Some("s1")).unwrap();
        let sage_cody = emit_running(home.path(), "sage", "cody", "B", Some("s2")).unwrap();
        let nova_cody = emit_running(home.path(), "nova", "cody", "C", Some("s3")).unwrap();
        let ids = |filter: CallFilter<'_>| -> Vec<String> {
            home.reported(filter)
                .into_iter()
                .map(|call| call.id)
                .collect()
        };

        assert_eq!(
            ids(CallFilter {
                session_id: Some("s2"),
                familiar_id: None,
                ..Default::default()
            }),
            vec![sage_cody.clone()]
        );
        assert_eq!(
            ids(CallFilter {
                session_id: None,
                familiar_id: Some("sage"),
                ..Default::default()
            }),
            vec![nova_sage.clone(), sage_cody.clone()],
            "a familiar's calls are the ones it made and the ones it received"
        );
        assert_eq!(
            ids(CallFilter {
                session_id: Some("s3"),
                familiar_id: Some("nova"),
                ..Default::default()
            }),
            vec![nova_cody.clone()]
        );
        assert!(ids(CallFilter {
            session_id: Some("s3"),
            familiar_id: Some("sage"),
            ..Default::default()
        })
        .is_empty());
        assert_eq!(
            ids(CallFilter::default()),
            vec![nova_sage, sage_cody, nova_cody]
        );
    }

    #[test]
    fn writers_on_several_threads_lose_no_record() {
        const THREADS: usize = 8;
        const PER_THREAD: usize = 25;
        let dir = tempfile::tempdir().unwrap();
        let start = std::sync::Barrier::new(THREADS);
        let write = |request: &str| {
            emit_running(dir.path(), "nova", "sage", request, None)
                .expect("a concurrent write succeeds")
        };
        let ids: Vec<String> = std::thread::scope(|scope| {
            let writers: Vec<_> = (0..THREADS)
                .map(|thread| {
                    let (start, write) = (&start, &write);
                    scope.spawn(move || {
                        start.wait();
                        (0..PER_THREAD)
                            .map(|n| write(&format!("{thread}-{n}")))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            writers
                .into_iter()
                .flat_map(|writer| writer.join().expect("writer thread"))
                .collect()
        });

        let stored = load_calls(dir.path()).unwrap();
        assert_eq!(
            stored.len(),
            THREADS * PER_THREAD,
            "every record written must be in the ledger"
        );
        for id in ids {
            assert!(stored.iter().any(|call| call.id == id), "lost call {id}");
        }
    }

    #[test]
    fn a_reply_tap_passes_frames_through_and_keeps_the_last_reply() {
        use std::io::Write as _;
        let reply = TappedReply::default();
        let mut passed = Vec::new();
        let frames = assistant_frame("First.") + "not a frame\n" + &assistant_frame("Last.");
        {
            let mut tap = reply.tap(&mut passed);
            // A frame can arrive in pieces.
            let (head, tail) = frames.as_bytes().split_at(frames.len() - 9);
            tap.write_all(head).unwrap();
            tap.write_all(tail).unwrap();
            tap.flush().unwrap();
        }

        assert_eq!(
            passed,
            frames.as_bytes(),
            "the tap must not change the stream"
        );
        assert_eq!(reply.take().as_deref(), Some("Last."));
    }

    #[test]
    fn a_reply_tap_that_saw_no_reply_holds_none() {
        use std::io::Write as _;
        let reply = TappedReply::default();
        reply.tap(Vec::new()).write_all(b"plain text\n").unwrap();

        assert_eq!(reply.take(), None);
    }
    #[test]
    fn a_reply_tap_never_keeps_a_reply_older_than_a_frame_it_could_not_read() {
        use std::io::Write as _;
        let reply = TappedReply::default();
        let mut tap = reply.tap(std::io::sink());
        tap.write_all(assistant_frame("An early reply.").as_bytes())
            .unwrap();
        // One frame larger than the tap will hold. It may be the real reply.
        tap.write_all(assistant_frame(&"x".repeat(TAP_LINE_MAX_BYTES)).as_bytes())
            .unwrap();
        assert!(
            tap.line.capacity() <= TAP_LINE_MAX_BYTES + 1,
            "the tap held {} bytes of one line",
            tap.line.capacity()
        );
        assert_eq!(reply.take(), None, "absent, not stale");

        tap.write_all(assistant_frame("A later reply.").as_bytes())
            .unwrap();
        assert_eq!(reply.take().as_deref(), Some("A later reply."));
    }
    /// The case that makes `orphaned` not final: daemon startup orphans a
    /// live `coven run`, which then finishes and writes its real result.
    #[test]
    fn a_session_orphaned_and_then_finished_closes_its_call_with_the_real_outcome() {
        let home = Home::new();
        home.session("sess-1", "orphaned");
        let call_id = home.call("sess-1");
        assert!(!settle_session(home.path(), &home.conn, "sess-1", None).unwrap());
        assert_eq!(home.reported_one(&call_id).status, "unknown");

        home.set_status("sess-1", "completed", "2026-12-06T10:09:00.000Z");
        assert!(
            settle_session(home.path(), &home.conn, "sess-1", Some("Done after all.")).unwrap()
        );

        let call = home.stored(&call_id);
        assert_eq!(call.status, "completed");
        assert_eq!(call.ended_at.as_deref(), Some("2026-12-06T10:09:00.000Z"));
        assert_eq!(call.artifact.as_deref(), Some("Done after all."));
    }
    /// A launcher that holds the reply hands it over as the harness wrote
    /// it. Stored output is redacted when it is stored; this must be too.
    #[test]
    fn a_result_the_launcher_hands_over_is_redacted_like_stored_output() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        // Built here so no key-shaped literal sits in the source.
        let secret = format!("sk-ant-{}", "c".repeat(40));

        settle_session(
            home.path(),
            &home.conn,
            "sess-1",
            Some(&format!("Use the key {secret} for the upload.")),
        )
        .unwrap();

        let artifact = home.stored(&call_id).artifact.expect("artifact");
        assert!(!artifact.contains(&secret), "{artifact}");
        assert!(artifact.starts_with("Use the key "), "{artifact}");
        assert!(artifact.ends_with(" for the upload."), "{artifact}");
    }

    fn result_frame(result: Option<&str>) -> String {
        let mut frame = serde_json::json!({ "type": "result", "subtype": "success" });
        if let Some(result) = result {
            frame["result"] = serde_json::json!(result);
        }
        frame.to_string() + "\n"
    }

    fn tool_only_assistant_frame() -> String {
        serde_json::json!({
            "type": "assistant",
            "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": "t1" }] },
        })
        .to_string()
            + "\n"
    }

    /// The reply of an earlier turn is not the result of a later turn that
    /// reported none.
    #[test]
    fn a_later_turn_that_reported_no_reply_does_not_inherit_an_earlier_result() {
        let home = Home::new();
        home.session("sess-1", "failed");
        let call_id = home.call("sess-1");
        home.output("sess-1", &result_frame(Some("First turn answer.")));
        home.output("sess-1", &tool_only_assistant_frame());
        home.output("sess-1", &result_frame(None));

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        assert_eq!(home.stored(&call_id).artifact, None);
    }

    #[test]
    fn an_unfinished_later_turn_does_not_inherit_an_earlier_result() {
        use std::io::Write as _;
        let home = Home::new();
        home.session("sess-1", "failed");
        let call_id = home.call("sess-1");
        let frames = result_frame(Some("First turn answer."))
            + "{\"type\":\"user\",\"message\":{\"content\":\"next\"}}\n"
            + &tool_only_assistant_frame();
        home.output("sess-1", &frames);
        let tapped = TappedReply::default();
        tapped.tap(Vec::new()).write_all(frames.as_bytes()).unwrap();

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        assert_eq!(home.stored(&call_id).artifact, None);
        assert_eq!(tapped.take(), None);
    }

    #[test]
    fn text_deltas_form_the_coven_code_reply() {
        use std::io::Write as _;
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        let frames = "{\"type\":\"system\",\"subtype\":\"init\"}\n\
                      {\"type\":\"text_delta\",\"text\":\"fixture \"}\n\
                      {\"type\":\"text_delta\",\"text\":\"output\"}\n\
                      {\"type\":\"result\",\"subtype\":\"success\",\"num_turns\":1}\n";
        home.output("sess-1", frames);
        let tapped = TappedReply::default();
        tapped.tap(Vec::new()).write_all(frames.as_bytes()).unwrap();

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        assert_eq!(
            home.stored(&call_id).artifact.as_deref(),
            Some("fixture output")
        );
        assert_eq!(tapped.take().as_deref(), Some("fixture output"));
    }

    #[test]
    fn tool_results_do_not_start_a_new_user_turn() {
        let mut scan = ReplyScan::default();
        scan.line(&assistant_frame("Current answer."));
        scan.line(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
        );
        scan.line(&result_frame(None));
        assert_eq!(scan.reply().as_deref(), Some("Current answer."));
    }

    /// A turn whose result frame carries no text still has the assistant
    /// text it reported.
    #[test]
    fn a_turn_whose_result_frame_has_no_text_keeps_its_own_assistant_text() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        home.output("sess-1", &result_frame(Some("First turn answer.")));
        home.output("sess-1", &assistant_frame("Second turn answer."));
        home.output("sess-1", &result_frame(None));

        settle_session(home.path(), &home.conn, "sess-1", None).unwrap();

        assert_eq!(
            home.stored(&call_id).artifact.as_deref(),
            Some("Second turn answer.")
        );
    }

    fn event(home: &Home, session: &str, kind: &str, at: &str) {
        crate::store::insert_event_with_privacy(
            &home.conn,
            home.path(),
            &crate::store::EventRecord {
                seq: 0,
                id: Uuid::new_v4().to_string(),
                session_id: session.to_string(),
                kind: kind.to_string(),
                payload_json: "{}".to_string(),
                created_at: at.to_string(),
            },
        )
        .unwrap();
    }

    /// Archiving rewrites the session's last-update time, so that time is
    /// not when an archived session ended.
    #[test]
    fn a_stale_record_of_an_archived_session_reports_when_it_exited() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        event(&home, "sess-1", "exit", ENDED);
        crate::store::archive_session(&home.conn, "sess-1", "2026-12-07T09:00:00.000Z").unwrap();

        let call = home.reported_one(&call_id);

        assert_eq!(call.status, "completed");
        assert_eq!(call.ended_at.as_deref(), Some(ENDED));
    }

    #[test]
    fn a_stale_record_of_an_archived_session_with_no_exit_event_reports_no_end_time() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let call_id = home.call("sess-1");
        crate::store::archive_session(&home.conn, "sess-1", "2026-12-07T09:00:00.000Z").unwrap();

        let call = home.reported_one(&call_id);

        assert_eq!(call.status, "completed");
        assert_eq!(call.ended_at, None);
    }

    fn session_status(home: &Home, id: &str) -> String {
        crate::store::get_session(&home.conn, id)
            .unwrap()
            .expect("session")
            .status
    }

    /// A launcher that returns without giving its session a final status has
    /// stopped: the session and its call end as failed.
    #[test]
    fn a_run_call_dropped_while_its_session_is_live_ends_both_as_failed() {
        let home = Home::new();
        home.session("sess-1", "running");
        let call_id = home.call("sess-1");

        drop(OpenRunCall::new(home.path(), &home.conn, "sess-1"));

        assert_eq!(session_status(&home, "sess-1"), "failed");
        let call = home.stored(&call_id);
        assert_eq!(call.status, "failed");
        assert!(call.ended_at.is_some());
    }

    #[test]
    fn a_run_call_dropped_after_its_session_ended_changes_nothing() {
        for ended in ["completed", "idle", "killed"] {
            let home = Home::new();
            home.session("sess-1", ended);
            let call_id = home.call("sess-1");
            settle_session(home.path(), &home.conn, "sess-1", Some("Done.")).unwrap();
            let closed = home.stored(&call_id);

            drop(OpenRunCall::new(home.path(), &home.conn, "sess-1"));

            assert_eq!(session_status(&home, "sess-1"), ended);
            let call = home.stored(&call_id);
            assert_eq!(call.status, closed.status, "session `{ended}`");
            assert_eq!(call.ended_at, closed.ended_at);
            assert_eq!(call.artifact.as_deref(), Some("Done."));
        }
    }

    /// The detail route asks for one record; the others are not looked up.
    #[test]
    fn calls_filter_by_call_id() {
        let home = Home::new();
        home.session("sess-1", "completed");
        let first = home.call("sess-1");
        home.call("sess-2");

        let calls = home.reported(CallFilter {
            call_id: Some(&first),
            ..CallFilter::default()
        });

        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, first);
        assert_eq!(calls[0].status, "completed");
    }

    #[test]
    fn settle_session_with_refreshes_only_when_the_call_is_closed() {
        let home = Home::new();
        home.session("sess-live", "running");
        home.session("sess-done", "killed");
        let _live = home.call("sess-live");
        let _done = home.call("sess-done");

        let mut refreshes = 0usize;
        assert!(
            !settle_session_with(home.path(), &home.conn, "sess-none", None, |_, _| {
                refreshes += 1;
                Ok(())
            })
            .unwrap()
        );
        assert!(
            !settle_session_with(home.path(), &home.conn, "sess-live", None, |_, _| {
                refreshes += 1;
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(refreshes, 0);

        assert!(
            settle_session_with(home.path(), &home.conn, "sess-done", None, |path, conn| {
                refreshes += 1;
                ledger::refresh_copy(path, conn)
            })
            .unwrap()
        );
        assert_eq!(refreshes, 1);
    }

    /// Reproduces #2341 deterministically: the first settler (e.g. exit worker)
    /// commits cancellation in SQLite and stalls before publishing the JSON
    /// copy. The second settler (e.g. Stop handler) must reconcile the copy
    /// before returning so a direct file read never observes `running`.
    #[test]
    fn second_settler_publishes_stale_copy_when_first_settler_pauses_before_publication() {
        let home = Home::new();
        home.session("sess-race", "killed");
        let call_id = home.call("sess-race");
        assert_eq!(
            load_file(&calls_path(home.path())).unwrap().calls[0].status,
            "running"
        );

        let (committed_tx, committed_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first_home = home.path().to_path_buf();

        let first = std::thread::spawn(move || {
            let conn = crate::store::open_store(&crate::api::store_path(&first_home)).unwrap();
            settle_session_with(&first_home, &conn, "sess-race", None, |path, conn| {
                committed_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                ledger::refresh_copy(path, conn)
            })
            .unwrap()
        });

        committed_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("first settler committed cancellation");

        // Before the second settler runs, SQLite is cancelled while the JSON
        // copy still reports `running` and lags by one revision.
        assert_eq!(home.stored(&call_id).status, "cancelled");
        assert!(ledger::copy_revision_is_behind(&home.conn).unwrap());
        assert_eq!(
            load_file(&calls_path(home.path())).unwrap().calls[0].status,
            "running"
        );

        // Second settler (Stop) sees the already-closed call, reconciles the
        // lagging copy before returning, and reports `false` (exact-once).
        let second_changed = settle_session(home.path(), &home.conn, "sess-race", None).unwrap();
        assert!(!second_changed, "only the winning writer reports changed");
        assert!(!ledger::copy_revision_is_behind(&home.conn).unwrap());

        let direct = load_file(&calls_path(home.path())).unwrap().calls;
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].id, call_id);
        assert_eq!(direct[0].status, "cancelled");
        assert_eq!(direct[0].ended_at.as_deref(), Some(ENDED));

        release_tx.send(()).unwrap();
        assert!(
            first.join().expect("first settler joined"),
            "first settler won the SQLite close"
        );
        assert!(!ledger::copy_revision_is_behind(&home.conn).unwrap());
        assert_eq!(
            load_file(&calls_path(home.path())).unwrap().calls[0].status,
            "cancelled"
        );
    }

    #[test]
    fn second_settler_waits_for_in_flight_copy_writer_without_double_writing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let home = Home::new();
        home.session("sess-lock", "killed");
        let call_id = home.call("sess-lock");
        let publishes = Arc::new(AtomicUsize::new(0));
        let (in_publish_tx, in_publish_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let first_home = home.path().to_path_buf();
        let first_publishes = Arc::clone(&publishes);
        let first = std::thread::spawn(move || {
            let conn = crate::store::open_store(&crate::api::store_path(&first_home)).unwrap();
            settle_session_with(&first_home, &conn, "sess-lock", None, |path, conn| {
                ledger::refresh_copy_with(path, conn, |file_path, file| {
                    in_publish_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    first_publishes.fetch_add(1, Ordering::SeqCst);
                    save_file(file_path, file)
                })
            })
            .unwrap()
        });

        in_publish_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("first settler holds the copy lock inside publish");

        // While the winner holds the copy lock before writing, launch the second settler.
        let second_home = home.path().to_path_buf();
        let second_publishes = Arc::clone(&publishes);
        let (second_done_tx, second_done_rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            let conn = crate::store::open_store(&crate::api::store_path(&second_home)).unwrap();
            let changed =
                settle_session_with(&second_home, &conn, "sess-lock", None, |path, conn| {
                    ledger::refresh_copy_with(path, conn, |file_path, file| {
                        second_publishes.fetch_add(1, Ordering::SeqCst);
                        save_file(file_path, file)
                    })
                })
                .unwrap();
            let observed = load_file(&calls_path(&second_home)).unwrap().calls;
            second_done_tx.send((changed, observed)).unwrap();
        });

        // Release the winner to finish writing and committing `copied_revision`.
        release_tx.send(()).unwrap();
        let (second_changed, observed) = second_done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("second settler completed after lock release");
        assert!(first.join().expect("first settler joined"));
        second.join().expect("second settler joined");

        assert!(!second_changed, "only the first settler changed SQLite");
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].id, call_id);
        assert_eq!(observed[0].status, "cancelled");
        assert_eq!(observed[0].ended_at.as_deref(), Some(ENDED));
        assert_eq!(
            publishes.load(Ordering::SeqCst),
            1,
            "the second settler observes the published copy without rewriting it"
        );
        assert!(!ledger::copy_revision_is_behind(&home.conn).unwrap());
    }

    #[test]
    fn both_winner_orderings_preserve_exact_once_settlement_and_terminal_time() {
        for winner in ["exit_first", "kill_first"] {
            let home = Home::new();
            home.session("sess-order", "killed");
            let call_id = home.call("sess-order");
            let (committed_tx, committed_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let first_home = home.path().to_path_buf();

            let first = std::thread::spawn(move || {
                let conn = crate::store::open_store(&crate::api::store_path(&first_home)).unwrap();
                settle_session_with(&first_home, &conn, "sess-order", None, |path, conn| {
                    committed_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    ledger::refresh_copy(path, conn)
                })
                .unwrap()
            });

            committed_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("winning settler committed");

            let second_changed =
                settle_session(home.path(), &home.conn, "sess-order", Some("late-ignored"))
                    .unwrap();
            let direct = load_file(&calls_path(home.path())).unwrap().calls;
            assert_eq!(direct[0].id, call_id, "{winner}");
            assert_eq!(direct[0].status, "cancelled", "{winner}");
            assert_eq!(direct[0].ended_at.as_deref(), Some(ENDED), "{winner}");
            assert_eq!(direct[0].artifact, None, "{winner}");

            release_tx.send(()).unwrap();
            let first_changed = first.join().expect("winner joined");
            assert_eq!(
                (first_changed, second_changed),
                (true, false),
                "exact-once settlement for {winner}"
            );
            assert!(!ledger::copy_revision_is_behind(&home.conn).unwrap());
        }
    }

    #[test]
    fn unrelated_session_settle_skips_copy_lock_and_file_even_when_another_call_lags() {
        let home = Home::new();
        home.session("sess-1", "killed");
        let _call_id = home.call("sess-1");
        assert!(
            settle_in_store(home.path(), &home.conn, "sess-1", None)
                .unwrap()
                .closed_by_caller
        );
        assert!(ledger::copy_revision_is_behind(&home.conn).unwrap());

        // Hold the copy lock and damage the file: an unrelated session must
        // neither wait on the lock nor open the file.
        let _held = lock_ledger(home.path()).unwrap();
        fs::write(calls_path(home.path()), "{ not json").unwrap();

        let changed = settle_session(home.path(), &home.conn, "sess-unrelated", None).unwrap();
        assert!(!changed);
    }

    #[test]
    fn already_published_closed_call_skips_copy_lock_on_subsequent_settle() {
        let home = Home::new();
        home.session("sess-1", "killed");
        let _call_id = home.call("sess-1");
        assert!(settle_session(home.path(), &home.conn, "sess-1", None).unwrap());
        assert!(!ledger::copy_revision_is_behind(&home.conn).unwrap());

        // Holding the copy lock proves a second settle on an already-published
        // call takes the revision fast path without blocking on the lock.
        let _held = lock_ledger(home.path()).unwrap();
        let changed = settle_session(home.path(), &home.conn, "sess-1", None).unwrap();
        assert!(!changed);
    }

    #[test]
    fn second_settler_preserves_bounded_warning_on_copy_write_failure_and_heals_on_restart() {
        let home = Home::new();
        home.session("sess-fail", "killed");
        let call_id = home.call("sess-fail");
        assert!(
            settle_in_store(home.path(), &home.conn, "sess-fail", None)
                .unwrap()
                .closed_by_caller
        );
        assert!(ledger::copy_revision_is_behind(&home.conn).unwrap());

        // Block atomic copy publication with a directory at the staged temp path.
        let staged = home.path().join(CALLS_TMP_FILE);
        fs::create_dir(&staged).unwrap();

        // Second settler warns but must not fail the caller or lose SQLite state.
        let changed = settle_session(home.path(), &home.conn, "sess-fail", None).unwrap();
        assert!(!changed);
        assert_eq!(home.stored(&call_id).status, "cancelled");
        assert!(ledger::copy_revision_is_behind(&home.conn).unwrap());
        assert_eq!(
            load_file(&calls_path(home.path())).unwrap().calls[0].status,
            "running"
        );

        // Removing the obstruction and running startup reconciliation heals the copy.
        fs::remove_dir(&staged).unwrap();
        if let Some(thread) = reconcile_copy_at_start(home.path()) {
            thread.join().unwrap();
        }
        assert!(!ledger::copy_revision_is_behind(&home.conn).unwrap());
        let direct = load_file(&calls_path(home.path())).unwrap().calls;
        assert_eq!(direct[0].id, call_id);
        assert_eq!(direct[0].status, "cancelled");
        assert_eq!(direct[0].ended_at.as_deref(), Some(ENDED));
    }
}
