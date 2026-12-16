//! An explicit owner disposition of capacity, independent of the execution outcome.
//! The immutable command adoption is the fence. No session, attempt, receipt or
//! occurrence is rewritten. The existing store gate denies held attempts.
use super::{
    adopt, adopted, checked_owner, owner_request, typed_error, CommandAuthority, ErrorCode,
    MissionExecution, MISSION_ENVELOPE,
};
use crate::automations::{
    authority_keys::{self, AuthorityKeyRole},
    contract::{
        runtime_terminal_evidence::RuntimeTerminalEvidenceClassification as Class,
        types::{MissionRecoverPayload, TerminalOutcome},
    },
    ed25519_trust::Ed25519TerminalEvidenceVerifier,
    runtime_terminal_evidence::{
        read_verified_runtime_terminal_evidence_with_binding, RuntimeTerminalEvidenceLookup,
    },
};
use crate::timestamp::UtcTime;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

const COMMAND: &str = "mission.recover.v1";

/// A stop decision cannot be based on a partial write or the mere existence
/// of a file. Restrict the read to the fixed-size guardian record.
fn quiescent(path: &std::path::Path) -> bool {
    use std::io::Read;
    let expected = crate::pty_runner::CONTAINMENT_QUIESCENT_RECEIPT;
    if !std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.len() == expected.len() as u64)
    {
        return false;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .is_ok()
        && bytes == expected
}

/// A timeout can lose the stop acknowledgement just before a signed exit.
/// The old fence remains as history. Only an expired timeout reservation
/// for this precise session can pass here, and the signed failure, closed
/// channel and guardian proof remain mandatory below.
fn timeout_inactive(
    deadline: &str,
    acquired: &str,
    expires: &str,
    produced: &str,
    now: UtcTime,
) -> bool {
    use crate::timestamp::parse_rfc3339;
    let (Ok(deadline), Ok(acquired), Ok(expires), Ok(produced)) = (
        parse_rfc3339(deadline),
        parse_rfc3339(acquired),
        parse_rfc3339(expires),
        parse_rfc3339(produced),
    ) else {
        return false;
    };
    deadline <= acquired
        && acquired < expires
        && acquired <= produced
        && produced <= now
        && expires <= now
}

/// All readers operate under a single snapshot. In particular, acquire the
/// SQLite write lock before inspecting evidence for a recovery or a new submit.
fn proof(conn: &Connection, id: &str, owner: &str) -> Result<Value, &'static str> {
    let (attempt, session, run, status, occurrence, root, revision, late_timeout) = conn.query_row(
        "SELECT a.id,s.id,r.id,s.status,o.id,m.familiar_root_id,m.familiar_revision_id,
                a.state='ambiguous'
         FROM automation_missions m
         JOIN automation_occurrences o ON o.id=m.occurrence_id AND o.automation_id=m.automation_id
         JOIN automation_runs r ON r.occurrence_id=o.id AND r.automation_id=m.automation_id
         JOIN automation_attempts a ON a.run_id=r.id AND a.occurrence_id=o.id
         JOIN sessions s ON s.id=r.session_id AND s.id=a.session_id
         WHERE m.mission_id=?1 AND m.principal_id=?2 AND m.automation_id=?1
           AND m.envelope_id=?3 AND m.envelope_descriptor_digest=?4
           AND o.state='recovery_required' AND o.attempt=1 AND a.attempt_number=1
           AND r.status='running'
           AND (
             (a.state='started' AND a.settled_at IS NULL
              AND NOT EXISTS (SELECT 1 FROM automation_stop_fences WHERE run_id=r.id OR session_id=s.id))
             OR
             (a.state='ambiguous' AND a.failure_class='ambiguous_evidence' AND s.status='failed'
              AND EXISTS (SELECT 1 FROM automation_stop_fences f WHERE f.run_id=r.id
                          AND f.session_id=s.id AND f.owner='timeout' AND f.operation_key IS NULL
                          AND f.acquired_at=a.settled_at)
              AND NOT EXISTS (SELECT 1 FROM automation_stop_fences WHERE session_id=s.id AND run_id!=r.id))
           )
           AND r.authority_profile='coven.automations.authority.v1' AND r.receipt_id IS NULL
           AND (SELECT count(*) FROM automation_attempts WHERE occurrence_id=o.id)=1
           AND (SELECT count(*) FROM automation_runs WHERE occurrence_id=o.id)=1
           AND NOT EXISTS (SELECT 1 FROM automation_receipts WHERE occurrence_id=o.id OR run_id=r.id OR attempt_id=a.id)
           AND NOT EXISTS (SELECT 1 FROM automation_cancellations WHERE (run_id=r.id OR session_id=s.id) AND state!='recovery_required')",
        [id, owner, MISSION_ENVELOPE.descriptor_version, &MISSION_ENVELOPE.descriptor_digest()],
        |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
            r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?,
            r.get::<_, String>(6)?, r.get::<_, bool>(7)?,
        )),
    )
    .optional()
    .map_err(|_| "store_unavailable")?
    .ok_or("ownership_unresolved")?;
    let keys = authority_keys::trusted_keys(conn, AuthorityKeyRole::TerminalObserver)
        .map_err(|_| "trust_unavailable")?;
    let (verified, binding) = read_verified_runtime_terminal_evidence_with_binding(
        conn,
        RuntimeTerminalEvidenceLookup::AttemptId(&attempt),
        &Ed25519TerminalEvidenceVerifier(&keys),
    )
    .map_err(|_| "unverifiable_evidence")?
    .ok_or("missing_evidence")?;
    let evidence = verified.evidence;
    if evidence.session_id.as_str() != session
        || evidence.run_id.as_str() != run
        || evidence.attempt_id.as_str() != attempt
        || binding.runtime.descriptor_digest.value.as_str() != MISSION_ENVELOPE.descriptor_digest()
        || binding.principal.principal_id.as_str() != owner
        || binding.familiar.familiar_root_id.as_str() != root
        || binding.familiar.identity_revision_id.as_str() != revision
        || binding.base.occurrence_id.as_str() != occurrence
        || binding.base.automation_id.as_str() != id
    {
        return Err("conflicting_evidence");
    }
    if late_timeout {
        let inactive = conn
            .query_row(
                "SELECT r.timeout_at, f.acquired_at, f.execution_expires_at
             FROM automation_runs r JOIN automation_stop_fences f ON f.run_id=r.id WHERE r.id=?1",
                [&run],
                |row| {
                    Ok(timeout_inactive(
                        &row.get::<_, String>(0)?,
                        &row.get::<_, String>(1)?,
                        &row.get::<_, String>(2)?,
                        evidence.produced_at.as_str(),
                        UtcTime::now(),
                    ))
                },
            )
            .unwrap_or(false);
        if !inactive || evidence.disposition != TerminalOutcome::Failed {
            return Err("ownership_unresolved");
        }
    }
    if !matches!(
        verified.classification,
        Class::AuthenticatedUnknown | Class::AuthenticatedPartialOrAmbiguous
    ) {
        return Err("receipt_review_required");
    }
    if !matches!(
        crate::automations::scoped_read_settlement::reconcile(conn, &attempt, None),
        Ok(Ok(_))
    ) {
        return Err("channel_unresolved");
    }
    match (evidence.disposition, status.as_str()) {
        // The observer signs these dispositions only in settle_confirmed_stop.
        (TerminalOutcome::Cancelled, "cancelled") | (TerminalOutcome::TimedOut, "killed") => {}
        (TerminalOutcome::Failed, "failed") | (TerminalOutcome::Ambiguous, "killed") => {
            // A failed exit alone cannot distinguish a wait error or an
            // uncontained descendant from a successfully reaped process tree.
            let home = authority_keys::store_home(conn).ok_or("termination_unverified")?;
            let path = crate::automations::runner::containment_receipt_path(&home, &session);
            if !quiescent(&path) {
                return Err("termination_unverified");
            }
        }
        _ => return Err("conflicting_evidence"),
    }
    Ok(
        json!({"missionId":id,"principalId":owner,"occurrenceId":occurrence,"attemptId":attempt,
        "runId":run,"sessionId":session,"disposition":evidence.disposition,"evidenceDigest":evidence.integrity.value,
        "capacity":"released","execution":"unknown","retryAllowed":false}),
    )
}

fn existing(conn: &Connection, id: &str) -> Result<Option<Value>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT response_json FROM automation_command_adoptions
        WHERE automation_id=?1 AND command=?2 AND outcome='committed' LIMIT 2",
        )
        .map_err(|_| "cannot read capacity fence")?;
    let mut rows = stmt
        .query([id, COMMAND])
        .map_err(|_| "cannot query capacity fence")?;
    let Some(row) = rows.next().map_err(|_| "cannot read capacity fence")? else {
        return Ok(None);
    };
    let text: String = row.get(0).map_err(|_| "missing capacity decision")?;
    let stored: Value = serde_json::from_str(&text).map_err(|_| "invalid capacity decision")?;
    if rows
        .next()
        .map_err(|_| "cannot read capacity fence")?
        .is_some()
        || stored["outcome"] != "committed"
    {
        return Err("conflicting capacity decisions".into());
    }
    Ok(Some(stored["result"].clone()))
}

pub(super) fn released(conn: &Connection, id: &str, owner: &str) -> bool {
    let Ok(Some(stored)) = existing(conn, id) else {
        return false;
    };
    proof(conn, id, owner).is_ok_and(|current| current == stored)
}

pub(super) fn describe(conn: &Connection, id: &str, owner: &str, info: &mut Value) {
    info["capacity"] = json!("held");
    info["action"] = json!("review_evidence");
    match (proof(conn, id, owner), existing(conn, id)) {
        (Ok(proven), stored) => {
            let action = match stored {
                Ok(None) => "fence_stopped_attempt",
                Ok(Some(ref prior)) if *prior == proven => {
                    info["capacity"] = json!("released");
                    "submit_new_mission"
                }
                _ => {
                    info["blocker"] = json!("conflicting_fence");
                    return;
                }
            };
            for key in [
                "attemptId",
                "runId",
                "sessionId",
                "evidenceDigest",
                "disposition",
                "execution",
                "retryAllowed",
            ] {
                info[key] = proven[key].clone();
            }
            info["action"] = json!(action);
        }
        (Err(why), _) => info["blocker"] = json!(why),
    }
}

pub(crate) fn recover(
    conn: &Connection,
    authority: CommandAuthority,
    body: Value,
    now: UtcTime,
) -> Result<MissionExecution, String> {
    let (key, payload, digest) = match owner_request(authority, &body, COMMAND)? {
        Ok(request) => request,
        Err(answer) => return Ok(answer),
    };
    let Ok(request) = serde_json::from_value::<MissionRecoverPayload>(payload) else {
        return Ok(MissionExecution::Rejected(typed_error(
            ErrorCode::ValidationFailed,
            "Invalid capacity fence request.",
        )));
    };
    let id = request.mission_id.as_str();
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|_| "cannot reserve capacity decision")?;
    let owner = match checked_owner(&tx, authority, Some(&body["expectedPrincipalId"])) {
        Ok(owner) => owner,
        Err(error) => return Ok(MissionExecution::Rejected(error)),
    };
    if let Some(error) = super::wrong_mission_owner(&tx, id)? {
        return Ok(MissionExecution::Rejected(error));
    }
    if let Some(answer) = adopted(&tx, COMMAND, &key, &digest)? {
        if let MissionExecution::Success { ref payload, .. } = answer {
            if payload["missionId"] != id
                || payload["principalId"] != owner
                || payload["attemptId"] != request.attempt_id.as_str()
                || payload["evidenceDigest"] != request.evidence_digest.as_str()
                || existing(&tx, id)?.as_ref() != Some(payload)
                || proof(&tx, id, &owner).as_ref().ok() != Some(payload)
            {
                return Err("cannot verify the recorded mission fence".into());
            }
        }
        return Ok(answer);
    }
    let decided = match proof(&tx, id, &owner) {
        Ok(result)
            if result["attemptId"] == request.attempt_id.as_str()
                && result["evidenceDigest"] == request.evidence_digest.as_str()
                && existing(&tx, id)?.is_none() =>
        {
            Ok(result)
        }
        _ => Err(typed_error(
            ErrorCode::IllegalTransition,
            "Capacity cannot be released. Inspect the mission again.",
        )),
    };
    adopt(&tx, COMMAND, &key, id, &digest, &decided, now)?;
    tx.commit()
        .map_err(|_| "capacity decision outcome unknown")?;
    Ok(match decided {
        Ok(payload) => MissionExecution::Success {
            payload,
            replayed: false,
        },
        Err(error) => MissionExecution::Rejected(error),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_observation_cannot_bypass_an_active_or_invalid_timeout_claim() {
        let before = "2026-01-01T01:00:00.000Z";
        let start = "2026-01-01T01:00:01.000Z";
        let end = "2026-01-01T01:00:31.000Z";
        let now = crate::timestamp::parse_rfc3339(end).unwrap();
        assert!(timeout_inactive(before, start, end, end, now));
        for (at, lease, exit) in [
            (start, end, before),
            (start, "bad", end),
            (start, start, end),
            (end, start, end),
        ] {
            assert!(!timeout_inactive(before, at, lease, exit, now));
        }
        assert!(!timeout_inactive(
            before,
            start,
            end,
            start,
            crate::timestamp::parse_rfc3339(start).unwrap()
        ));
    }

    #[test]
    fn guardian_receipt_requires_exact_bytes_and_regular_file() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("receipt");
        assert!(!quiescent(&path));
        for content in [
            b"".as_slice(),
            b"partial",
            crate::pty_runner::CONTAINMENT_NO_PROCESS_RECEIPT,
        ] {
            std::fs::write(&path, content).unwrap();
            assert!(!quiescent(&path));
        }
        std::fs::write(&path, crate::pty_runner::CONTAINMENT_QUIESCENT_RECEIPT).unwrap();
        assert!(quiescent(&path));
        #[cfg(unix)]
        {
            let alias = home.path().join("alias");
            std::os::unix::fs::symlink(&path, &alias).unwrap();
            assert!(!quiescent(&alias));
        }
    }
}
