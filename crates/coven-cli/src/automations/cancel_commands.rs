//! `occurrence.cancel.v1` and `attempt.cancel.v1` (coven#1054, coven#857).
//!
//! Cancellation is a request until it is acknowledged or reconciled, as the
//! contract's invariant says. How these commands handle it depends on what
//! has started:
//!
//! - **Nothing dispatched.** For an occurrence still planned, eligible or
//!   claimed, or an attempt still adopted and waiting, the cancellation is
//!   acknowledged at once. The occurrence settles `cancelled`, and so do any
//!   waiting attempt and its run, in one transaction with the command's
//!   adoption.
//! - **An attempt dispatching or running.** The command hands the run to the
//!   existing run cancellation (`run.cancel.v1`), which kills the session
//!   behind its stop fence and settles it, or answers `CANCEL_PENDING`. It does
//!   so under a key derived from the command's own. The command's adoption
//!   records the exact run cancellation it made, so a replay makes the same
//!   one and gets that cancellation's own adopted answer.
//!
//! An occurrence that needs recovery is recovered with `occurrence.recover.v1`
//! instead. Anything already settled refuses.

use crate::timestamp::Rfc3339;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};

use super::cancellation::{
    execute_delegated_run_cancellation, execute_run_cancellation_at_stop_fence,
    CancellationExecution,
};
use super::contract::canonical_json::{canonicalize, sha256_hex};
use super::contract::error::{ErrorCode, ErrorEnvelope};
use super::contract::types::{AdoptionKey, AttemptId, OccurrenceId, RunId};
use super::occurrences::settle_occurrence;
use super::runs::{record_run_finish, RunFinish};
use crate::api::SessionRuntime;

#[cfg(test)]
thread_local! {
    static AFTER_DELEGATION_COMMIT_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

/// Runs once, after a delegation commits and before its run cancellation is
/// sent: the window #1486 describes.
#[cfg(test)]
pub(crate) fn set_after_delegation_commit_test_hook(hook: Option<Box<dyn FnOnce()>>) {
    AFTER_DELEGATION_COMMIT_TEST_HOOK.with(|cell| *cell.borrow_mut() = hook);
}

fn after_delegation_commit_test_hook() {
    #[cfg(test)]
    if let Some(hook) = AFTER_DELEGATION_COMMIT_TEST_HOOK.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

pub const OCCURRENCE_CANCEL_ACTION: &str = "coven.automations.occurrence.cancel.v1";
pub const ATTEMPT_CANCEL_ACTION: &str = "coven.automations.attempt.cancel.v1";
const REASON_MAX_CHARS: usize = 500;

/// The answer to one cancel command.
#[derive(Debug, Clone, PartialEq)]
pub enum CancelExecution {
    Success {
        payload: Value,
        replayed: bool,
        terminal: TerminalAdoption,
    },
    Rejected(ErrorEnvelope),
}

/// The terminal result's adoption, which may differ from the outer delegation.
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalAdoption {
    pub key: String,
    pub command: &'static str,
    pub replayed: bool,
}

/// What a command cancels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Occurrence,
    Attempt,
    Run,
}

impl Target {
    fn action(self) -> &'static str {
        match self {
            Self::Occurrence => OCCURRENCE_CANCEL_ACTION,
            Self::Attempt => ATTEMPT_CANCEL_ACTION,
            Self::Run => "coven.automations.run.cancel.v1",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Occurrence => "occurrence.cancel.v1",
            Self::Attempt => "attempt.cancel.v1",
            Self::Run => "run.cancel.v1",
        }
    }

    fn id_field(self) -> &'static str {
        match self {
            Self::Occurrence => "occurrenceId",
            Self::Attempt => "attemptId",
            Self::Run => "runId",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OccurrenceCancelRequest {
    action: String,
    adoption_key: String,
    occurrence_id: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AttemptCancelRequest {
    action: String,
    adoption_key: String,
    attempt_id: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunCancelEnvelopeRequest {
    action: String,
    adoption_key: String,
    run_id: String,
    #[serde(default)]
    reason: Option<String>,
}

/// One validated request: the target's id and the reason.
struct CancelRequest {
    adoption_key: String,
    target_id: String,
    reason: Option<String>,
}

/// What the store says about the target, read in the command's transaction.
enum Plan {
    /// Settled here, with this payload.
    Settled(Value),
    /// A run cancellation must stop running work: the body to send it.
    Delegate(Value),
}

pub fn execute_occurrence_cancel(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    body: Value,
    now: DateTime<Utc>,
) -> Result<CancelExecution, String> {
    if let Some(error) = super::command_adoption::reserved_request_adoption_key_error(&body) {
        return Ok(CancelExecution::Rejected(error));
    }
    execute(conn, runtime, Target::Occurrence, body, now, None)
}

/// `occurrence.cancel.v1` under a key the mission layer derived, which
/// [`execute_occurrence_cancel`] refuses to anyone else.
pub(crate) fn execute_mission_occurrence_cancel(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    body: Value,
    now: DateTime<Utc>,
) -> Result<CancelExecution, String> {
    execute(conn, runtime, Target::Occurrence, body, now, None)
}

/// `occurrence.cancel.v1` with any delegated stop fenced at `stop_fence_at`
/// instead of on the wall clock, so a fixture's fixed clock and the
/// scheduler's agree.
pub(crate) fn execute_occurrence_cancel_at_stop_fence(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    body: Value,
    now: DateTime<Utc>,
    stop_fence_at: DateTime<Utc>,
) -> Result<CancelExecution, String> {
    execute(
        conn,
        runtime,
        Target::Occurrence,
        body,
        now,
        Some(stop_fence_at),
    )
}

#[cfg(test)]
pub fn execute_attempt_cancel(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    body: Value,
    now: DateTime<Utc>,
) -> Result<CancelExecution, String> {
    if let Some(error) = super::command_adoption::reserved_request_adoption_key_error(&body) {
        return Ok(CancelExecution::Rejected(error));
    }
    execute(conn, runtime, Target::Attempt, body, now, None)
}

/// Flat and enveloped commands preserve the transport authority for an exact Psyche stop.
pub(crate) fn execute_attempt_cancel_with_authority(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    body: Value,
    now: DateTime<Utc>,
    authority: super::owner_grants::CommandAuthority,
) -> Result<CancelExecution, String> {
    let Some(attempt) = body["attemptId"].as_str() else {
        return execute(conn, runtime, Target::Attempt, body, now, None);
    };
    if super::psyche_bridge::stop::packet_for_attempt(conn, attempt)
        .map_err(|_| "Psyche attempt lookup unavailable".to_owned())?
        .is_none()
    {
        return execute(conn, runtime, Target::Attempt, body, now, None);
    }
    if authority != super::owner_grants::CommandAuthority::OwnerLocal {
        return Ok(CancelExecution::Rejected(typed_error(
            ErrorCode::AuthorityRequired,
            "Owner-local authority is required for a Psyche attempt stop.".to_owned(),
        )));
    }
    let request = match parse(Target::Attempt, &body) {
        Ok(request) => request,
        Err(err) => return Ok(CancelExecution::Rejected(err)),
    };
    let digest = sha256_hex(&canonicalize(&body).map_err(|e| e.to_string())?);
    let result = crate::store::durable_transaction(conn, || {
        use super::psyche_bridge::stop;
        let packet = stop::packet_for_attempt(conn, &request.target_id)?
            .ok_or_else(|| anyhow::anyhow!("original attempt unavailable"))?;
        if let Some(prior) = adopted(conn, Target::Attempt, &request.adoption_key, &digest)
            .map_err(anyhow::Error::msg)?
        {
            return match prior {
                Adopted::PsycheStop(attempt) if packet["invocation"]["attemptId"] == attempt => {
                    stop::reply(conn, &packet, &request.adoption_key)
                }
                Adopted::Answered(answer) => Ok(answer),
                Adopted::Delegated(_) | Adopted::PsycheStop(_) => Ok(CancelExecution::Rejected(replay_mismatch())),
            };
        }

        let answer = stop::request(conn, &packet, &request.adoption_key, now)?;
        let stored = match &answer {
            CancelExecution::Rejected(err) if err.code() != ErrorCode::CancelPending => {
                json!({"outcome":"rejected","error":err})
            }
            _ => json!({"outcome":"committed","result":{"psycheStopRequest":true,"attemptId":request.target_id}}),
        };
        conn.execute(
            "INSERT INTO automation_command_adoptions
             (adoption_key,command,automation_id,request_digest,outcome,revision,response_json,adopted_at)
             VALUES(?1,'attempt.cancel.v1',?2,?3,?4,NULL,?5,?6)",
            params![request.adoption_key, packet["invocation"]["automationId"].as_str(), digest,
                stored["outcome"].as_str(), stored.to_string(), iso(now)],
        )?;
        Ok(answer)
    }).map_err(|_| "Durable Psyche attempt stop unavailable.".to_owned())?;
    crate::store::durable_barrier(conn)
        .map_err(|_| "Psyche attempt stop durability unconfirmed.".to_owned())?;
    Ok(result)
}

/// `attempt.cancel.v1` with any delegated stop fenced at `stop_fence_at`, as
/// for `occurrence.cancel.v1`.
pub(crate) fn execute_attempt_cancel_at_stop_fence(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    body: Value,
    now: DateTime<Utc>,
    stop_fence_at: DateTime<Utc>,
) -> Result<CancelExecution, String> {
    execute(
        conn,
        runtime,
        Target::Attempt,
        body,
        now,
        Some(stop_fence_at),
    )
}

/// Bind the envelope's run target once, before delegating to the correlated
/// flat cancellation executor. Replay must never resolve a newer attempt.
pub fn execute_run_cancel_envelope(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    body: Value,
    now: DateTime<Utc>,
) -> Result<CancelExecution, String> {
    if let Some(error) = super::command_adoption::reserved_request_adoption_key_error(&body) {
        return Ok(CancelExecution::Rejected(error));
    }
    execute(conn, runtime, Target::Run, body, now, None)
}

fn execute(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    target: Target,
    body: Value,
    now: DateTime<Utc>,
    stop_fence_at: Option<DateTime<Utc>>,
) -> Result<CancelExecution, String> {
    let canonical = canonicalize(&body)
        .map_err(|error| format!("failed to canonicalize cancel request: {error:#}"))?;
    let digest = if target == Target::Run {
        // The envelope resolves a run ID; the flat command requires an exact
        // attempt/session. They share a command name, but must never replay
        // one another's adoptions, including a pending delegation record.
        // This prefix cannot be the beginning of a canonical JSON request.
        let mut input = b"coven.run-cancel-envelope.v1\0".to_vec();
        input.extend_from_slice(&canonical);
        sha256_hex(&input)
    } else {
        sha256_hex(&canonical)
    };
    let adoption_key = body
        .get("adoptionKey")
        .and_then(Value::as_str)
        .filter(|key| AdoptionKey::new((*key).to_owned()).is_ok())
        .map(ToOwned::to_owned);
    let transaction = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|error| format!("failed to begin cancellation: {error}"))?;
    if let Some(key) = adoption_key.as_deref() {
        match adopted(&transaction, target, key, &digest)? {
            Some(Adopted::Delegated(run_cancel)) => {
                transaction
                    .commit()
                    .map_err(|error| format!("failed to close cancel replay: {error}"))?;
                return delegate(
                    conn,
                    runtime,
                    target,
                    &body,
                    &run_cancel,
                    now,
                    stop_fence_at,
                    true,
                );
            }
            Some(Adopted::Answered(answer)) => return Ok(answer),
            Some(Adopted::PsycheStop(_)) => {
                return Ok(CancelExecution::Rejected(typed_error(
                    ErrorCode::CancelPending,
                    "Original Psyche stop evidence unavailable.".to_owned(),
                )))
            }
            None => {}
        }
    }
    let plan = match parse(target, &body) {
        Ok(request) => plan_in(&transaction, target, &request, now)?,
        Err(error) => Err(error),
    };
    let (stored, answer) = match &plan {
        Ok(Plan::Settled(payload)) => (
            json!({ "outcome": "committed", "result": payload }),
            Some(CancelExecution::Success {
                payload: payload.clone(),
                replayed: false,
                terminal: TerminalAdoption {
                    key: adoption_key
                        .clone()
                        .expect("a settled request has a valid key"),
                    command: target.command(),
                    replayed: false,
                },
            }),
        ),
        Ok(Plan::Delegate(run_cancel)) => (
            json!({ "outcome": "committed", "result": { "runCancellation": run_cancel } }),
            None,
        ),
        Err(error) => (
            json!({ "outcome": "rejected", "error": error }),
            Some(CancelExecution::Rejected(error.clone())),
        ),
    };
    if let Some(key) = adoption_key.as_deref() {
        let automation_id: Option<String> = automation_of(&transaction, target, &body)?;
        transaction
            .execute(
                "INSERT INTO automation_command_adoptions (
                    adoption_key, command, automation_id, request_digest, outcome,
                    revision, response_json, adopted_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7)",
                params![
                    key,
                    target.command(),
                    automation_id,
                    digest,
                    stored["outcome"].as_str(),
                    stored.to_string(),
                    iso(now)
                ],
            )
            .map_err(|error| format!("failed to adopt the cancel command: {error}"))?;
    }
    transaction
        .commit()
        .map_err(|error| format!("failed to commit cancellation: {error}"))?;
    match (plan, answer) {
        (Ok(Plan::Delegate(run_cancel)), _) => {
            after_delegation_commit_test_hook();
            delegate(
                conn,
                runtime,
                target,
                &body,
                &run_cancel,
                now,
                stop_fence_at,
                false,
            )
        }
        (_, Some(answer)) => Ok(answer),
        _ => Err("a cancellation produced no answer".to_owned()),
    }
}

/// Sends the run cancellation and answers with its outcome.
#[allow(clippy::too_many_arguments)]
fn delegate(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    target: Target,
    body: &Value,
    run_cancel: &Value,
    now: DateTime<Utc>,
    stop_fence_at: Option<DateTime<Utc>>,
    replayed: bool,
) -> Result<CancelExecution, String> {
    // The run owns its intended session ID before the runtime publishes the
    // attempt binding. Keep the immutable delegated target replayable during
    // that window; run.cancel would otherwise durably reject the missing
    // binding. Publication only advances this exact attempt, so a retry cannot
    // redirect this command to a later session.
    let awaiting_ownership: bool = conn
        .query_row(
            "SELECT EXISTS (
                SELECT 1 FROM automation_attempts a
                JOIN automation_runs r ON r.id = a.run_id
                WHERE r.id = ?1 AND a.id = ?2 AND r.session_id = ?3
                  AND r.status = 'running' AND a.state = 'dispatching'
                  AND a.session_id IS NULL
             )",
            params![
                run_cancel["runId"].as_str(),
                run_cancel["attemptId"].as_str(),
                run_cancel["runtimeCorrelation"]["sessionId"].as_str(),
            ],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to inspect cancellation ownership: {error}"))?;
    if awaiting_ownership {
        return Ok(CancelExecution::Rejected(
            ErrorEnvelope::try_new(
                ErrorCode::CancelPending,
                "the attempt is publishing runtime ownership; replay this cancellation once it has started",
                true,
            )
            .expect("the pending ownership message satisfies protocol bounds"),
        ));
    }
    let execution = match (target, stop_fence_at) {
        // A failed attempt is never cancellable, so an attempt cancellation
        // never releases a held run; the occurrence and run commands do.
        (Target::Attempt, stop_fence_at) => super::cancellation::execute_attempt_run_cancellation(
            conn,
            runtime,
            run_cancel.clone(),
            now,
            stop_fence_at,
        )?,
        (_, Some(stop_fence_at)) => execute_run_cancellation_at_stop_fence(
            conn,
            runtime,
            run_cancel.clone(),
            now,
            stop_fence_at,
        )?,
        (_, None) => execute_delegated_run_cancellation(conn, runtime, run_cancel.clone(), now)?,
    };
    match execution {
        CancellationExecution::Success(success) => {
            let mut payload = success.payload;
            // Retained results must still identify the exact delegated stop.
            // Reject damaged evidence before decorating or indexing its body.
            if !payload.is_object()
                || ["runId", "attemptId", "runtimeCorrelation"]
                    .iter()
                    .any(|field| payload.get(*field) != run_cancel.get(*field))
            {
                return Err(
                    "terminal cancellation result has invalid runtime correlation".to_owned(),
                );
            }
            payload[target.id_field()] = body[target.id_field()].clone();
            Ok(CancelExecution::Success {
                payload,
                replayed: replayed || success.replayed,
                terminal: TerminalAdoption {
                    key: run_cancel["adoptionKey"]
                        .as_str()
                        .ok_or("delegated cancellation has no adoption key")?
                        .to_owned(),
                    command: "run.cancel.v1",
                    replayed: success.terminal_replayed,
                },
            })
        }
        CancellationExecution::Rejected(error) => Ok(CancelExecution::Rejected(error)),
    }
}

enum Adopted {
    PsycheStop(String),
    Delegated(Value),
    Answered(CancelExecution),
}

fn adopted(
    conn: &Connection,
    target: Target,
    adoption_key: &str,
    digest: &str,
) -> Result<Option<Adopted>, String> {
    let row = conn
        .query_row(
            "SELECT command, request_digest, response_json
             FROM automation_command_adoptions WHERE adoption_key = ?1",
            [adoption_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("failed to read the cancel adoption: {error}"))?;
    let Some((command, stored_digest, response_json)) = row else {
        let used_elsewhere =
            super::command_adoption::attempt_adoption_key_exists(conn, adoption_key)
                .map_err(|error| format!("failed to inspect attempt adoption keys: {error:#}"))?
                || conn
                    .query_row(
                        "SELECT 1 FROM automation_command_reservations WHERE adoption_key = ?1",
                        [adoption_key],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(|error| format!("failed to inspect command reservations: {error}"))?
                    .is_some();
        return Ok(
            used_elsewhere.then(|| Adopted::Answered(CancelExecution::Rejected(replay_mismatch())))
        );
    };
    if command != target.command() || stored_digest != digest {
        return Ok(Some(Adopted::Answered(CancelExecution::Rejected(
            replay_mismatch(),
        ))));
    }
    let response: Value = serde_json::from_str(&response_json)
        .map_err(|error| format!("stored cancel response is invalid: {error}"))?;
    Ok(Some(match response["outcome"].as_str() {
        Some("committed") if response["result"]["psycheStopRequest"] == true => {
            let attempt = response["result"]["attemptId"]
                .as_str()
                .ok_or("missing retained stop target")?;
            Adopted::PsycheStop(attempt.to_owned())
        }
        Some("committed") => match response["result"].get("runCancellation") {
            Some(run_cancel) => Adopted::Delegated(run_cancel.clone()),
            None => Adopted::Answered(CancelExecution::Success {
                payload: response["result"].clone(),
                replayed: true,
                terminal: TerminalAdoption {
                    key: adoption_key.to_owned(),
                    command: target.command(),
                    replayed: true,
                },
            }),
        },
        Some("rejected") => Adopted::Answered(CancelExecution::Rejected(
            serde_json::from_value(response["error"].clone())
                .map_err(|error| format!("stored cancel error is invalid: {error}"))?,
        )),
        other => return Err(format!("stored cancel outcome {other:?} is invalid")),
    }))
}

fn parse(target: Target, body: &Value) -> Result<CancelRequest, ErrorEnvelope> {
    let invalid = |message: String| typed_error(ErrorCode::ValidationFailed, message);
    let (action, adoption_key, target_id, reason) = match target {
        Target::Run => {
            let request: RunCancelEnvelopeRequest =
                serde_json::from_value(body.clone()).map_err(|error| {
                    invalid(format!("invalid run cancel envelope request: {error}"))
                })?;
            if RunId::new(request.run_id.clone()).is_err() {
                return Err(invalid("runId is not a valid run id".to_owned()));
            }
            (
                request.action,
                request.adoption_key,
                request.run_id,
                request.reason,
            )
        }
        Target::Occurrence => {
            let request: OccurrenceCancelRequest = serde_json::from_value(body.clone())
                .map_err(|error| invalid(format!("invalid occurrence cancel request: {error}")))?;
            if OccurrenceId::new(request.occurrence_id.clone()).is_err() {
                return Err(invalid(
                    "occurrenceId is not a valid occurrence id".to_owned(),
                ));
            }
            (
                request.action,
                request.adoption_key,
                request.occurrence_id,
                request.reason,
            )
        }
        Target::Attempt => {
            let request: AttemptCancelRequest = serde_json::from_value(body.clone())
                .map_err(|error| invalid(format!("invalid attempt cancel request: {error}")))?;
            if AttemptId::new(request.attempt_id.clone()).is_err() {
                return Err(invalid("attemptId is not a valid attempt id".to_owned()));
            }
            (
                request.action,
                request.adoption_key,
                request.attempt_id,
                request.reason,
            )
        }
    };
    if action != target.action() {
        return Err(invalid(format!("action must be {}", target.action())));
    }
    if AdoptionKey::new(adoption_key.clone()).is_err() {
        return Err(invalid(
            "adoptionKey is not a valid adoption key".to_owned(),
        ));
    }
    if reason
        .as_ref()
        .is_some_and(|reason| reason.chars().count() > REASON_MAX_CHARS)
    {
        return Err(invalid(format!(
            "reason must be at most {REASON_MAX_CHARS} characters"
        )));
    }
    Ok(CancelRequest {
        adoption_key,
        target_id,
        reason,
    })
}

/// The target's state, and what cancelling it takes. Settling happens here,
/// in the caller's transaction.
fn plan_in(
    conn: &Connection,
    target: Target,
    request: &CancelRequest,
    now: DateTime<Utc>,
) -> Result<Result<Plan, ErrorEnvelope>, String> {
    let refuse = |code, message: String| Ok(Err(typed_error(code, message)));
    // The occurrence, its running run, and that run's latest attempt.
    let occurrence_id: Option<String> = match target {
        Target::Occurrence => Some(request.target_id.clone()),
        Target::Run => {
            // `occurrence_id` is nullable: a run can start without an
            // occurrence, and deleting one sets its runs' column to NULL.
            let occurrence: Option<Option<String>> = conn
                .query_row(
                    "SELECT occurrence_id FROM automation_runs WHERE id = ?1",
                    [&request.target_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| format!("failed to read the run: {error}"))?;
            if occurrence == Some(None) {
                return refuse(
                    ErrorCode::IllegalTransition,
                    format!(
                        "run `{}` has no occurrence; only an occurrence's running run can be cancelled",
                        request.target_id
                    ),
                );
            }
            occurrence.flatten()
        }
        Target::Attempt => conn
            .query_row(
                "SELECT occurrence_id FROM automation_attempts WHERE id = ?1",
                [&request.target_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("failed to read the attempt: {error}"))?,
    };
    let Some(occurrence_id) = occurrence_id else {
        return refuse(
            ErrorCode::NotFound,
            format!("no {} `{}`", target.id_field(), request.target_id),
        );
    };
    let Some(occurrence_state) = conn
        .query_row(
            "SELECT state FROM automation_occurrences WHERE id = ?1",
            [&occurrence_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("failed to read the occurrence: {error}"))?
    else {
        return refuse(
            ErrorCode::NotFound,
            format!("no occurrence `{occurrence_id}`"),
        );
    };
    let run: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT id, session_id FROM automation_runs
             WHERE occurrence_id = ?1 AND status = 'running'",
            [&occurrence_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("failed to read the occurrence's run: {error}"))?;
    // A historical run must not redirect cancellation to another run of the
    // same occurrence. Resolve and validate inside the adoption transaction.
    if target == Target::Run && run.as_ref().map(|(id, _)| id) != Some(&request.target_id) {
        return refuse(
            ErrorCode::IllegalTransition,
            "only the targeted running run can be cancelled".to_owned(),
        );
    }
    let latest: Option<(String, String)> = match &run {
        Some((run_id, _)) => conn
            .query_row(
                "SELECT id, state FROM automation_attempts
                 WHERE run_id = ?1 ORDER BY attempt_number DESC LIMIT 1",
                [run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| format!("failed to read the latest attempt: {error}"))?,
        None => None,
    };
    if target == Target::Attempt && latest.as_ref().map(|(id, _)| id) != Some(&request.target_id) {
        return refuse(
            ErrorCode::IllegalTransition,
            "only a running run's current attempt can be cancelled".to_owned(),
        );
    }
    if occurrence_state == "recovery_required" {
        return refuse(
            ErrorCode::IllegalTransition,
            "the occurrence needs recovery; use occurrence.recover.v1".to_owned(),
        );
    }
    let reason = request
        .reason
        .clone()
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or_else(|| "cancelled by the owner".to_owned());
    match latest
        .as_ref()
        .map(|(id, state)| (id.as_str(), state.as_str()))
    {
        // Running work: the run cancellation stops it.
        Some((attempt_id, "dispatching" | "started" | "observing")) => {
            let (run_id, session_id) = run.clone().expect("a latest attempt has its run");
            let Some(session_id) = session_id else {
                return refuse(
                    ErrorCode::CancelPending,
                    "the attempt has no session yet; retry once it has started".to_owned(),
                );
            };
            let principal = super::owner_grants::owner_principal_id(conn, &iso(now))
                .map_err(|error| format!("failed to read the owner principal: {error:#}"))?;
            Ok(Ok(Plan::Delegate(json!({
                "action": "coven.automations.run.cancel.v1",
                "adoptionKey": format!("rc:{}", &sha256_hex(request.adoption_key.as_bytes())[..40]),
                "runId": run_id,
                "attemptId": attempt_id,
                "runtimeCorrelation": { "sessionId": session_id },
                "scope": "run",
                "reason": reason,
                "requestedBy": { "principalId": principal },
            }))))
        }
        // A waiting attempt, or nothing dispatched yet: acknowledged now.
        latest
            if matches!(
                occurrence_state.as_str(),
                "planned" | "eligible" | "claimed"
            ) && latest.is_none_or(|(_, state)| state == "adopted") =>
        {
            let mut payload = json!({
                "occurrenceId": occurrence_id,
                "status": "cancelled",
                "reason": reason,
                "cancelledAt": iso(now),
            });
            if let (Some((attempt_id, _)), Some((run_id, session_id))) = (latest, &run) {
                let timeout_at: Option<String> = conn
                    .query_row(
                        "SELECT timeout_at FROM automation_runs WHERE id = ?1",
                        [run_id],
                        |row| row.get(0),
                    )
                    .map_err(|error| format!("failed to read cancellation deadline: {error}"))?;
                let expired = timeout_at
                    .map(|value| crate::timestamp::parse_rfc3339(&value))
                    .transpose()
                    .map_err(|error| format!("invalid cancellation deadline: {error}"))?
                    .is_some_and(|deadline| deadline <= now);
                if expired {
                    super::runner::settle_waiting_retry_timeout_in(
                        conn,
                        run_id,
                        &occurrence_id,
                        now,
                    )?;
                    return refuse(
                        ErrorCode::IllegalTransition,
                        "the targeted automation run reached its timeout before cancellation"
                            .to_owned(),
                    );
                }
                let cancelled = conn
                    .execute(
                        "UPDATE automation_attempts
                         SET state = 'cancelled', failure_class = 'cancelled',
                             state_reason = ?2, settled_at = ?3
                         WHERE id = ?1 AND state = 'adopted'",
                        params![attempt_id, reason, iso(now)],
                    )
                    .map_err(|error| format!("failed to cancel the waiting attempt: {error}"))?;
                let finished = record_run_finish(
                    conn,
                    run_id,
                    RunFinish {
                        status: "cancelled",
                        exit_code: None,
                        session_id: session_id.clone(),
                        log_json: None,
                        output_commit: None,
                    },
                    now,
                )
                .map_err(|error| format!("failed to cancel the run: {error:#}"))?;
                if cancelled != 1 || !finished {
                    return Err("the run changed during cancellation".to_owned());
                }
                payload["runId"] = json!(run_id);
                payload["attemptId"] = json!(attempt_id);
            }
            // `settle_occurrence` settles a claimed one; a planned or eligible
            // one is cancelled before any claim, as the state machine allows.
            let settled = if occurrence_state == "claimed" {
                settle_occurrence(conn, &occurrence_id, "cancelled", Some(&reason), now)?
            } else {
                conn.execute(
                    "UPDATE automation_occurrences
                     SET state = 'cancelled', failure_reason = ?2, lease_owner = NULL,
                         lease_expires_at = NULL, updated_at = ?3
                     WHERE id = ?1 AND state IN ('planned', 'eligible')",
                    params![occurrence_id, reason, iso(now)],
                )
                .map_err(|error| format!("failed to cancel the occurrence: {error}"))?
                    == 1
            };
            if !settled {
                return Err("the occurrence changed during cancellation".to_owned());
            }
            Ok(Ok(Plan::Settled(payload)))
        }
        // A run held for an operator retry (`attempt.retry.v1`): its attempt
        // has settled, so the run and occurrence are released now instead of
        // at the run's deadline. The settled attempt itself is not cancelled.
        Some((_, "failed"))
            if matches!(target, Target::Occurrence | Target::Run)
                && matches!(occurrence_state.as_str(), "claimed" | "running") =>
        {
            let (run_id, session_id) = run.clone().expect("a latest attempt has its run");
            if super::cancellation::has_unresolved_stop(conn, &run_id)? {
                return refuse(
                    ErrorCode::CancelPending,
                    "the held run has an unresolved stop; reconcile it before cancellation"
                        .to_owned(),
                );
            }
            let timeout_at: Option<String> = conn
                .query_row(
                    "SELECT timeout_at FROM automation_runs WHERE id = ?1",
                    [&run_id],
                    |row| row.get(0),
                )
                .map_err(|error| format!("failed to read held cancellation deadline: {error}"))?;
            let deadline_open = timeout_at
                .map(|value| crate::timestamp::parse_rfc3339(&value))
                .transpose()
                .map_err(|error| format!("invalid held cancellation deadline: {error}"))?
                .is_some_and(|deadline| deadline > now);
            if !deadline_open {
                // Reconciliation settles the run failed without rewriting its
                // immutable failed attempt. Cancellation cannot win afterward.
                return refuse(
                    ErrorCode::IllegalTransition,
                    "the held run has no remaining retry window; reconcile its failure".to_owned(),
                );
            }
            let finished = record_run_finish(
                conn,
                &run_id,
                RunFinish {
                    status: "cancelled",
                    exit_code: None,
                    session_id,
                    log_json: None,
                    output_commit: None,
                },
                now,
            )
            .map_err(|error| format!("failed to cancel the held run: {error:#}"))?;
            if !finished
                || !settle_occurrence(conn, &occurrence_id, "cancelled", Some(&reason), now)?
            {
                return Err("the held run changed during cancellation".to_owned());
            }
            Ok(Ok(Plan::Settled(json!({
                "occurrenceId": occurrence_id,
                "status": "cancelled",
                "reason": reason,
                "cancelledAt": iso(now),
                "runId": run_id,
            }))))
        }
        _ => refuse(
            ErrorCode::IllegalTransition,
            format!("the occurrence is `{occurrence_state}`, with nothing left to cancel"),
        ),
    }
}

fn automation_of(
    conn: &Connection,
    target: Target,
    body: &Value,
) -> Result<Option<String>, String> {
    let Some(id) = body.get(target.id_field()).and_then(Value::as_str) else {
        return Ok(None);
    };
    let sql = match target {
        Target::Occurrence => "SELECT automation_id FROM automation_occurrences WHERE id = ?1",
        Target::Run => "SELECT automation_id FROM automation_runs WHERE id = ?1",
        Target::Attempt => {
            "SELECT run.automation_id FROM automation_attempts AS attempt
             JOIN automation_runs AS run ON run.id = attempt.run_id WHERE attempt.id = ?1"
        }
    };
    conn.query_row(sql, [id], |row| row.get(0))
        .optional()
        .map_err(|error| format!("failed to resolve the cancelled routine: {error}"))
}

fn replay_mismatch() -> ErrorEnvelope {
    typed_error(
        ErrorCode::AdoptionReplayMismatch,
        "adoption key was already used for a different request",
    )
}

fn typed_error(code: ErrorCode, message: impl Into<String>) -> ErrorEnvelope {
    ErrorEnvelope::try_new(code, message, false)
        .expect("cancel command error messages satisfy protocol bounds")
}

fn iso(now: DateTime<Utc>) -> String {
    now.millis_z()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::SessionLaunch;
    use crate::automations::definition::RoutineDefinition;
    use crate::automations::occurrences::insert_claimed_occurrence;
    use crate::automations::recovery::{execute_occurrence_recovery, RECOVER_ACTION};
    use crate::automations::runner::{
        dispatch_claimed_occurrences_with_clock, mark_unconfirmed_stop_for_recovery,
    };
    use crate::automations::store::insert_definition;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Launches and kills succeed; kills are counted.
    #[derive(Default)]
    struct KillCounting(AtomicUsize);

    impl SessionRuntime for KillCounting {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            Ok(())
        }

        fn send_input(&self, _session_id: &str, _payload: &Value) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// Run cancellation fences stops on the real clock, so these tests do too.
    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    fn store() -> (tempfile::TempDir, Connection) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.sqlite");
        crate::store::initialize_store(&path).unwrap();
        let conn = crate::store::open_store(&path).unwrap();
        let routine = RoutineDefinition::from_json(&json!({
            "schemaVersion": 1, "id": "notes", "name": "Notes", "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
            "overlap": "forbid", "timeoutMinutes": 30, "runtime": "coven-code",
            "cwd": temp.path().display().to_string(), "prompt": "Summarise the notes."
        }))
        .unwrap();
        insert_definition(&conn, &routine).unwrap();
        (temp, conn)
    }

    fn occurrence_cancel(key: &str, occurrence: &str) -> Value {
        json!({ "action": OCCURRENCE_CANCEL_ACTION, "adoptionKey": key,
                "occurrenceId": occurrence, "reason": "not needed today" })
    }

    fn attempt_cancel(key: &str, attempt: &str) -> Value {
        json!({ "action": ATTEMPT_CANCEL_ACTION, "adoptionKey": key, "attemptId": attempt })
    }

    fn run_cancel(key: &str, run: &str) -> Value {
        json!({ "action": "coven.automations.run.cancel.v1", "adoptionKey": key, "runId": run })
    }

    fn cancel_envelope(mut body: Value) -> Value {
        let fields = body.as_object_mut().unwrap();
        let action = fields.remove("action").unwrap();
        let key = fields.remove("adoptionKey").unwrap();
        json!({
            "action": "coven.automations.command.v1",
            "envelope": {
                "schemaVersion": "coven.automations.v1",
                "command": action.as_str().unwrap().strip_prefix("coven.automations.").unwrap(),
                "adoptionKey": key,
                "origin": {
                    "principal": { "principalId": "principal:owner" },
                    "channel": "sdk", "correlationId": "corr-cancel-envelope"
                },
                "intent": { "statement": "Cancel this occurrence or attempt." },
                "payload": body
            }
        })
    }

    #[test]
    fn run_cancel_envelope_settles_waiting_and_held_runs_without_stopping() {
        for waiting in [false, true] {
            let (temp, conn) = store();
            let runtime = KillCounting::default();
            insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now()).unwrap();
            let run = dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now)
                .unwrap()
                .dispatched[0]
                .clone();
            let session = state(
                &conn,
                "SELECT session_id FROM automation_runs WHERE id = ?1",
                &run,
            );
            if waiting {
                mark_unconfirmed_stop_for_recovery(&conn, &run, "fixture uncertain stop", now())
                    .unwrap();
                conn.execute(
                    "UPDATE sessions SET status = 'orphaned' WHERE id = ?1",
                    [&session],
                )
                .unwrap();
                let recovered = execute_occurrence_recovery(&conn, json!({
                    "action": RECOVER_ACTION, "adoptionKey": "adopt:recover:waiting-run",
                    "occurrenceId": "occ.notes-1", "evidenceDetermination": "retry_with_new_attempt"
                }), now()).unwrap();
                assert!(
                    matches!(
                        recovered,
                        super::super::recovery::RecoveryExecution::Success { .. }
                    ),
                    "{recovered:?}"
                );
            } else {
                crate::store::update_session_terminal_if_active(
                    &conn,
                    &session,
                    "failed",
                    Some(1),
                    &iso(now()),
                )
                .unwrap();
                assert_eq!(
                    super::super::runner::settle_finished_runs(&conn, now())
                        .unwrap()
                        .failed,
                    0
                );
            }
            let request = cancel_envelope(run_cancel("adopt:cancel:idle-run", &run));
            let (status, first) =
                crate::control_plane::route_action(request.clone(), &conn, &runtime);
            assert_eq!(status, 200, "waiting={waiting}: {first:?}");
            let first = first.result.unwrap();
            assert!(super::super::command_envelope::tests::response_validator().is_valid(&first));
            assert_eq!(first["outcome"], "committed");
            assert_eq!(first["result"]["runId"], run);
            assert_eq!(first["result"]["status"], "cancelled");
            assert_eq!(
                state(
                    &conn,
                    "SELECT status FROM automation_runs WHERE id = ?1",
                    &run
                ),
                "cancelled"
            );
            let attempt = format!("attempt-{run}-{}", if waiting { 2 } else { 1 });
            assert_eq!(
                state(
                    &conn,
                    "SELECT state FROM automation_attempts WHERE id = ?1",
                    &attempt
                ),
                if waiting { "cancelled" } else { "failed" }
            );
            drop(conn);
            let conn = crate::store::open_store(&temp.path().join("store.sqlite")).unwrap();
            let (status, replay) = crate::control_plane::route_action(request, &conn, &runtime);
            assert_eq!(status, 200, "{replay:?}");
            let replay = replay.result.unwrap();
            assert_eq!(replay["outcome"], "replayed");
            assert_eq!(replay["result"], first["result"]);
            assert_eq!(runtime.0.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn run_cancel_envelope_adoption_cannot_replay_as_flat_success() {
        let (_temp, conn) = store();
        let runtime = KillCounting::default();
        insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now()).unwrap();
        let run = dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now)
            .unwrap()
            .dispatched[0]
            .clone();
        let body = run_cancel("adopt:run-cancel:cross-wire", &run);
        let (status, first) =
            crate::control_plane::route_action(cancel_envelope(body.clone()), &conn, &runtime);
        assert_eq!(status, 200, "{first:?}");
        let (status, flat) = crate::control_plane::route_action(body, &conn, &runtime);
        assert_eq!(status, 409, "{flat:?}");
        assert!(!flat.ok);
        assert!(flat.event.is_none());
        assert_eq!(runtime.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn flat_run_cancel_adoption_cannot_be_reused_by_an_envelope() {
        let (_temp, conn) = store();
        let runtime = KillCounting::default();
        insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now()).unwrap();
        let run = dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now)
            .unwrap()
            .dispatched[0]
            .clone();
        let session = state(
            &conn,
            "SELECT session_id FROM automation_runs WHERE id = ?1",
            &run,
        );
        let flat = json!({
            "action": "coven.automations.run.cancel.v1", "adoptionKey": "adopt:flat-first",
            "runId": run, "attemptId": format!("attempt-{run}-1"),
            "runtimeCorrelation": { "sessionId": session }, "scope": "run",
            "reason": "owner cancellation", "requestedBy": { "principalId": "owner" }
        });
        let (status, first) = crate::control_plane::route_action(flat.clone(), &conn, &runtime);
        assert_eq!(status, 200, "{first:?}");
        let (status, refused) = crate::control_plane::route_action(
            cancel_envelope(run_cancel("adopt:flat-first", &run)),
            &conn,
            &runtime,
        );
        assert_eq!(status, 409, "{refused:?}");
        assert!(refused.event.is_none());
        assert_eq!(
            refused.result.unwrap()["error"]["code"],
            "ADOPTION_REPLAY_MISMATCH"
        );
        let (status, replay) = crate::control_plane::route_action(flat, &conn, &runtime);
        assert_eq!(status, 200, "{replay:?}");
        assert_eq!(replay.result, first.result);
        assert_eq!(runtime.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn run_cancel_envelope_retains_its_terminal_target_across_restart() {
        let (temp, conn) = store();
        let runtime = KillCounting::default();
        insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now()).unwrap();
        let run = dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now)
            .unwrap()
            .dispatched[0]
            .clone();
        let request = cancel_envelope(json!({
            "action": "coven.automations.run.cancel.v1",
            "adoptionKey": "adopt:run-cancel:envelope",
            "runId": run,
            "reason": "owner requested cancellation"
        }));
        let (status, first) = crate::control_plane::route_action(request.clone(), &conn, &runtime);
        assert_eq!(status, 200, "{first:?}");
        let first = first.result.unwrap();
        let validator = super::super::command_envelope::tests::response_validator();
        assert!(validator.is_valid(&first), "{first}");
        assert_eq!(first["outcome"], "committed");
        assert_eq!(first["result"]["runId"], run);
        assert_eq!(first["result"]["attemptId"], format!("attempt-{run}-1"));
        assert_eq!(first["result"]["status"], "cancelled");
        drop(conn);
        let conn = crate::store::open_store(&temp.path().join("store.sqlite")).unwrap();
        insert_claimed_occurrence(&conn, "occ.notes-2", "notes", "daemon", 60, now()).unwrap();
        let next_run = dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now)
            .unwrap()
            .dispatched[0]
            .clone();
        let (status, replay) = crate::control_plane::route_action(request.clone(), &conn, &runtime);
        assert_eq!(status, 200, "{replay:?}");
        let replay = replay.result.unwrap();
        assert!(validator.is_valid(&replay), "{replay}");
        assert_eq!(replay["outcome"], "replayed");
        assert_eq!(replay["result"], first["result"]);
        assert_eq!(runtime.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            state(
                &conn,
                "SELECT status FROM automation_runs WHERE id = ?1",
                &next_run
            ),
            "running"
        );
        let mut changed = request;
        changed["envelope"]["payload"]["runId"] = json!(next_run);
        let (status, refused) = crate::control_plane::route_action(changed, &conn, &runtime);
        assert_eq!(status, 409, "{refused:?}");
        assert_eq!(
            refused.result.unwrap()["error"]["code"],
            "ADOPTION_REPLAY_MISMATCH"
        );
        assert_eq!(runtime.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn cancellation_envelopes_retain_terminal_results_across_restart() {
        let validator = super::super::command_envelope::tests::response_validator();
        for (target, dispatch) in [
            (Target::Occurrence, false),
            (Target::Occurrence, true),
            (Target::Attempt, true),
        ] {
            let (temp, conn) = store();
            let runtime = KillCounting::default();
            insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now()).unwrap();
            let run = dispatch.then(|| {
                dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now)
                    .unwrap()
                    .dispatched[0]
                    .clone()
            });
            let body = match target {
                Target::Run => {
                    unreachable!("this fixture covers flat occurrence/attempt compatibility")
                }
                Target::Occurrence => occurrence_cancel("adopt:cancel:envelope", "occ.notes-1"),
                Target::Attempt => attempt_cancel(
                    "adopt:cancel:envelope",
                    &format!("attempt-{}-1", run.unwrap()),
                ),
            };
            let request = cancel_envelope(body.clone());
            let (status, first) =
                crate::control_plane::route_action(request.clone(), &conn, &runtime);
            assert_eq!(status, 200, "{first:?}");
            let first = first.result.unwrap();
            assert!(validator.is_valid(&first), "{first}");
            assert_eq!(first["outcome"], "committed");
            assert!(first.get("replay").is_none());
            let committed_at: String = conn
                .query_row(
                    "SELECT adopted_at FROM automation_command_adoptions WHERE command = ?1",
                    [if dispatch {
                        "run.cancel.v1"
                    } else {
                        target.command()
                    }],
                    |row| row.get(0),
                )
                .unwrap();
            drop(conn);
            let conn = crate::store::open_store(&temp.path().join("store.sqlite")).unwrap();
            let (status, replay) =
                crate::control_plane::route_action(request.clone(), &conn, &runtime);
            assert_eq!(status, 200, "{replay:?}");
            let replay = replay.result.unwrap();
            assert!(validator.is_valid(&replay), "{replay}");
            assert_eq!(replay["outcome"], "replayed");
            assert_eq!(first["result"], replay["result"]);
            assert_eq!(replay["replay"]["firstCommittedAt"], committed_at);
            assert_eq!(runtime.0.load(Ordering::SeqCst), usize::from(dispatch));
            let (_, flat) = crate::control_plane::route_action(body, &conn, &runtime);
            assert_eq!(flat.result.unwrap(), first["result"]);
            let mut changed = request;
            changed["envelope"]["payload"]["reason"] = json!("a different request");
            let (status, refused) = crate::control_plane::route_action(changed, &conn, &runtime);
            assert_eq!(status, 409, "{refused:?}");
            assert_eq!(
                refused.result.unwrap()["error"]["code"],
                "ADOPTION_REPLAY_MISMATCH"
            );
            assert_eq!(runtime.0.load(Ordering::SeqCst), usize::from(dispatch));
        }
    }

    fn state(conn: &Connection, sql: &str, id: &str) -> String {
        conn.query_row(sql, [id], |row| row.get(0)).unwrap()
    }

    #[test]
    fn pending_cancellation_envelope_commits_its_first_terminal_result() {
        struct CancelDuringLaunch {
            path: std::path::PathBuf,
            target: Target,
            ambiguous: bool,
            request: std::sync::Mutex<Option<Value>>,
            kills: AtomicUsize,
        }
        impl SessionRuntime for CancelDuringLaunch {
            fn launch_session(&self, launch: &SessionLaunch) -> anyhow::Result<()> {
                let conn = crate::store::open_store(&self.path)?;
                let attempt: String = conn.query_row(
                    "SELECT a.id FROM automation_attempts a
                     JOIN automation_runs r ON r.id = a.run_id
                     WHERE r.session_id = ?1 AND a.state = 'dispatching'
                       AND a.session_id IS NULL",
                    [&launch.id],
                    |row| row.get(0),
                )?;
                let body = match self.target {
                    Target::Run => {
                        let run: String = conn.query_row(
                            "SELECT run_id FROM automation_attempts WHERE id = ?1",
                            [&attempt],
                            |row| row.get(0),
                        )?;
                        run_cancel("adopt:cancel:pending-envelope", &run)
                    }
                    Target::Occurrence => {
                        occurrence_cancel("adopt:cancel:pending-envelope", "occ.notes-1")
                    }
                    Target::Attempt => attempt_cancel("adopt:cancel:pending-envelope", &attempt),
                };
                let request = cancel_envelope(body);
                let (_, answer) = crate::control_plane::route_action(request.clone(), &conn, self);
                assert_eq!(answer.result.unwrap()["error"]["code"], "CANCEL_PENDING");
                assert!(answer.event.is_none());
                assert_eq!(self.kills.load(Ordering::SeqCst), 0);
                *self.request.lock().unwrap() = Some(request);
                Ok(())
            }
            fn send_input(&self, _: &str, _: &Value) -> anyhow::Result<()> {
                Ok(())
            }
            fn kill_session(&self, session: &str) -> anyhow::Result<()> {
                self.kills.fetch_add(1, Ordering::SeqCst);
                if self.ambiguous {
                    let conn = crate::store::open_store(&self.path)?;
                    let run: String = conn.query_row(
                        "SELECT id FROM automation_runs WHERE session_id = ?1",
                        [session],
                        |row| row.get(0),
                    )?;
                    mark_unconfirmed_stop_for_recovery(
                        &conn,
                        &run,
                        "fixture ambiguous stop",
                        now(),
                    )
                    .map_err(anyhow::Error::msg)?;
                    anyhow::bail!("fixture stop outcome is unknown");
                }
                Ok(())
            }
        }
        let validator = super::super::command_envelope::tests::response_validator();
        for target in [Target::Occurrence, Target::Attempt, Target::Run] {
            for ambiguous in [false, true] {
                let (temp, conn) = store();
                let runtime = CancelDuringLaunch {
                    path: temp.path().join("store.sqlite"),
                    target,
                    ambiguous,
                    request: std::sync::Mutex::new(None),
                    kills: AtomicUsize::new(0),
                };
                insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now())
                    .unwrap();
                let report =
                    dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now).unwrap();
                assert_eq!(report.dispatched.len(), 1);
                let request = runtime.request.lock().unwrap().clone().unwrap();
                let (status, first) =
                    crate::control_plane::route_action(request.clone(), &conn, &runtime);
                assert_eq!(status, 200, "{first:?}");
                let first = first.result.unwrap();
                assert!(validator.is_valid(&first), "{first}");
                assert_eq!(first["outcome"], "committed");
                assert_eq!(
                    first["result"]["status"],
                    if ambiguous {
                        "recovery_required"
                    } else {
                        "cancelled"
                    }
                );
                drop(conn);
                let conn = crate::store::open_store(&runtime.path).unwrap();
                let (status, replay) =
                    crate::control_plane::route_action(request.clone(), &conn, &runtime);
                assert_eq!(status, 200, "{replay:?}");
                let replay = replay.result.unwrap();
                assert!(validator.is_valid(&replay), "{replay}");
                assert_eq!(replay["outcome"], "replayed");
                assert_eq!(first["result"], replay["result"]);
                assert_eq!(runtime.kills.load(Ordering::SeqCst), 1);
                if target == Target::Run && ambiguous {
                    let run = first["result"]["runId"].as_str().unwrap();
                    conn.execute("UPDATE sessions SET status = 'orphaned' WHERE id = (SELECT session_id FROM automation_runs WHERE id = ?1)", [run]).unwrap();
                    let recovered = execute_occurrence_recovery(&conn, json!({
                        "action": RECOVER_ACTION, "adoptionKey": "adopt:recover:run-envelope",
                        "occurrenceId": "occ.notes-1", "evidenceDetermination": "retry_with_new_attempt"
                    }), now()).unwrap();
                    assert!(
                        matches!(
                            recovered,
                            super::super::recovery::RecoveryExecution::Success { .. }
                        ),
                        "{recovered:?}"
                    );
                    assert_eq!(
                        super::super::occurrences::claim_due_occurrence(
                            &conn,
                            "notes",
                            "daemon",
                            60,
                            now()
                        )
                        .unwrap(),
                        Some("occ.notes-1".to_owned())
                    );
                    let next_runtime = KillCounting::default();
                    let next =
                        dispatch_claimed_occurrences_with_clock(&conn, &next_runtime, now(), now)
                            .unwrap();
                    assert_eq!(next.dispatched, vec![run.to_owned()]);
                    let attempt = format!("attempt-{run}-2");
                    let before = state(
                        &conn,
                        "SELECT state FROM automation_attempts WHERE id = ?1",
                        &attempt,
                    );
                    let (status, replay) =
                        crate::control_plane::route_action(request, &conn, &runtime);
                    assert_eq!(status, 200, "{replay:?}");
                    assert_eq!(replay.result.unwrap()["result"], first["result"]);
                    assert_eq!(
                        state(
                            &conn,
                            "SELECT state FROM automation_attempts WHERE id = ?1",
                            &attempt
                        ),
                        before
                    );
                    assert_eq!(
                        state(
                            &conn,
                            "SELECT status FROM automation_runs WHERE id = ?1",
                            run
                        ),
                        "running"
                    );
                    assert_eq!(runtime.kills.load(Ordering::SeqCst), 1);
                    assert_eq!(next_runtime.0.load(Ordering::SeqCst), 0);
                }
            }
        }
    }

    #[test]
    fn cancellation_envelopes_refuse_corrupt_terminal_evidence() {
        for (target, dispatch) in [
            (Target::Occurrence, false),
            (Target::Occurrence, true),
            (Target::Attempt, true),
            (Target::Run, true),
        ] {
            for corruption in [
                "nonterminal",
                "timestamp",
                "missing-result",
                "scalar-result",
                "outcome",
                "wrong-run",
            ] {
                if corruption == "wrong-run" && !dispatch {
                    continue;
                }
                let (_temp, conn) = store();
                let runtime = KillCounting::default();
                insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now())
                    .unwrap();
                let run = dispatch.then(|| {
                    dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now)
                        .unwrap()
                        .dispatched[0]
                        .clone()
                });
                let body = match target {
                    Target::Run => run_cancel("adopt:cancel:corrupt", run.as_ref().unwrap()),
                    Target::Occurrence => occurrence_cancel("adopt:cancel:corrupt", "occ.notes-1"),
                    Target::Attempt => attempt_cancel(
                        "adopt:cancel:corrupt",
                        &format!("attempt-{}-1", run.unwrap()),
                    ),
                };
                let request = cancel_envelope(body);
                let (status, first) =
                    crate::control_plane::route_action(request.clone(), &conn, &runtime);
                assert_eq!(status, 200, "{first:?}");
                let command = if dispatch {
                    "run.cancel.v1"
                } else {
                    target.command()
                };
                let terminal_key: String = conn.query_row(
                    "SELECT adoption_key FROM automation_command_adoptions WHERE command = ?1 AND json_extract(response_json, '$.result.status') IS NOT NULL",
                    [command], |row| row.get(0),
                ).unwrap();
                // Simulate damaged persisted evidence, bypassing only the test
                // store's normal append-only guards.
                conn.execute_batch(
                    "DROP TRIGGER automation_command_adoptions_immutable_columns;
                     DROP TRIGGER automation_command_adoptions_response_update_guard;",
                )
                .unwrap();
                let sql = match corruption {
                    "nonterminal" => "UPDATE automation_command_adoptions SET response_json = json_set(response_json, '$.result.status', 'stopping') WHERE command = ?1 AND adoption_key = ?2",
                    "timestamp" => "UPDATE automation_command_adoptions SET adopted_at = 'not-a-timestamp' WHERE command = ?1 AND adoption_key = ?2",
                    "missing-result" => "UPDATE automation_command_adoptions SET response_json = json_remove(response_json, '$.result') WHERE command = ?1 AND adoption_key = ?2",
                    "scalar-result" => "UPDATE automation_command_adoptions SET response_json = json_set(response_json, '$.result', 42) WHERE command = ?1 AND adoption_key = ?2",
                    "wrong-run" => "UPDATE automation_command_adoptions SET response_json = json_set(response_json, '$.result.runId', 'another-run') WHERE command = ?1 AND adoption_key = ?2",
                    "outcome" => "UPDATE automation_command_adoptions SET response_json = json_set(response_json, '$.outcome', 'pending') WHERE command = ?1 AND adoption_key = ?2",
                    _ => unreachable!(),
                };
                assert_eq!(
                    conn.execute(sql, [command, terminal_key.as_str()]).unwrap(),
                    1
                );
                let (status, answer) = crate::control_plane::route_action(request, &conn, &runtime);
                assert_eq!(status, 500, "{corruption}: {answer:?}");
                assert!(answer.event.is_none());
                assert_eq!(answer.result.unwrap()["error"]["code"], "INTERNAL");
                assert_eq!(runtime.0.load(Ordering::SeqCst), usize::from(dispatch));
            }
        }
    }

    fn refused(
        conn: &Connection,
        runtime: &KillCounting,
        body: Value,
        target: Target,
    ) -> ErrorCode {
        match execute(conn, runtime, target, body, now(), None).unwrap() {
            CancelExecution::Rejected(error) => error.code(),
            success => panic!("expected a refusal, got {success:?}"),
        }
    }

    #[test]
    fn an_occurrence_that_has_not_dispatched_is_cancelled_at_once() {
        let (_temp, conn) = store();
        let runtime = KillCounting::default();
        assert!(
            insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now()).unwrap()
        );
        let body = occurrence_cancel("adopt:cancel:claimed", "occ.notes-1");
        let CancelExecution::Success {
            payload, replayed, ..
        } = execute_occurrence_cancel(&conn, &runtime, body.clone(), now()).unwrap()
        else {
            panic!("refused");
        };
        assert!(!replayed);
        assert_eq!(payload["status"], json!("cancelled"));
        assert_eq!(
            state(
                &conn,
                "SELECT state FROM automation_occurrences WHERE id = ?1",
                "occ.notes-1"
            ),
            "cancelled"
        );
        assert_eq!(
            execute_occurrence_cancel(&conn, &runtime, body, now()).unwrap(),
            CancelExecution::Success {
                payload,
                replayed: true,
                terminal: TerminalAdoption {
                    key: "adopt:cancel:claimed".to_owned(),
                    command: "occurrence.cancel.v1",
                    replayed: true,
                },
            }
        );
        assert_eq!(
            refused(
                &conn,
                &runtime,
                occurrence_cancel("adopt:cancel:again", "occ.notes-1"),
                Target::Occurrence
            ),
            ErrorCode::IllegalTransition
        );
        assert_eq!(runtime.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_run_without_an_occurrence_is_refused_and_the_refusal_replays() {
        // `automation_runs.occurrence_id` is nullable: a run started without
        // an occurrence, or whose occurrence was deleted (ON DELETE SET NULL).
        let (_temp, conn) = store();
        let runtime = KillCounting::default();
        let start = now();
        super::super::runs::record_run_start(
            &conn,
            "run-unbound",
            super::super::runs::RunStart {
                automation_id: "notes",
                occurrence_id: None,
                authority_profile: None,
                session_id: None,
                familiar_id: None,
                runtime: "coven-code",
                timeout_at: start + chrono::Duration::minutes(30),
            },
            start,
        )
        .unwrap();

        let request = cancel_envelope(run_cancel("adopt:cancel:unbound", "run-unbound"));
        let (status, first) = crate::control_plane::route_action(request.clone(), &conn, &runtime);
        let first = first.result.unwrap();
        assert_eq!(
            first["error"]["code"], "ILLEGAL_TRANSITION",
            "{status}: {first}"
        );
        assert_eq!(
            state(
                &conn,
                "SELECT status FROM automation_runs WHERE id = ?1",
                "run-unbound"
            ),
            "running",
            "a refusal writes no execution state"
        );
        assert_eq!(
            state(
                &conn,
                "SELECT outcome FROM automation_command_adoptions WHERE adoption_key = ?1",
                "adopt:cancel:unbound"
            ),
            "rejected"
        );
        let (replay_status, replay) = crate::control_plane::route_action(request, &conn, &runtime);
        assert_eq!(replay_status, status);
        assert_eq!(replay.result.unwrap()["error"], first["error"]);

        let unknown = cancel_envelope(run_cancel("adopt:cancel:unknown-run", "run-none"));
        let (_, unknown) = crate::control_plane::route_action(unknown, &conn, &runtime);
        assert_eq!(unknown.result.unwrap()["error"]["code"], "NOT_FOUND");
        assert_eq!(runtime.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_running_occurrence_is_stopped_through_run_cancellation() {
        let (_temp, conn) = store();
        let runtime = KillCounting::default();
        assert!(
            insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now()).unwrap()
        );
        let report = dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now).unwrap();
        let run_id = report.dispatched[0].clone();
        let body = occurrence_cancel("adopt:cancel:running", "occ.notes-1");
        let answer = execute_occurrence_cancel(&conn, &runtime, body.clone(), now()).unwrap();
        let CancelExecution::Success { payload, .. } = answer else {
            panic!("refused: {answer:?}");
        };
        assert_eq!(payload["occurrenceId"], json!("occ.notes-1"));
        assert_eq!(payload["runId"], json!(run_id));
        assert_eq!(
            runtime.0.load(Ordering::SeqCst),
            1,
            "the session was killed"
        );
        assert_eq!(
            state(
                &conn,
                "SELECT status FROM automation_runs WHERE id = ?1",
                &run_id
            ),
            "cancelled"
        );
        // A replay repeats the same run cancellation, which answers from its
        // own adoption and kills nothing.
        let CancelExecution::Success { replayed, .. } =
            execute_occurrence_cancel(&conn, &runtime, body, now()).unwrap()
        else {
            panic!("refused");
        };
        assert!(replayed);
        assert_eq!(runtime.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dispatch_window_cancellation_can_be_replayed_after_ownership_publication() {
        struct CancelDuringLaunch {
            path: std::path::PathBuf,
            target: Target,
            request: std::sync::Mutex<Option<Value>>,
            kills: AtomicUsize,
        }
        impl SessionRuntime for CancelDuringLaunch {
            fn launch_session(&self, launch: &SessionLaunch) -> anyhow::Result<()> {
                let conn = crate::store::open_store(&self.path)?;
                let attempt: String = conn.query_row(
                    "SELECT a.id FROM automation_attempts a
                     JOIN automation_runs r ON r.id = a.run_id
                     WHERE r.session_id = ?1 AND a.state = 'dispatching'
                       AND a.session_id IS NULL",
                    [&launch.id],
                    |row| row.get(0),
                )?;
                let body = match self.target {
                    Target::Run => {
                        unreachable!("this fixture covers flat occurrence/attempt compatibility")
                    }
                    Target::Occurrence => occurrence_cancel("adopt:cancel:dispatch", "occ.notes-1"),
                    Target::Attempt => attempt_cancel("adopt:cancel:dispatch", &attempt),
                };
                let answer = execute(&conn, self, self.target, body.clone(), now(), None).unwrap();
                assert!(
                    matches!(&answer, CancelExecution::Rejected(error)
                        if error.code() == ErrorCode::CancelPending && error.retryable),
                    "{answer:?}"
                );
                assert_eq!(self.kills.load(Ordering::SeqCst), 0);
                *self.request.lock().unwrap() = Some(body);
                Ok(())
            }
            fn send_input(&self, _: &str, _: &Value) -> anyhow::Result<()> {
                Ok(())
            }
            fn kill_session(&self, _: &str) -> anyhow::Result<()> {
                self.kills.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        for target in [Target::Occurrence, Target::Attempt] {
            let (temp, conn) = store();
            let runtime = CancelDuringLaunch {
                path: temp.path().join("store.sqlite"),
                target,
                request: std::sync::Mutex::new(None),
                kills: AtomicUsize::new(0),
            };
            insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now()).unwrap();
            let report =
                dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now).unwrap();
            assert_eq!(report.dispatched.len(), 1);
            let body = runtime.request.lock().unwrap().clone().unwrap();
            for _ in 0..2 {
                let answer = execute(&conn, &runtime, target, body.clone(), now(), None).unwrap();
                assert!(
                    matches!(answer, CancelExecution::Success { replayed: true, .. }),
                    "{answer:?}"
                );
                assert_eq!(runtime.kills.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[test]
    fn blank_reasons_use_the_default_for_running_targets() {
        for target in [Target::Occurrence, Target::Attempt] {
            for reason in ["", "   "] {
                let (_temp, conn) = store();
                let runtime = KillCounting::default();
                insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now())
                    .unwrap();
                let report =
                    dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now).unwrap();
                let run_id = &report.dispatched[0];
                let mut body = match target {
                    Target::Run => {
                        unreachable!("this fixture covers flat occurrence/attempt compatibility")
                    }
                    Target::Occurrence => occurrence_cancel("adopt:cancel:blank", "occ.notes-1"),
                    Target::Attempt => {
                        attempt_cancel("adopt:cancel:blank", &format!("attempt-{run_id}-1"))
                    }
                };
                body["reason"] = json!(reason);
                let answer = execute(&conn, &runtime, target, body.clone(), now(), None).unwrap();
                assert!(
                    matches!(answer, CancelExecution::Success { .. }),
                    "{answer:?}"
                );
                assert_eq!(runtime.0.load(Ordering::SeqCst), 1);
                assert!(matches!(
                    execute(&conn, &runtime, target, body, now(), None).unwrap(),
                    CancelExecution::Success { replayed: true, .. }
                ));
                assert_eq!(runtime.0.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[test]
    fn waiting_cancellation_preserves_an_expired_deadline() {
        for target in [Target::Occurrence, Target::Attempt, Target::Run] {
            let (_temp, conn) = store();
            let runtime = KillCounting::default();
            insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now()).unwrap();
            let report =
                dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now).unwrap();
            let run_id = &report.dispatched[0];
            mark_unconfirmed_stop_for_recovery(&conn, run_id, "stop not confirmed", now()).unwrap();
            conn.execute(
                "UPDATE sessions SET status = 'orphaned'
                 WHERE id = (SELECT session_id FROM automation_runs WHERE id = ?1)",
                [run_id],
            )
            .unwrap();
            execute_occurrence_recovery(
                &conn,
                json!({ "action": RECOVER_ACTION, "adoptionKey": "adopt:recover:deadline",
                    "occurrenceId": "occ.notes-1",
                    "evidenceDetermination": "retry_with_new_attempt" }),
                now(),
            )
            .unwrap();
            let waiting = format!("attempt-{run_id}-2");
            let deadline = crate::timestamp::parse_rfc3339(&state(
                &conn,
                "SELECT timeout_at FROM automation_runs WHERE id = ?1",
                run_id,
            ))
            .unwrap()
            .with_timezone(&Utc);
            let body = match target {
                Target::Run => run_cancel("adopt:cancel:deadline", run_id),
                Target::Occurrence => occurrence_cancel("adopt:cancel:deadline", "occ.notes-1"),
                Target::Attempt => attempt_cancel("adopt:cancel:deadline", &waiting),
            };
            let answer = execute(&conn, &runtime, target, body.clone(), deadline, None).unwrap();
            assert!(
                matches!(&answer, CancelExecution::Rejected(error)
                if error.code() == ErrorCode::IllegalTransition),
                "{answer:?}"
            );
            assert_eq!(
                state(
                    &conn,
                    "SELECT state FROM automation_attempts WHERE id = ?1",
                    &waiting
                ),
                "timed_out"
            );
            assert_eq!(
                state(
                    &conn,
                    "SELECT status FROM automation_runs WHERE id = ?1",
                    run_id
                ),
                "failed"
            );
            assert_eq!(
                state(
                    &conn,
                    "SELECT state FROM automation_occurrences WHERE id = ?1",
                    "occ.notes-1"
                ),
                "failed"
            );
            assert_eq!(
                execute(&conn, &runtime, target, body, deadline, None).unwrap(),
                answer
            );
            assert_eq!(runtime.0.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn a_waiting_retry_attempt_is_cancelled_with_its_run() {
        let (_temp, conn) = store();
        let runtime = KillCounting::default();
        assert!(
            insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, now()).unwrap()
        );
        let report = dispatch_claimed_occurrences_with_clock(&conn, &runtime, now(), now).unwrap();
        let run_id = report.dispatched[0].clone();
        mark_unconfirmed_stop_for_recovery(&conn, &run_id, "stop not confirmed", now()).unwrap();
        conn.execute(
            "UPDATE sessions SET status = 'orphaned'
             WHERE id = (SELECT session_id FROM automation_runs WHERE id = ?1)",
            [&run_id],
        )
        .unwrap();
        // While the occurrence needs recovery, cancelling is refused, and the
        // answer names the command that resolves it.
        let CancelExecution::Rejected(error) = execute_occurrence_cancel(
            &conn,
            &runtime,
            occurrence_cancel("adopt:cancel:recovering", "occ.notes-1"),
            now(),
        )
        .unwrap() else {
            panic!("a recovering occurrence was cancelled");
        };
        assert_eq!(error.code(), ErrorCode::IllegalTransition);
        assert!(
            serde_json::to_string(&error)
                .unwrap()
                .contains("occurrence.recover.v1"),
            "{error:?}"
        );
        execute_occurrence_recovery(
            &conn,
            json!({ "action": RECOVER_ACTION, "adoptionKey": "adopt:recover:retry",
                    "occurrenceId": "occ.notes-1",
                    "evidenceDetermination": "retry_with_new_attempt" }),
            now(),
        )
        .unwrap();
        let waiting = format!("attempt-{run_id}-2");
        // The settled first attempt is no longer the run's current one.
        assert_eq!(
            refused(
                &conn,
                &runtime,
                attempt_cancel("adopt:cancel:old", &format!("attempt-{run_id}-1")),
                Target::Attempt
            ),
            ErrorCode::IllegalTransition
        );
        let body = attempt_cancel("adopt:cancel:waiting", &waiting);
        let (status, response) =
            crate::control_plane::route_action(cancel_envelope(body.clone()), &conn, &runtime);
        assert_eq!(status, 200, "{response:?}");
        let response = response.result.unwrap();
        assert_eq!(response["outcome"], "committed");
        assert!(super::super::command_envelope::tests::response_validator().is_valid(&response));
        let CancelExecution::Success {
            payload, replayed, ..
        } = execute_attempt_cancel(&conn, &runtime, body, now()).unwrap()
        else {
            panic!("refused");
        };
        assert!(replayed);
        assert_eq!(payload, response["result"]);
        assert_eq!(payload["attemptId"], json!(waiting));
        for (sql, id, expected) in [
            (
                "SELECT state FROM automation_attempts WHERE id = ?1",
                waiting.as_str(),
                "cancelled",
            ),
            (
                "SELECT status FROM automation_runs WHERE id = ?1",
                run_id.as_str(),
                "cancelled",
            ),
            (
                "SELECT state FROM automation_occurrences WHERE id = ?1",
                "occ.notes-1",
                "cancelled",
            ),
        ] {
            assert_eq!(state(&conn, sql, id), expected, "{sql}");
        }
        assert_eq!(runtime.0.load(Ordering::SeqCst), 0, "nothing was running");
        assert_eq!(
            refused(
                &conn,
                &runtime,
                attempt_cancel("adopt:cancel:unknown", "attempt-none-1"),
                Target::Attempt
            ),
            ErrorCode::NotFound
        );
    }
}
