//! Owner-local recovery of a damaged veto window. Publication is deliberately
//! after the durable validation receipt and visibility hold. A crash in that
//! gap can only be resumed by another authenticated, freshly validated request.
use super::*;
use rusqlite::OptionalExtension;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    rationale: String,
}

struct Publication {
    lock: crate::proposal_store::ProposalStoreLock,
    path: PathBuf,
    bytes: Vec<u8>,
    audit: i64,
}

enum Decision {
    Refused(&'static str),
    Publish(Publication),
}

fn refused(status: u16, why: &str) -> Result<ApiResponse> {
    json_response(
        status,
        &json!({"blocked":true, "why":why, "writeApplied":false}),
    )
}

pub(in crate::api) fn restore(
    home: &Path,
    raw_id: &str,
    body: Option<&str>,
    _owner: &crate::daemon::OwnerIpcConnection,
) -> Result<ApiResponse> {
    let (Ok(id), Some(Ok(request))) = (
        Uuid::parse_str(raw_id),
        body.map(serde_json::from_str::<Request>),
    ) else {
        return refused(400, "invalid-restore-request");
    };
    if request.rationale.trim().is_empty() || request.rationale.len() > 4096 {
        return refused(400, "restore-rationale-required");
    }
    let _guard = ward_write_audit_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
    let conn = store::open_store(&store_path(home))?;
    let decision = match store::durable_transaction(&conn, || validate(home, &conn, id, &request)) {
        Ok(decision) => decision,
        Err(error) if store::ward_audit_capacity_failure(&error).is_some() => {
            return ward_audit_capacity_exceeded_response(
                store::ward_audit_capacity_failure(&error).expect("typed capacity failure"),
                Some(false),
            );
        }
        Err(error) => return Err(error),
    };
    match decision {
        Decision::Refused(why) => refused(409, why),
        Decision::Publish(item) => {
            #[cfg(feature = "threads-test-clock")]
            pause_threads_final_commit_fixture(home)?;
            // Keep the proposal-store lock from census through no-clobber publication.
            if let Err(error) = item.lock.publish(home, &item.path, &item.bytes) {
                log::warn!("restore validated but publication not confirmed for {id}: {error}");
                return refused(503, "restore-publication-unconfirmed");
            }
            json_response(
                200,
                &json!({"proposalId":id,"auditId":item.audit,"restored":true,"writeApplied":false}),
            )
        }
    }
}

fn validate(
    home: &Path,
    conn: &rusqlite::Connection,
    proposal: Uuid,
    request: &Request,
) -> Result<Decision> {
    use Decision::Refused;
    let id = proposal.to_string();
    let prior:Option<i64>=conn.query_row(
        "SELECT id FROM ward_audit WHERE proposal_id=?1 AND event_type='validation_verdict' AND decision='proposal-restore'",
        [&id],|row|row.get(0)).optional()?;
    let mode = prior.map_or(ReplayCopy::Any, ReplayCopy::RestoreRetry);
    if !post_marker_receipt_pairs(conn, mode, Some(&id), None)?.contains(&id) {
        return Ok(Refused("restore-history-invalid"));
    }
    let Some(window) = proven_window(conn, &id, None)? else {
        return Ok(Refused("restore-history-invalid"));
    };
    let lock = crate::proposal_store::lock_for_restore(home)?;
    if !matches!(damaged_artifacts_locked(home, proposal), Ok(Some(_))) {
        return Ok(Refused("restore-artifacts-ambiguous"));
    }
    if !crate::ward_audit_census::restore_history_clean(conn, home, proposal).unwrap_or(false) {
        return Ok(Refused("restore-history-invalid"));
    }
    let bytes: Option<Vec<u8>> = conn
        .query_row(
            "SELECT r.envelope FROM coven_window_replay r JOIN ward_audit s ON s.id=r.submission_id
         WHERE r.proposal_id=?1 AND s.proposal_id=?1 AND s.event_type='proposal_submitted'
           AND typeof(r.envelope)='blob' AND length(r.envelope) BETWEEN 1 AND ?2",
            rusqlite::params![id, crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES as i64],
            |row| row.get(0),
        )
        .optional()?;
    let Some(bytes) = bytes else {
        return Ok(Refused("restore-evidence-missing"));
    };
    let BoundCopy::Usable(document) =
        bound_replay_document(conn, &id, &window.replay_digest, &bytes)?
    else {
        return Ok(Refused("restore-evidence-invalid"));
    };
    let Some(scheduled) = document.scheduled() else {
        return Ok(Refused("restore-evidence-invalid"));
    };
    if !matches!(
        validate_proposal_submission_document(home, conn, &document),
        Ok(ScheduledSubmissionValidation::Verified)
    ) {
        return Ok(Refused("restore-evidence-invalid"));
    }
    match replay_matches(home, conn, &document, scheduled) {
        Ok(Some(true)) => {}
        Ok(Some(false)) => return Ok(Refused("restore-evidence-diverged")),
        _ => return Ok(Refused("restore-evidence-unavailable")),
    }
    let path = home.join("pending").join(document.pending().file_name());
    if path.try_exists()? {
        return Ok(Refused("restore-artifacts-ambiguous"));
    }
    let detail=json!({"evidenceReplayHash":window.evidence_hash,"envelopeSha256":window.replay_digest,"rationale":request.rationale}).to_string();
    let audit = if let Some(row) = prior {
        let matches:bool=conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ward_audit r JOIN ward_audit o ON o.proposal_id=r.proposal_id
             WHERE r.id=?1 AND o.event_type='proposal_window_opened' AND r.id>o.id
               AND r.detail=?2 AND r.approver=?3 AND r.familiar_id=o.familiar_id
               AND r.ward_hash=o.ward_hash AND r.files_touched=o.files_touched AND r.channel=o.channel)",
            rusqlite::params![row,detail,OWNER_LOCAL_DECISION_ACTOR],|r|r.get(0))?;
        if !matches || !visibility_interrupted(conn, &id)? {
            return Ok(Refused("restore-conflict"));
        }
        row
    } else {
        let now = crate::threads_clock::now(home)?
            .format(&time::format_description::well_known::Rfc3339)?;
        anyhow::ensure!(
            conn.execute(
                "UPDATE coven_window_replay SET visibility_interrupted=1 WHERE proposal_id=?1",
                [&id]
            )? == 1
        );
        // Compute the trigger's exact row charge from the same prospective values.
        // The trigger remains the final admission authority inside this transaction.
        let charge = store::ward_audit_row_charge_sql("candidate");
        let required: i64 = conn.query_row(
            &format!(
                "SELECT {charge} FROM (
                SELECT 'validation_verdict' AS event_type, proposal_id, familiar_id,
                       NULL AS ward_version, ward_hash, NULL AS tier,
                       'proposal-restore' AS decision, ?2 AS approver, NULL AS diff_hash,
                       ?3 AS detail, files_touched, channel, NULL AS thread_id,
                       ?4 AS submitted_at, ?4 AS decided_at,
                       strftime('%Y-%m-%dT%H:%M:%fZ','now') AS recorded_at
                FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'
             ) AS candidate"
            ),
            rusqlite::params![id, OWNER_LOCAL_DECISION_ACTOR, detail, now],
            |row| row.get(0),
        )?;
        let inserted = conn.execute(
            "INSERT INTO ward_audit (event_type,proposal_id,familiar_id,ward_hash,decision,approver,detail,files_touched,channel,submitted_at,decided_at)
             SELECT 'validation_verdict',proposal_id,familiar_id,ward_hash,'proposal-restore',?2,?3,files_touched,channel,?4,?4
             FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",
            rusqlite::params![id, OWNER_LOCAL_DECISION_ACTOR, detail, now],
        );
        let inserted = match inserted {
            Err(rusqlite::Error::SqliteFailure(failure, Some(message)))
                if failure.code == rusqlite::ErrorCode::ConstraintViolation
                    && message == "ward audit capacity exceeded" =>
            {
                let (limit, used): (i64, i64) = conn.query_row(
                    "SELECT limit_bytes, used_bytes FROM coven_ward_audit_capacity WHERE singleton=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                return Err(store::WardAuditCapacityExceeded {
                    resource: store::WardAuditCapacityResource::Ledger,
                    limit_bytes: u64::try_from(limit)?,
                    used_bytes: u64::try_from(used)?,
                    required_bytes: u64::try_from(required)?,
                }
                .into());
            }
            result => result?,
        };
        anyhow::ensure!(inserted == 1);
        conn.last_insert_rowid()
    };
    #[cfg(feature = "threads-test-clock")]
    if home
        .join("test-fixtures/threads-deterministic-clock/restore-before-commit")
        .exists()
    {
        pause_threads_final_commit_fixture(home)?;
    }
    Ok(Decision::Publish(Publication {
        lock,
        path,
        bytes,
        audit,
    }))
}
