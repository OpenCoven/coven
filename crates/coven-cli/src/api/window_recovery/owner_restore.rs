//! Owner-local recovery of a damaged veto window. Publication is deliberately
//! after the durable validation receipt and visibility hold. A crash in that
//! gap can only be resumed by another authenticated, freshly validated request.
//! If that request can no longer succeed because the evidence diverged, the
//! scheduler closes the window after its deadline (#2169).
use super::*;
use rusqlite::OptionalExtension;

#[cfg(test)]
mod tests;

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
    publication_id: i64,
    stage_name: String,
    retired_stages: Vec<String>,
    stage_capacity: crate::proposal_store::RecordedStageCapacity,
}

enum Decision {
    Refused(&'static str),
    /// The window's receipt has another rationale, which a retry must repeat.
    RationaleConflict {
        audit: i64,
        committed: String,
    },
    Publish(Publication),
}

/// The owner restore receipt in a window's committed history.
pub(super) enum CommittedReceipt {
    Absent,
    /// It records an owner's restore of exactly this window.
    Matching {
        row: i64,
        rationale: String,
    },
    Mismatched,
}

/// The rule for a new request, and for a rationale read back from a receipt.
fn rationale_valid(rationale: &str) -> bool {
    !rationale.trim().is_empty() && rationale.len() <= 4096
}

fn receipt_detail(window: &ProvenWindow, rationale: &str) -> String {
    json!({"evidenceReplayHash":window.evidence_hash,"envelopeSha256":window.replay_digest,"rationale":rationale}).to_string()
}

/// Check the whole receipt against the proven window and its opening. Its
/// detail must be byte for byte what `validate` writes. The caller has already
/// limited the history to at most one receipt.
pub(super) fn committed_receipt(
    conn: &rusqlite::Connection,
    id: &str,
    window: &ProvenWindow,
) -> Result<CommittedReceipt> {
    let receipt: Option<(i64, Option<String>, bool)> = conn
        .query_row(
            "SELECT r.id,CASE typeof(r.detail) WHEN 'text' THEN r.detail END,
                    coalesce(r.id>o.id AND r.approver=?2 AND r.familiar_id=o.familiar_id
                             AND r.ward_hash=o.ward_hash AND r.files_touched=o.files_touched
                             AND r.channel=o.channel,0)
             FROM ward_audit r JOIN ward_audit o ON o.proposal_id=r.proposal_id
             WHERE r.proposal_id=?1 AND o.event_type='proposal_window_opened'
               AND r.event_type='validation_verdict' AND r.decision='proposal-restore'",
            rusqlite::params![id, OWNER_LOCAL_DECISION_ACTOR],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((row, detail, bound)) = receipt else {
        return Ok(CommittedReceipt::Absent);
    };
    let rationale = detail.filter(|_| bound).and_then(|detail| {
        let parsed: Value = serde_json::from_str(&detail).ok()?;
        let rationale = parsed["rationale"].as_str()?;
        (rationale_valid(rationale) && receipt_detail(window, rationale) == detail)
            .then(|| rationale.to_owned())
    });
    Ok(match rationale {
        Some(rationale) => CommittedReceipt::Matching { row, rationale },
        None => CommittedReceipt::Mismatched,
    })
}

/// Finish only the latest sole uncertain publication when its exact bound
/// pending bytes survived. An older prepared row may have published before
/// fresh damage, so a later publication must never certify it by accident.
pub(super) fn reconcile_prepared_for_proposal(
    home: &Path,
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<()> {
    let prepared = conn
        .prepare(
            "SELECT publication_id,submission_id,restore_receipt_id,pending_name,replay_sha256,stage_name
             FROM coven_restore_publications WHERE proposal_id=?1 AND state='prepared'",
        )?
        .query_map([id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let [(publication_id, submission_id, receipt_id, pending_name, digest, stage_name)] =
        prepared.as_slice()
    else {
        return Ok(());
    };
    let latest: i64 = conn.query_row(
        "SELECT MAX(publication_id) FROM coven_restore_publications WHERE proposal_id=?1",
        [id],
        |row| row.get(0),
    )?;
    if *publication_id != latest
        || !post_marker_receipt_pairs(conn, ReplayCopy::Any, Some(id), None, true)?.contains(id)
    {
        return Ok(());
    }
    let Some(window) = proven_window(conn, id, None)? else {
        return Ok(());
    };
    let receipt_matches = match (receipt_id, committed_receipt(conn, id, &window)?) {
        (None, CommittedReceipt::Absent) => true,
        (Some(expected), CommittedReceipt::Matching { row, .. }) => row == *expected,
        _ => false,
    };
    if window.replay_digest != *digest || !receipt_matches {
        return Ok(());
    }
    let replay: Option<Vec<u8>> = conn
        .query_row(
            "SELECT envelope FROM coven_window_replay
             WHERE proposal_id=?1 AND submission_id=?2 AND typeof(envelope)='blob'",
            rusqlite::params![id, submission_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(replay) = replay else {
        return Ok(());
    };
    let BoundCopy::Usable(document) = bound_replay_document(conn, id, digest, &replay)? else {
        return Ok(());
    };
    if document.pending().file_name() != *pending_name {
        return Ok(());
    }
    let path = home.join("pending").join(pending_name);
    if !path.try_exists()? {
        return Ok(());
    }
    let _lock = store::durable_transaction(conn, || {
        let lock = crate::proposal_store::lock_for_restore(home)?;
        if !post_marker_receipt_pairs(conn, ReplayCopy::Any, Some(id), None, true)?.contains(id) {
            return Ok(None);
        }
        let Some(current) = proven_window(conn, id, None)? else {
            return Ok(None);
        };
        let receipt_matches = match (receipt_id, committed_receipt(conn, id, &current)?) {
            (None, CommittedReceipt::Absent) => true,
            (Some(expected), CommittedReceipt::Matching { row, .. }) => row == *expected,
            _ => false,
        };
        if current.replay_digest != *digest || !receipt_matches {
            return Ok(None);
        }
        let current_replay: Option<Vec<u8>> = conn
            .query_row(
                "SELECT envelope FROM coven_window_replay
                 WHERE proposal_id=?1 AND submission_id=?2 AND typeof(envelope)='blob'",
                rusqlite::params![id, submission_id],
                |row| row.get(0),
            )
            .optional()?;
        if current_replay.as_deref() != Some(replay.as_slice()) {
            return Ok(None);
        }
        if !lock.verify_and_sync_recorded_pending(home, &path, &replay)? {
            return Ok(None);
        }
        lock.retire_recorded_stages(home, std::slice::from_ref(stage_name), &replay)?;
        anyhow::ensure!(
            conn.execute(
                "UPDATE coven_restore_publications SET state='durable',
                 state_changed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE publication_id=?1 AND state='prepared' AND submission_id=?2
                   AND restore_receipt_id IS ?3 AND pending_name=?4 AND replay_sha256=?5
                   AND stage_name=?6",
                rusqlite::params![
                    publication_id,
                    submission_id,
                    receipt_id,
                    pending_name,
                    digest,
                    stage_name
                ],
            )? == 1,
            "uncertain publication changed before reconciliation"
        );
        Ok(Some(lock))
    })?;
    Ok(())
}

/// A pre-owner automatic attempt may have reached the filesystem before its
/// final row update. When its pending copy is gone again, retire that uncertain
/// identity and its verified derivative stages before the automatic publisher
/// can assign a fresh identity. A later owner receipt leaves this to the owner.
pub(super) fn retire_uncertain_automatic_for_retry(
    home: &Path,
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<()> {
    let rows = conn
        .prepare(
            "SELECT publication_id,submission_id,stage_name,pending_name,replay_sha256
             FROM coven_restore_publications WHERE proposal_id=?1
               AND restore_receipt_id IS NULL AND state IN ('prepared','retired')
             ORDER BY publication_id",
        )?
        .query_map([id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let Some((_, submission_id, _, pending_name, digest)) = rows.first() else {
        return Ok(());
    };
    if rows.iter().any(|(_, submission, _, pending, hash)| {
        submission != submission_id || pending != pending_name || hash != digest
    }) || home.join("pending").join(pending_name).try_exists()?
        || !post_marker_receipt_pairs(conn, ReplayCopy::Any, Some(id), None, true)?.contains(id)
    {
        return Ok(());
    }
    let Some(window) = proven_window(conn, id, None)? else {
        return Ok(());
    };
    if window.replay_digest != *digest
        || !matches!(
            committed_receipt(conn, id, &window)?,
            CommittedReceipt::Absent
        )
    {
        return Ok(());
    }
    let Some(proposal) = Uuid::parse_str(id).ok() else {
        return Ok(());
    };
    let Some(artifacts) = crate::ward_audit_census::observe_window_artifacts(home, conn, proposal)?
    else {
        return Ok(());
    };
    if artifacts.pending + artifacts.claims + artifacts.quarantine > 0
        || artifacts.untrusted != artifacts.restore_stages
    {
        return Ok(());
    }
    let replay: Option<Vec<u8>> = conn
        .query_row(
            "SELECT envelope FROM coven_window_replay
             WHERE proposal_id=?1 AND submission_id=?2 AND typeof(envelope)='blob'",
            rusqlite::params![id, submission_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(replay) = replay else {
        return Ok(());
    };
    let BoundCopy::Usable(document) = bound_replay_document(conn, id, digest, &replay)? else {
        return Ok(());
    };
    if document.pending().file_name() != *pending_name {
        return Ok(());
    }
    let lock = store::durable_transaction(conn, || {
        let lock = crate::proposal_store::lock_for_restore(home)?;
        let Some(observed) =
            crate::ward_audit_census::observe_window_artifacts(home, conn, proposal)?
        else {
            return Ok(None);
        };
        if observed.pending + observed.claims + observed.quarantine > 0
            || observed.untrusted != observed.restore_stages
            || !post_marker_receipt_pairs(conn, ReplayCopy::Any, Some(id), None, true)?.contains(id)
        {
            return Ok(None);
        }
        conn.execute(
            "UPDATE coven_restore_publications SET state='retired',
             state_changed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE proposal_id=?1 AND restore_receipt_id IS NULL AND state='prepared'",
            [id],
        )?;
        Ok(Some(lock))
    })?;
    if let Some(lock) = lock {
        let stages = rows
            .iter()
            .map(|(_, _, stage, _, _)| stage.clone())
            .collect::<Vec<_>>();
        lock.retire_recorded_stages(home, &stages, &replay)?;
    }
    Ok(())
}

/// A prepared intent with no surviving pending or recorded stage cannot veto
/// settlement forever. Retire only its attempt identity after rechecking the
/// complete inventory and committed binding inside the write transaction.
/// A retained replay still has to prove out for the ordinary damaged-window
/// decision; total replay loss uses the separate orphan decision.
fn exact_publication_names_absent(home: &Path, pending_name: &str) -> Result<bool> {
    let pending = home.join("pending");
    for suffix in ["", ".approve.deciding", ".reject.deciding"] {
        let path = pending.join(format!("{pending_name}{suffix}"));
        match fs::symlink_metadata(&path) {
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

pub(super) fn retire_empty_prepared_for_settlement(
    home: &Path,
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<()> {
    let prepared: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM coven_restore_publications
         WHERE proposal_id=?1 AND state='prepared')",
        [id],
        |row| row.get(0),
    )?;
    if !prepared {
        return Ok(());
    }
    store::durable_transaction(conn, || {
        let _lock = crate::proposal_store::lock_for_restore(home)?;
        let rows = conn
            .prepare(
                "SELECT publication_id,submission_id,restore_receipt_id,stage_name,pending_name,replay_sha256
                 FROM coven_restore_publications WHERE proposal_id=?1 AND state='prepared'",
            )?
            .query_map([id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let [(publication_id, submission_id, receipt_id, stage_name, pending_name, digest)] =
            rows.as_slice()
        else {
            return Ok(());
        };
        let Ok(proposal) = Uuid::parse_str(id) else {
            return Ok(());
        };
        let Some(stage_id) = stage_name
            .strip_prefix(".restore-")
            .and_then(|name| name.strip_suffix(".staged"))
            .and_then(|name| Uuid::parse_str(name).ok())
        else {
            return Ok(());
        };
        if stage_name != &format!(".restore-{stage_id}.staged")
            || !post_marker_receipt_pairs(conn, ReplayCopy::Any, Some(id), None, true)?.contains(id)
        {
            return Ok(());
        }
        let Some(window) = proven_window(conn, id, None)? else {
            return Ok(());
        };
        let receipt_matches = match (receipt_id, committed_receipt(conn, id, &window)?) {
            (None, CommittedReceipt::Absent) => true,
            (Some(expected), CommittedReceipt::Matching { row, .. }) => row == *expected,
            _ => false,
        };
        if !receipt_matches
            || window.replay_digest != *digest
            || *pending_name
                != format!(
                    "{}-{proposal}.json",
                    crate::threads_gate::familiar_weave_id(&window.familiar).0
                )
        {
            return Ok(());
        }
        // Census classifies a nonregular exact pathname as untrusted. It is
        // still publication evidence, including a dangling symlink, and must
        // not be mistaken for an absent pending or decision claim.
        if !exact_publication_names_absent(home, pending_name)? {
            return Ok(());
        }
        let bound_submission: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ward_audit
             WHERE id=?1 AND proposal_id=?2 AND event_type='proposal_submitted'
               AND decision='staged:scheduled')",
            rusqlite::params![submission_id, id],
            |row| row.get(0),
        )?;
        if !bound_submission {
            return Ok(());
        }
        let replay_exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM coven_window_replay WHERE proposal_id=?1)",
            [id],
            |row| row.get(0),
        )?;
        if replay_exists {
            let replay: Option<Vec<u8>> = conn
                .query_row(
                    "SELECT envelope FROM coven_window_replay
                     WHERE proposal_id=?1 AND submission_id=?2 AND typeof(envelope)='blob'
                       AND length(envelope) BETWEEN 1 AND ?3",
                    rusqlite::params![
                        id,
                        submission_id,
                        crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES as i64
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(replay) = replay else {
                return Ok(());
            };
            let BoundCopy::Usable(document) = bound_replay_document(conn, id, digest, &replay)?
            else {
                return Ok(());
            };
            if document.pending().file_name() != *pending_name {
                return Ok(());
            }
        }
        let Some(artifacts) =
            crate::ward_audit_census::observe_window_artifacts(home, conn, proposal)?
        else {
            return Ok(());
        };
        if artifacts.pending + artifacts.claims + artifacts.restore_stages > 0
            || (!replay_exists && artifacts.quarantine + artifacts.untrusted > 0)
        {
            return Ok(());
        }
        anyhow::ensure!(
            conn.execute(
                "UPDATE coven_restore_publications SET state='retired',
                 state_changed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE publication_id=?1 AND state='prepared' AND proposal_id=?2",
                rusqlite::params![publication_id, id],
            )? == 1,
            "empty restoration intent changed before retirement"
        );
        Ok(())
    })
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
    if !rationale_valid(&request.rationale) {
        return refused(400, "restore-rationale-required");
    }
    #[cfg(feature = "threads-test-clock")]
    {
        let arrival = home.join("test-fixtures/threads-deterministic-clock/restore-lock-arrivals");
        if arrival.exists() {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .append(true)
                .open(arrival)?
                .write_all(b"r")?;
        }
    }
    let _guard = ward_write_audit_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
    let conn = store::open_store(&store_path(home))?;
    if let Err(error) = reconcile_prepared_for_proposal(home, &conn, &id.to_string()) {
        log::warn!("restore publication reconciliation held {id}: {error}");
        return refused(503, "restore-publication-unconfirmed");
    }
    let decision = match store::durable_transaction(&conn, || validate(home, &conn, id, &request)) {
        Ok(decision) => decision,
        Err(error) if store::ward_audit_capacity_failure(&error).is_some() => {
            return ward_audit_capacity_exceeded_response(
                store::ward_audit_capacity_failure(&error).expect("typed capacity failure"),
                Some(false),
            );
        }
        Err(error)
            if publication_row_quota_failure(&error)
                || crate::proposal_store::recorded_stage_quota_failure(&error)
                || crate::proposal_store::quota_failure(&error).is_some() =>
        {
            return refused(503, "restore-publication-capacity-exceeded");
        }
        Err(error) if crate::proposal_store::recorded_stage_proof_failure(&error) => {
            return refused(409, "restore-artifacts-ambiguous");
        }
        Err(error) => return Err(error),
    };
    match decision {
        Decision::Refused(why) => refused(409, why),
        // Only the owner's own socket reaches this route, and the receipt was
        // checked in full, so the owner is shown their own words.
        Decision::RationaleConflict { audit, committed } => json_response(
            409,
            &json!({"blocked":true, "why":"restore-conflict", "writeApplied":false,
                    "auditId":audit, "committedRationale":committed}),
        ),
        Decision::Publish(item) => {
            #[cfg(feature = "threads-test-clock")]
            if !home
                .join("test-fixtures/threads-deterministic-clock/restore-after-stage-sync")
                .exists()
                && !home
                    .join("test-fixtures/threads-deterministic-clock/restore-after-durable-publication")
                    .exists()
            {
                pause_threads_final_commit_fixture(home)?;
            }
            // Keep the proposal-store lock from census through no-clobber publication.
            if let Err(error) =
                item.lock
                    .retire_recorded_stages(home, &item.retired_stages, &item.bytes)
            {
                log::warn!("restore could not retire verified old stages for {id}: {error}");
                return refused(503, "restore-publication-unconfirmed");
            }
            if let Err(error) = item.lock.publish_recorded(
                home,
                &item.path,
                &item.stage_name,
                &item.bytes,
                item.stage_capacity,
            ) {
                log::warn!("restore validated but publication not confirmed for {id}: {error}");
                return refused(503, "restore-publication-unconfirmed");
            }
            #[cfg(feature = "threads-test-clock")]
            if home
                .join("test-fixtures/threads-deterministic-clock/restore-after-durable-publication")
                .exists()
            {
                pause_threads_final_commit_fixture(home)?;
            }
            if let Err(error) = store::durable_transaction(&conn, || {
                anyhow::ensure!(
                    item.lock
                        .verify_and_sync_recorded_pending(home, &item.path, &item.bytes)?,
                    "restoration pending bytes changed before confirmation"
                );
                anyhow::ensure!(
                    post_marker_receipt_pairs(
                        &conn,
                        ReplayCopy::Any,
                        Some(&id.to_string()),
                        None,
                        true
                    )?
                    .contains(&id.to_string()),
                    "restoration history changed before confirmation"
                );
                let Some(current) = proven_window(&conn, &id.to_string(), None)? else {
                    anyhow::bail!("restoration opening changed before confirmation");
                };
                anyhow::ensure!(
                    current.replay_digest == crate::threads_gate::sha256_hex(&item.bytes),
                    "restoration replay binding changed before confirmation"
                );
                let replay: Option<Vec<u8>> = conn.query_row(
                    "SELECT envelope FROM coven_window_replay WHERE proposal_id=?1 AND typeof(envelope)='blob'",
                    [id.to_string()], |row| row.get(0),
                ).optional()?;
                anyhow::ensure!(
                    replay.as_deref() == Some(item.bytes.as_slice()),
                    "restoration replay copy changed before confirmation"
                );
                anyhow::ensure!(
                    matches!(committed_receipt(&conn, &id.to_string(), &current)?,
                    CommittedReceipt::Matching { row, .. } if row == item.audit),
                    "restoration receipt changed before confirmation"
                );
                anyhow::ensure!(
                    conn.execute(
                        "UPDATE coven_restore_publications
                         SET state='durable', state_changed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                         WHERE publication_id=?1 AND state='prepared' AND proposal_id=?2
                           AND restore_receipt_id=?3 AND stage_name=?4",
                        rusqlite::params![
                            item.publication_id,
                            id.to_string(),
                            item.audit,
                            &item.stage_name
                        ],
                    )? == 1,
                    "restoration publication state changed before confirmation"
                );
                Ok(())
            }) {
                log::warn!("restore published but confirmation not durable for {id}: {error}");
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
    if !post_marker_receipt_pairs(conn, ReplayCopy::Any, Some(&id), None, true)?.contains(&id) {
        return Ok(Refused("restore-history-invalid"));
    }
    let Some(window) = proven_window(conn, &id, None)? else {
        return Ok(Refused("restore-history-invalid"));
    };
    let lock = crate::proposal_store::lock_for_restore(home)?;
    if !matches!(
        damaged_artifacts_locked(home, conn, proposal, true),
        Ok(Some(_))
    ) {
        return Ok(Refused("restore-artifacts-ambiguous"));
    }
    if !crate::ward_audit_census::restore_history_clean(conn, home, proposal).unwrap_or(false) {
        return Ok(Refused("restore-history-invalid"));
    }
    let replay: Option<(Vec<u8>, i64)> = conn
        .query_row(
            "SELECT r.envelope,r.submission_id FROM coven_window_replay r JOIN ward_audit s ON s.id=r.submission_id
         WHERE r.proposal_id=?1 AND s.proposal_id=?1 AND s.event_type='proposal_submitted'
           AND typeof(r.envelope)='blob' AND length(r.envelope) BETWEEN 1 AND ?2",
            rusqlite::params![id, crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((bytes, submission_id)) = replay else {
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
    let audit = match committed_receipt(conn, &id, &window)? {
        CommittedReceipt::Matching { row, rationale } if rationale != request.rationale => {
            return Ok(Decision::RationaleConflict {
                audit: row,
                committed: rationale,
            });
        }
        CommittedReceipt::Matching { row, .. } if visibility_interrupted(conn, &id)? => row,
        CommittedReceipt::Matching { .. } | CommittedReceipt::Mismatched => {
            return Ok(Refused("restore-conflict"));
        }
        CommittedReceipt::Absent => {
            let now = crate::threads_clock::now(home)?
                .format(&time::format_description::well_known::Rfc3339)?;
            let detail = receipt_detail(&window, &request.rationale);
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
        }
    };
    ensure_publication_row_capacity(conn, &id)?;
    let stage_capacity = crate::proposal_store::recorded_stage_capacity(conn)?;
    let retired_stages = conn
        .prepare(
            "SELECT stage_name FROM coven_restore_publications
             WHERE proposal_id=?1 AND state IN ('prepared','retired') ORDER BY publication_id",
        )?
        .query_map([&id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    lock.check_recorded_stage_capacity_after_retirement(
        home,
        &path,
        bytes.len() as u64,
        &retired_stages,
        &bytes,
        stage_capacity,
    )?;
    conn.execute(
        "UPDATE coven_restore_publications SET state='retired',
         state_changed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE proposal_id=?1 AND state='prepared'",
        [&id],
    )?;
    let stage_name = format!(".restore-{}.staged", Uuid::new_v4());
    let pending_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("restoration pending file has no UTF-8 basename")?;
    conn.execute(
        "INSERT INTO coven_restore_publications
         (proposal_id,submission_id,restore_receipt_id,stage_name,pending_name,replay_sha256,state)
         VALUES (?1,?2,?3,?4,?5,?6,'prepared')",
        rusqlite::params![
            id,
            submission_id,
            audit,
            stage_name,
            pending_name,
            window.replay_digest
        ],
    )?;
    let publication_id = conn.last_insert_rowid();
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
        publication_id,
        stage_name,
        retired_stages,
        stage_capacity,
    }))
}
