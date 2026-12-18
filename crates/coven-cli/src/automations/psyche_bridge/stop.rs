//! Owner cancellation of one immutable, sessionless Psyche attempt.
use super::*;
use crate::automations::cancel_commands::{CancelExecution, TerminalAdoption};
use crate::timestamp::UtcTime;

pub(super) const SCHEMA: &str = "
CREATE TABLE automation_psyche_stops_v1(
    attempt_id TEXT PRIMARY KEY NOT NULL REFERENCES automation_psyche_invocations_v1(attempt_id),
    invocation_digest TEXT NOT NULL CHECK(length(invocation_digest)=64),
    adoption_key TEXT NOT NULL UNIQUE REFERENCES automation_command_adoptions(adoption_key) DEFERRABLE INITIALLY DEFERRED,
    principal_id TEXT NOT NULL REFERENCES automation_owner_principal(principal_id),
    requested_at TEXT NOT NULL,
    confirmed_at TEXT
);
CREATE TRIGGER automation_psyche_stop_retained BEFORE DELETE ON automation_psyche_stops_v1
BEGIN SELECT RAISE(ABORT,'retained Psyche stop'); END;
CREATE TRIGGER automation_psyche_stop_unique BEFORE INSERT ON automation_psyche_stops_v1
WHEN NEW.confirmed_at IS NOT NULL OR EXISTS(SELECT 1 FROM automation_psyche_stops_v1 WHERE attempt_id=NEW.attempt_id OR adoption_key=NEW.adoption_key)
BEGIN SELECT RAISE(ABORT,'immutable Psyche stop'); END;
CREATE TRIGGER automation_psyche_stop_confirmation BEFORE UPDATE ON automation_psyche_stops_v1
WHEN OLD.confirmed_at IS NOT NULL OR NEW.confirmed_at IS NULL OR OLD.attempt_id!=NEW.attempt_id
 OR OLD.invocation_digest!=NEW.invocation_digest OR OLD.adoption_key!=NEW.adoption_key OR OLD.principal_id!=NEW.principal_id OR OLD.requested_at!=NEW.requested_at
BEGIN SELECT RAISE(ABORT,'immutable Psyche stop'); END;
";

/// The host's authenticated termination of the worker this producer stopped, retained
/// beside the stop it confirms. Installed with the first such confirmation.
pub(super) const TERMINATION_SCHEMA: &str = "
CREATE TABLE automation_psyche_terminations_v1(
    attempt_id TEXT PRIMARY KEY NOT NULL REFERENCES automation_psyche_stops_v1(attempt_id),
    execution_id TEXT NOT NULL CHECK(length(execution_id) BETWEEN 18 AND 128),
    role TEXT NOT NULL CHECK(length(role) BETWEEN 1 AND 64),
    assignment_digest TEXT NOT NULL CHECK(length(assignment_digest)=71),
    stop_permit_digest TEXT NOT NULL CHECK(length(stop_permit_digest)=71),
    confirmed_at TEXT NOT NULL
);
CREATE TRIGGER automation_psyche_termination_retained BEFORE DELETE ON automation_psyche_terminations_v1
BEGIN SELECT RAISE(ABORT,'retained Psyche termination'); END;
CREATE TRIGGER automation_psyche_termination_immutable BEFORE UPDATE ON automation_psyche_terminations_v1
BEGIN SELECT RAISE(ABORT,'immutable Psyche termination'); END;
";

pub(in crate::automations) fn packet_for_attempt(
    conn: &Connection,
    attempt: &str,
) -> Result<Option<Value>> {
    if !schema::installed(conn)? {
        return Ok(None);
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT packet FROM automation_psyche_invocations_v1 WHERE attempt_id=?1",
            [attempt],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.map(|s| serde_json::from_str(&s)).transpose()?)
}

struct Fence {
    key: String,
    requested: String,
    confirmed: Option<String>,
}

// A partially restored store can retain the original command after losing the adjunct.
// That independently retained request still fences admission, but cannot confirm a stop.
fn adopted_request(conn: &Connection, packet: &Value, key: Option<&str>) -> Result<bool> {
    let inv = &packet["invocation"];
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM automation_command_adoptions WHERE automation_id=?1
         AND command='attempt.cancel.v1' AND outcome='committed' AND (?3 IS NULL OR adoption_key=?3)
         AND json_extract(response_json,'$.result.psycheStopRequest')=1
         AND json_extract(response_json,'$.result.attemptId')=?2)",
        params![inv["automationId"].as_str(), inv["attemptId"].as_str(), key],
        |row| row.get(0),
    )?)
}

fn fence(conn: &Connection, packet: &Value) -> Result<Option<Fence>> {
    if !schema::has(conn, schema::Adjunct::Stop)? {
        return Ok(None);
    }
    let inv = &packet["invocation"];
    let row: Option<(String, Fence)> = conn
        .query_row(
            "SELECT invocation_digest, adoption_key, requested_at, confirmed_at
         FROM automation_psyche_stops_v1 WHERE attempt_id=?1",
            [inv["attemptId"].as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    Fence {
                        key: row.get(1)?,
                        requested: row.get(2)?,
                        confirmed: row.get(3)?,
                    },
                ))
            },
        )
        .optional()?;
    let Some((digest, record)) = row else {
        return Ok(None);
    };
    ensure!(
        inv["integrity"]["value"] == digest,
        "stop bound to different producer invocation"
    );
    Ok(Some(record))
}

pub(super) fn check(conn: &Connection, packet: &Value) -> Result<()> {
    if fence(conn, packet)?.is_some() || adopted_request(conn, packet, None)? {
        return Err(refused(
            ErrorCode::CancelPending,
            "Owner stop fence prevents Psyche host admission.",
        ));
    }
    Ok(())
}
fn refusal(code: ErrorCode, reason: &str) -> CancelExecution {
    CancelExecution::Rejected(rejection(code, reason))
}
fn state(conn: &Connection, packet: &Value) -> Result<(String, String, String, Option<String>)> {
    let inv = &packet["invocation"];
    Ok(conn.query_row(
        "SELECT a.state,r.status,o.state,(SELECT receipt_id FROM automation_psyche_results_v1 WHERE adoption_key=a.adoption_key)
         FROM automation_attempts a JOIN automation_runs r ON r.id=a.run_id JOIN automation_occurrences o ON o.id=a.occurrence_id
         WHERE a.id=?1 AND a.adoption_key=?2 AND r.id=?3 AND o.id=?4 AND r.occurrence_id=o.id
         AND a.occurrence_fence_generation=o.attempt AND r.runtime='psyche' AND a.session_id IS NULL AND r.session_id IS NULL
         AND NOT EXISTS(SELECT 1 FROM automation_attempts newer WHERE newer.run_id=r.id AND newer.attempt_number>a.attempt_number)",
        params![inv["attemptId"].as_str(), inv["invocationKey"].as_str(), inv["runId"].as_str(), inv["occurrenceId"].as_str()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?)
}

/// Whether an unconfirmed owner stop of this exact attempt has durably committed with its
/// adopted request, while the attempt still runs without a retained result. Only then may
/// the running worker be stopped.
pub(super) fn committed(conn: &Connection, packet: &Value) -> Result<bool> {
    let Some(stop) = fence(conn, packet)? else {
        return Ok(false);
    };
    if stop.confirmed.is_some() || !adopted_request(conn, packet, Some(&stop.key))? {
        return Ok(false);
    }
    let (attempt, run, occurrence, receipt) = state(conn, packet)?;
    Ok(attempt == "started" && run == "running" && occurrence == "running" && receipt.is_none())
}

/// Whether the retained termination confirms this exact stop.
fn is_terminated(conn: &Connection, packet: &Value, confirmed: &str) -> Result<bool> {
    if !schema::has(conn, schema::Adjunct::Termination)? {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM automation_psyche_terminations_v1 WHERE attempt_id=?1 AND confirmed_at=?2)",
        params![packet["invocation"]["attemptId"].as_str(), confirmed],
        |row| row.get(0),
    )?)
}

pub(in crate::automations) fn request(
    conn: &Connection,
    packet: &Value,
    key: &str,
    now: UtcTime,
) -> Result<CancelExecution> {
    let (attempt, run, occurrence, receipt) = state(conn, packet)?;
    if attempt != "started" || run != "running" || occurrence != "running" || receipt.is_some() {
        return Ok(refusal(
            ErrorCode::IllegalTransition,
            "Only the current running Psyche attempt can be stopped.",
        ));
    }
    if fence(conn, packet)?.is_none() {
        if adopted_request(conn, packet, None)? {
            return Ok(refusal(
                ErrorCode::CancelPending,
                "Retained stop request has missing fence evidence. Reconcile the attempt.",
            ));
        }
        schema::ensure_adjunct(conn, schema::Adjunct::Stop)?;
        let inv = &packet["invocation"];
        let at = now.millis_z();
        let principal = crate::automations::owner_grants::owner_principal_id(conn, &at)?;
        conn.execute(
            "INSERT INTO automation_psyche_stops_v1(attempt_id,invocation_digest,adoption_key,principal_id,requested_at)
             VALUES(?1,?2,?3,?4,?5)",
            params![inv["attemptId"].as_str(), inv["integrity"]["value"].as_str(), key, principal, at],
        )?;
    }
    Ok(refusal(
        ErrorCode::CancelPending,
        "Owner stop request recorded. Reconcile the original Psyche attempt for confirmation.",
    ))
}

pub(in crate::automations) fn reply(
    conn: &Connection,
    packet: &Value,
    key: &str,
) -> Result<CancelExecution> {
    let Some(stop) = fence(conn, packet)? else {
        return Ok(refusal(
            ErrorCode::CancelPending,
            "Original stop evidence is unavailable. Reconcile the attempt.",
        ));
    };
    if !adopted_request(conn, packet, Some(&stop.key))? {
        return Ok(refusal(
            ErrorCode::CancelPending,
            "Stop command evidence unavailable. Reconcile the attempt.",
        ));
    }
    let (attempt, run, occurrence, receipt) = state(conn, packet)?;
    if receipt.is_some() {
        return Ok(refusal(
            ErrorCode::IllegalTransition,
            "Psyche execution has terminal evidence. Preserve its original receipt.",
        ));
    }
    if let Some(at) = stop.confirmed {
        if attempt == "cancelled"
            && run == "cancelled"
            && occurrence == "cancelled"
            && (super::recovery::is_withheld(conn, packet)?
                || (super::recovery::is_issued(conn, packet)? && is_terminated(conn, packet, &at)?))
        {
            let inv = &packet["invocation"];
            return Ok(CancelExecution::Success {
                payload: json!({"status":"cancelled","attemptId":inv["attemptId"],"runId":inv["runId"],"occurrenceId":inv["occurrenceId"],"cancelledAt":at}),
                replayed: true,
                terminal: TerminalAdoption {
                    key: key.to_owned(),
                    command: "attempt.cancel.v1",
                    replayed: true,
                },
            });
        }
    }
    Ok(refusal(
        ErrorCode::CancelPending,
        "Owner stop request recorded. Reconcile the original Psyche attempt for confirmation.",
    ))
}

pub(super) fn acknowledge_withheld(conn: &Connection, packet: &Value) -> Result<()> {
    let Some(stop) = fence(conn, packet)? else {
        return Ok(());
    };
    ensure!(stop.confirmed.is_none(), "stop already acknowledged");
    if !adopted_request(conn, packet, Some(&stop.key))? {
        return Ok(());
    }
    let (attempt, run, occurrence, receipt) = state(conn, packet)?;
    ensure!(
        attempt == "started" && run == "running" && occurrence == "running" && receipt.is_none(),
        "exact attempt changed before no-entry confirmation"
    );
    let now = UtcTime::now();
    cancel(
        conn,
        packet,
        "Owner stopped before Psyche host admission.",
        now,
    )?;
    confirm(conn, &stop.key, &now.millis_z())
}

/// Settles the exact attempt, its occurrence and its run as cancelled, in the caller's
/// durable transaction.
fn cancel(conn: &Connection, packet: &Value, reason: &str, now: UtcTime) -> Result<()> {
    let inv = &packet["invocation"];
    let at = now.millis_z();
    let changed = conn.execute(
        "UPDATE automation_attempts SET state='cancelled', failure_class='cancelled', state_reason=?4, settled_at=?3
         WHERE id=?1 AND adoption_key=?2 AND state='started'",
        params![inv["attemptId"].as_str(), inv["invocationKey"].as_str(), at, reason],
    )?;
    ensure!(changed == 1, "attempt changed before stop acknowledgment");
    ensure!(
        occurrences::settle_occurrence(
            conn,
            inv["occurrenceId"].as_str().context("missing occurrence")?,
            "cancelled",
            Some(reason),
            now
        )
        .map_err(anyhow::Error::msg)?,
        "occurrence changed"
    );
    ensure!(
        runs::record_run_finish(
            conn,
            inv["runId"].as_str().context("missing run")?,
            runs::RunFinish {
                status: "cancelled",
                exit_code: None,
                session_id: None,
                log_json: None,
                output_commit: None
            },
            now
        )?,
        "run changed"
    );
    Ok(())
}

fn confirm(conn: &Connection, key: &str, at: &str) -> Result<()> {
    let confirmed = conn.execute(
        "UPDATE automation_psyche_stops_v1 SET confirmed_at=?2 WHERE adoption_key=?1 AND confirmed_at IS NULL",
        params![key, at],
    )?;
    ensure!(confirmed == 1, "stop fence changed");
    Ok(())
}

/// Confirms the owner stop from the host's live, authenticated answer to the one worker
/// stop this process wrote. The report must name exactly that worker, the stop must still
/// be unconfirmed with its adopted request, the host permit must have been issued, and the
/// attempt must still run with no retained result. Anything else confirms nothing, and
/// the stop stays pending. Returns whether the attempt was cancelled.
pub(super) fn acknowledge_terminated(
    conn: &Connection,
    packet: &Value,
    stopped: &super::worker::Stopped,
    report: &Value,
) -> Result<bool> {
    if *report != stopped.lane.terminated() {
        return Ok(false);
    }
    crate::store::durable_transaction(conn, || {
        let key = packet["invocation"]["invocationKey"]
            .as_str()
            .context("missing invocation key")?;
        if required_packet(conn, key)? != *packet || !committed(conn, packet)? {
            return Ok(false);
        }
        let Some(stop) = fence(conn, packet)? else {
            return Ok(false);
        };
        if !super::recovery::is_issued(conn, packet)? {
            return Ok(false);
        }
        let now = UtcTime::now();
        let at = now.millis_z();
        cancel(
            conn,
            packet,
            "Owner stop terminated the running Psyche worker.",
            now,
        )?;
        schema::ensure_adjunct(conn, schema::Adjunct::Termination)?;
        conn.execute(
            "INSERT INTO automation_psyche_terminations_v1(attempt_id,execution_id,role,assignment_digest,stop_permit_digest,confirmed_at)
             VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                packet["invocation"]["attemptId"].as_str(),
                stopped.lane.execution,
                stopped.lane.role,
                stopped.lane.assignment,
                stopped.permit,
                at
            ],
        )?;
        confirm(conn, &stop.key, &at)?;
        Ok(true)
    })
}

pub(super) fn projection(
    conn: &Connection,
    packet: &Value,
    conflict: bool,
    observed: bool,
) -> Result<Value> {
    let Some(stop) = fence(conn, packet)? else {
        return if adopted_request(conn, packet, None)? {
            Ok(
                json!({"state":"evidence_unavailable","attemptId":packet["invocation"]["attemptId"]}),
            )
        } else {
            Ok(Value::Null)
        };
    };
    if !adopted_request(conn, packet, Some(&stop.key))? {
        return Ok(
            json!({"state":"evidence_unavailable","attemptId":packet["invocation"]["attemptId"]}),
        );
    }
    let (attempt, run, occurrence, _) = state(conn, packet)?;
    let cancelled = attempt == "cancelled" && run == "cancelled" && occurrence == "cancelled";
    let status = if conflict || (observed && stop.confirmed.is_some()) {
        "evidence_conflict"
    } else if stop.confirmed.is_some() && cancelled && super::recovery::is_withheld(conn, packet)? {
        "confirmed_no_entry"
    } else if let Some(at) = stop.confirmed.as_deref().filter(|_| cancelled) {
        if super::recovery::is_issued(conn, packet)? && is_terminated(conn, packet, at)? {
            "confirmed_terminated"
        } else {
            "evidence_conflict"
        }
    } else if stop.confirmed.is_some() {
        "evidence_conflict"
    } else if observed {
        "effect_observed"
    } else {
        "requested"
    };
    Ok(
        json!({"state":status,"adoptionKey":stop.key,"requestedAt":stop.requested,"confirmedAt":stop.confirmed,"attemptId":packet["invocation"]["attemptId"]}),
    )
}

/// A charge survives owner cancellation. Require the exact durable attempt,
/// run and occurrence, including the stop evidence for a confirmed cancellation.
/// An unsettled attempt never implies that a worker entered or stopped.
pub(super) fn verify_charge_state(
    conn: &Connection,
    packet: &Value,
    settled: Option<&str>,
) -> Result<()> {
    let (attempt, run, occurrence, receipt) = state(conn, packet)?;
    let stop = projection(conn, packet, false, settled.is_some())?;
    let disposition = stop["state"].as_str();
    let consistent = match settled {
        Some(outcome) => {
            attempt == outcome
                && run == outcome
                && occurrence == outcome
                && receipt.is_some()
                && (stop.is_null() || disposition == Some("effect_observed"))
        }
        None if attempt == "started" => {
            run == "running"
                && occurrence == "running"
                && receipt.is_none()
                && (stop.is_null() || disposition == Some("requested"))
        }
        None => {
            attempt == "cancelled"
                && run == "cancelled"
                && occurrence == "cancelled"
                && receipt.is_none()
                && matches!(
                    disposition,
                    Some("confirmed_no_entry" | "confirmed_terminated")
                )
        }
    };
    ensure!(consistent, "inconsistent charged attempt");
    Ok(())
}
