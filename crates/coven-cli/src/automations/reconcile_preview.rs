//! `run.reconcile.preview.v1` (#1909): for one run, what
//! `occurrence.recover.v1` would decide now, and which stored evidence that
//! rests on, without deciding anything.
//!
//! The answer has three parts, each read from one snapshot:
//!
//! - the run's state: run status, occurrence state, latest attempt and
//!   session status;
//! - `findings`: why a held run is held, derived from structured rows only
//!   (a stop fence, the attempt and session states, the deadline, the
//!   routine's lifecycle, and for a Runtime Authority run the verdict
//!   settlement reaches on its stored terminal evidence). The hold's free-text
//!   reason is never read, so it can never leak;
//! - `determinations`: for each evidence determination the command accepts,
//!   whether it would accept it now and the state it would leave, or the code
//!   it would refuse with. These come from the command's own decision
//!   ([`super::recovery::decide`]), so preview and command cannot disagree.
//!
//! A held run's `externalEffect` is always `undetermined`: the store records
//! what the daemon observed, never what the ambiguous work did outside it,
//! and the preview never suggests a retry.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use super::contract::runtime_terminal_evidence::RuntimeTerminalEvidenceVerifier;
use super::ed25519_trust::{Ed25519TerminalEvidenceVerifier, TrustedKeys};
use super::recovery::{decide, recovery_inputs, EvidenceDetermination, MAX_ATTEMPT_NUMBER};
use super::runner::{read_runtime_authority_evidence, EvidenceHold, EvidenceReading};
use crate::timestamp::Rfc3339;

pub(crate) const ACTION: &str = "coven.automations.run.reconcile.preview.v1";

/// The preview of one run, or that no run has the id.
#[derive(Debug)]
pub(crate) enum Lookup {
    Found(Value),
    NotFound,
}

/// The request's run id. A request carries `runId` and nothing else beyond
/// the fields every action may carry.
pub(crate) fn run_id_field(payload: &Value) -> Result<String, String> {
    let invalid = || format!("{ACTION} requires string field `runId` and accepts no other");
    let fields = payload.as_object().ok_or_else(invalid)?;
    if fields
        .keys()
        .any(|field| !matches!(field.as_str(), "action" | "runId" | "origin" | "intentId"))
    {
        return Err(invalid());
    }
    match fields.get("runId").and_then(Value::as_str) {
        Some(run_id)
            if !run_id.is_empty()
                && run_id.len() <= 512
                && run_id.trim() == run_id
                && !run_id.chars().any(char::is_control) =>
        {
            Ok(run_id.to_owned())
        }
        _ => Err(invalid()),
    }
}

/// Previews `run_id` at `now`, verifying a Runtime Authority run's evidence
/// with the store's trusted terminal-observer keys, as settlement does. Like
/// settlement, it reads the keys only for such a run: a run's authority
/// profile never changes, and a plain run's preview does not depend on them.
pub(crate) fn preview(
    conn: &Connection,
    run_id: &str,
    now: DateTime<Utc>,
) -> Result<Lookup, String> {
    preview_with_key_loader(conn, run_id, now, observer_keys)
}

fn observer_keys(conn: &Connection) -> Result<TrustedKeys, String> {
    super::authority_keys::trusted_keys(
        conn,
        super::authority_keys::AuthorityKeyRole::TerminalObserver,
    )
    .map_err(|error| format!("failed to read the terminal-observer keys: {error:#}"))
}

fn preview_with_key_loader(
    conn: &Connection,
    run_id: &str,
    now: DateTime<Utc>,
    load_keys: impl FnOnce(&Connection) -> Result<TrustedKeys, String>,
) -> Result<Lookup, String> {
    // Pin the profile, observer keys and evidence to the same snapshot.
    // A rotation between the key and evidence reads must not mix generations.
    with_snapshot(conn, |snapshot| {
        let authority_bound: bool = snapshot
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM automation_runs
                            WHERE id = ?1 AND authority_profile IS NOT NULL)",
                [run_id],
                |row| row.get(0),
            )
            .map_err(|error| format!("failed to read the run's authority profile: {error}"))?;
        let keys = if authority_bound {
            load_keys(snapshot)?
        } else {
            TrustedKeys::default()
        };
        preview_in(
            snapshot,
            run_id,
            &Ed25519TerminalEvidenceVerifier(&keys),
            now,
        )
    })
}

/// Use a fixture verifier with the same snapshot boundary as production.
#[cfg(test)]
pub(crate) fn preview_with(
    conn: &Connection,
    run_id: &str,
    verifier: &dyn RuntimeTerminalEvidenceVerifier,
    now: DateTime<Utc>,
) -> Result<Lookup, String> {
    with_snapshot(conn, |snapshot| preview_in(snapshot, run_id, verifier, now))
}

fn with_snapshot(
    conn: &Connection,
    read: impl FnOnce(&Connection) -> Result<Lookup, String>,
) -> Result<Lookup, String> {
    let snapshot = conn
        .unchecked_transaction()
        .map_err(|error| format!("failed to begin the reconcile preview: {error}"))?;
    let lookup = read(&snapshot);
    snapshot
        .rollback()
        .map_err(|error| format!("failed to end the reconcile preview: {error}"))?;
    lookup
}

/// The run as the preview reads it.
struct RunRow {
    automation_id: String,
    occurrence_id: Option<String>,
    status: String,
    authority_profile: Option<String>,
    timeout_at: Option<String>,
}

fn preview_in(
    conn: &Connection,
    run_id: &str,
    verifier: &dyn RuntimeTerminalEvidenceVerifier,
    now: DateTime<Utc>,
) -> Result<Lookup, String> {
    let run: Option<RunRow> = conn
        .query_row(
            "SELECT automation_id, occurrence_id, status, authority_profile, timeout_at
             FROM automation_runs WHERE id = ?1",
            [run_id],
            |row| {
                Ok(RunRow {
                    automation_id: row.get(0)?,
                    occurrence_id: row.get(1)?,
                    status: row.get(2)?,
                    authority_profile: row.get(3)?,
                    timeout_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(|error| format!("failed to read the run: {error}"))?;
    let Some(run) = run else {
        return Ok(Lookup::NotFound);
    };
    let occurrence_state: Option<String> = match &run.occurrence_id {
        Some(occurrence_id) => conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = ?1",
                [occurrence_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| format!("failed to read the run's occurrence: {error}"))?,
        None => None,
    };
    let attempt: Option<(i64, String, Option<String>)> = conn
        .query_row(
            "SELECT attempt.attempt_number, attempt.state, session.status
             FROM automation_attempts AS attempt
             LEFT JOIN sessions AS session ON session.id = attempt.session_id
             WHERE attempt.run_id = ?1
             ORDER BY attempt.attempt_number DESC LIMIT 1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| format!("failed to read the run's latest attempt: {error}"))?;

    let held = run.status == "running" && occurrence_state.as_deref() == Some("recovery_required");
    let findings = if held {
        findings(conn, run_id, &run, attempt.as_ref(), verifier, now)?
    } else {
        Vec::new()
    };
    let determinations = match &run.occurrence_id {
        Some(occurrence_id) => determinations(conn, occurrence_id, run_id, now)?,
        None => Vec::new(),
    };
    let (attempt_view, session_status) = match attempt {
        Some((number, state, session_status)) => (
            json!({ "number": number, "state": state }),
            json!(session_status),
        ),
        None => (Value::Null, Value::Null),
    };
    Ok(Lookup::Found(json!({
        "runId": run_id,
        "occurrenceId": run.occurrence_id,
        "automationId": run.automation_id,
        "observedAt": now.millis_z(),
        "runStatus": run.status,
        "occurrenceState": occurrence_state,
        "attempt": attempt_view,
        "sessionStatus": session_status,
        "held": held,
        "externalEffect": if held { json!("undetermined") } else { Value::Null },
        "findings": findings,
        "determinations": determinations,
    })))
}

/// Each determination as `occurrence.recover.v1` would answer it now. Empty
/// when the command would act on another run of the occurrence, since this
/// run's preview would then describe a different decision.
fn determinations(
    conn: &Connection,
    occurrence_id: &str,
    run_id: &str,
    now: DateTime<Utc>,
) -> Result<Vec<Value>, String> {
    let inputs = recovery_inputs(conn, occurrence_id)?;
    if let Ok(inputs) = &inputs {
        if inputs
            .run
            .as_ref()
            .is_some_and(|(running, ..)| running != run_id)
        {
            return Ok(Vec::new());
        }
    }
    let mut answers = Vec::with_capacity(EvidenceDetermination::ALL.len());
    for determination in EvidenceDetermination::ALL {
        let decision = match &inputs {
            Ok(inputs) => decide(conn, inputs, determination, now)?,
            Err(refusal) => Err(refusal.clone()),
        };
        answers.push(match decision {
            Ok(decision) => json!({
                "determination": determination.as_str(),
                "accepted": true,
                "resultingState": decision.resulting_state(),
            }),
            Err(refusal) => json!({
                "determination": determination.as_str(),
                "accepted": false,
                "refusalCode": refusal.code(),
            }),
        });
    }
    Ok(answers)
}

/// Why a held run is held, in a fixed order, from structured rows only.
fn findings(
    conn: &Connection,
    run_id: &str,
    run: &RunRow,
    attempt: Option<&(i64, String, Option<String>)>,
    verifier: &dyn RuntimeTerminalEvidenceVerifier,
    now: DateTime<Utc>,
) -> Result<Vec<&'static str>, String> {
    let mut findings = Vec::new();
    let authority_bound = run.authority_profile.is_some();
    if authority_bound {
        findings.push("authority_bound");
        findings.push(
            match read_runtime_authority_evidence(conn, run_id, verifier)? {
                EvidenceReading::Held(hold) => evidence_finding(hold),
                // Complete evidence that arrived after the hold: settlement keeps
                // the run held for the owner.
                EvidenceReading::Complete(_) => "terminal_evidence_complete",
            },
        );
    }
    if super::cancellation::has_pending_cancellation(conn, run_id)? {
        findings.push("cancel_pending");
    }
    let fence: Option<String> = conn
        .query_row(
            "SELECT execution_expires_at FROM automation_stop_fences WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("failed to read the run's stop fence: {error}"))?;
    if let Some((number, state, session_status)) = attempt {
        let active = matches!(state.as_str(), "dispatching" | "started" | "observing");
        // Only a shutdown leaves a plain run held with its latest attempt
        // still active and no stop fence; startup reconciliation moves it.
        if active && fence.is_none() && !authority_bound {
            findings.push("restart_reconciliation_pending");
        }
        if state == "ambiguous" {
            findings.push("attempt_ambiguous");
        }
        match session_status.as_deref() {
            Some("created" | "running") => findings.push("session_live"),
            Some("orphaned") => findings.push("session_orphaned"),
            _ => {}
        }
        if *number >= MAX_ATTEMPT_NUMBER {
            findings.push("attempts_exhausted");
        }
    }
    if let Some(expires_at) = fence {
        findings.push(if before(&expires_at, now)? {
            "stop_fence_live"
        } else {
            "stop_fence_expired"
        });
    }
    if let Some(timeout_at) = &run.timeout_at {
        if !before(timeout_at, now)? {
            findings.push("deadline_passed");
        }
    }
    let lifecycle: Option<String> = conn
        .query_row(
            "SELECT lifecycle_state FROM automation_definitions
             WHERE id = ?1 AND tombstoned_at IS NULL",
            [&run.automation_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("failed to read the run's routine: {error}"))?;
    if lifecycle.as_deref() != Some("active") {
        findings.push("routine_not_active");
    }
    Ok(findings)
}

/// Whether `now` is still before the stored instant `at`.
fn before(at: &str, now: DateTime<Utc>) -> Result<bool, String> {
    crate::timestamp::parse_rfc3339(at)
        .map(|at| now < at)
        .map_err(|error| format!("a stored instant is invalid: {error}"))
}

const fn evidence_finding(hold: EvidenceHold) -> &'static str {
    match hold {
        EvidenceHold::Missing => "terminal_evidence_missing",
        EvidenceHold::Unverifiable => "terminal_evidence_unverifiable",
        EvidenceHold::Partial => "terminal_evidence_partial",
        EvidenceHold::Unknown => "terminal_evidence_unknown",
        EvidenceHold::PolicyViolating => "terminal_evidence_policy_violating",
        EvidenceHold::ScopedReadUnreconciled => "scoped_read_unreconciled",
        EvidenceHold::ScopedReadWithheld => "scoped_read_withheld",
    }
}

#[cfg(test)]
#[path = "reconcile_preview_tests.rs"]
mod tests;
