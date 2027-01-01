//! Restore the exact staged envelope for owner review. A lost file leaves an
//! unmeasurable gap in veto visibility. Persist that fact before republishing
//! anything the scheduler could see, including across a crash at publication.
use super::*;

mod owner_restore;
pub(super) use owner_restore::restore;

#[derive(Debug)]
struct PublicationRowQuotaExceeded;

impl std::fmt::Display for PublicationRowQuotaExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("restoration publication row quota exceeded")
    }
}

impl std::error::Error for PublicationRowQuotaExceeded {}

fn publication_row_quota_failure(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<PublicationRowQuotaExceeded>())
}

fn ensure_publication_row_capacity(conn: &rusqlite::Connection, id: &str) -> Result<()> {
    let (for_window, total, per_window_limit, store_limit): (i64, i64, i64, i64) = conn.query_row(
        "SELECT (SELECT COUNT(*) FROM coven_restore_publications WHERE proposal_id=?1),
                (SELECT COUNT(*) FROM coven_restore_publications),
                per_window_limit,store_limit
         FROM coven_restore_publication_capacity WHERE singleton=1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    if for_window >= per_window_limit || total >= store_limit {
        return Err(PublicationRowQuotaExceeded.into());
    }
    Ok(())
}

pub(super) fn visibility_interrupted(conn: &rusqlite::Connection, id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM coven_window_replay WHERE proposal_id=?1 AND visibility_interrupted=1)",
        [id], |row| row.get(0),
    )?)
}

pub(super) fn publication_unconfirmed(conn: &rusqlite::Connection, id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM coven_restore_publications
         WHERE proposal_id=?1 AND state='prepared')",
        [id],
        |row| row.get(0),
    )?)
}

// Caller holds the same write/audit lock as claim acquisition and settlement.
pub(super) fn restore_for_review(
    home: &Path,
    conn: &rusqlite::Connection,
    requested: Option<&str>,
) -> Result<()> {
    use rusqlite::OptionalExtension;
    let mut uncertain = conn
        .prepare(
            "SELECT DISTINCT proposal_id FROM coven_restore_publications
             WHERE state='prepared' AND (?1 IS NULL OR proposal_id=?1)",
        )?
        .query_map([requested], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    // Retired rows need another cleanup pass only while their recorded stage
    // survives. Do not scan every historical row on each scheduler tick.
    if let Ok(entries) = fs::read_dir(home.join("pending")) {
        for entry in entries {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !name.starts_with(".restore-") {
                continue;
            }
            let id: Option<String> = conn
                .query_row(
                    "SELECT proposal_id FROM coven_restore_publications
                 WHERE stage_name=?1 AND state='retired'",
                    [&name],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = id.filter(|id| requested.is_none_or(|requested| requested == id)) {
                uncertain.insert(id);
            }
        }
    }
    for id in uncertain {
        if let Err(error) = owner_restore::reconcile_prepared_for_proposal(home, conn, &id) {
            log::warn!("restore publication reconciliation held {id}: {error}");
        }
        if let Err(error) = owner_restore::retire_uncertain_automatic_for_retry(home, conn, &id) {
            log::warn!("automatic publication retirement held {id}: {error}");
        }
        if let Err(error) = owner_restore::retire_empty_prepared_for_settlement(home, conn, &id) {
            log::warn!("empty publication retirement held {id}: {error}");
        }
    }
    for id in missing_windows(home, conn, requested)? {
        if let Err(error) = restore_one(home, conn, &id) {
            // A full file store can delay republication. Keep other proposals
            // visible in the list and preserve the receipt for the next read.
            if requested.is_none()
                && (crate::proposal_store::quota_failure(&error).is_some()
                    || crate::proposal_store::recorded_stage_quota_failure(&error)
                    || publication_row_quota_failure(&error)
                    || crate::ward_audit_census::artifact_inventory_limit_failure(&error))
            {
                continue;
            }
            return Err(error);
        }
    }
    Ok(())
}

pub(super) fn missing_windows(
    home: &Path,
    conn: &rusqlite::Connection,
    requested: Option<&str>,
) -> Result<BTreeSet<String>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT r.proposal_id FROM coven_window_replay r
         WHERE (?1 IS NULL OR r.proposal_id=?1)
           AND EXISTS (SELECT 1 FROM ward_audit WHERE proposal_id=r.proposal_id AND event_type='proposal_window_opened')
           AND NOT EXISTS (SELECT 1 FROM ward_audit WHERE proposal_id=r.proposal_id AND
               (event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed','apply_audit','{}') OR decision='proposal-apply-intent'))
           AND NOT EXISTS (SELECT 1 FROM coven_ward_audit_reservations WHERE token IN
               ('proposal:'||r.proposal_id||':approve','proposal:'||r.proposal_id||':reject','proposal:'||r.proposal_id||':expiry'))
           AND NOT EXISTS (SELECT 1 FROM coven_restore_publications p
                           WHERE p.proposal_id=r.proposal_id AND p.state='prepared')",
        coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag()
    ))?;
    let ids = stmt
        .query_map([requested], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let pending_dir = home.join("pending");
    let mut missing: BTreeSet<String> = ids.into_iter().collect();
    // A claim or quarantine entry is evidence of a different recovery path.
    // An unidentifiable name cannot safely be attributed to another proposal.
    for dir in [&pending_dir, &pending_dir.join("quarantine")] {
        if missing.is_empty() {
            break;
        }
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let Ok(name) = entry?.file_name().into_string() else {
                return Ok(BTreeSet::new());
            };
            if name.starts_with("non-utf8.") {
                return Ok(BTreeSet::new());
            }
            missing.retain(|id| !name.contains(id));
        }
    }
    let Some(observed) = crate::proposal_store::with_store_lock(home, || {
        crate::ward_audit_census::observe_all_window_artifacts(home, conn)
    })?
    else {
        return Ok(BTreeSet::new());
    };
    missing.retain(|id| {
        Uuid::parse_str(id)
            .ok()
            .and_then(|id| observed.get(&id))
            .is_none_or(|artifacts| artifacts.restore_stages == 0)
    });
    Ok(missing)
}

// Candidate discovery only. Settlement must also check filesystem evidence,
// validate both typed receipts and repeat the checks in its write transaction.
fn audit_only_candidates(home: &Path, conn: &rusqlite::Connection) -> Result<BTreeSet<String>> {
    let mut candidates = post_marker_receipt_pairs(conn, ReplayCopy::Absent, None, None, false)?;
    crate::ward_audit_census::exclude_observed_artifacts(home, conn, &mut candidates)?;
    Ok(candidates)
}

#[derive(Clone, Copy)]
enum ReplayCopy {
    /// The window has no retained replay copy.
    Absent,
    /// The window may or may not have one. Its history may also hold one owner
    /// restore receipt, which commits before the file is published, so an
    /// interrupted restore leaves it behind (#2169). The caller must check that
    /// receipt with `owner_restore::committed_receipt`.
    Any,
}

/// Proposals whose committed history is exactly one post-marker scheduled
/// submission and one matching opening, and nothing else: no terminal of any
/// kind (an untyped legacy one included), no apply intent and no reservation.
/// `ReplayCopy::Any` also allows a single owner restore receipt.
/// A missing intent proves that no write started only after the durability
/// marker (#1899 work item 2).
///
/// `only` restricts the query to one proposal. `due_by` (RFC 3339) drops
/// windows whose opening records a deadline after it. That is a cheap
/// prefilter: an opening whose deadline cannot be read stays a candidate, and
/// settlement checks the deadline it derives from the receipt.
fn post_marker_receipt_pairs(
    conn: &rusqlite::Connection,
    replay: ReplayCopy,
    only: Option<&str>,
    due_by: Option<&str>,
    owner_retry: bool,
) -> Result<BTreeSet<String>> {
    let (replay, restores) = match replay {
        ReplayCopy::Absent => (
            "AND NOT EXISTS (SELECT 1 FROM coven_window_replay WHERE proposal_id=o.proposal_id)",
            1,
        ),
        ReplayCopy::Any => ("", 1),
    };
    let mut statement = conn.prepare(&format!(
        "SELECT o.proposal_id
         FROM ward_audit o
         JOIN ward_audit s ON s.proposal_id=o.proposal_id
         JOIN store_meta m ON m.key='threads_window_durability_v1'
         WHERE o.event_type='proposal_window_opened' AND o.decision='window-opened'
           AND s.event_type='proposal_submitted' AND s.decision='staged:scheduled'
           AND m.value=CAST(CAST(m.value AS INTEGER) AS TEXT)
           AND CAST(m.value AS INTEGER)>=0
           AND s.id>CAST(m.value AS INTEGER) AND o.id>s.id
           AND o.familiar_id=s.familiar_id AND o.ward_hash=s.ward_hash
           AND o.channel=s.channel AND o.files_touched=s.files_touched
           AND o.submitted_at=s.submitted_at AND s.decided_at=s.submitted_at
           AND julianday(o.decided_at)>=julianday(s.submitted_at)
           AND o.approver IS NULL AND s.approver IS NULL
           AND o.thread_id IS NULL AND s.thread_id IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM ward_audit x WHERE x.proposal_id=o.proposal_id
                           AND x.id NOT IN (o.id,s.id)
                           AND NOT (x.event_type IS 'validation_verdict'
                                    AND x.decision IS 'proposal-restore'))
           AND (SELECT COUNT(*) FROM ward_audit x WHERE x.proposal_id=o.proposal_id
                AND x.event_type='validation_verdict' AND x.decision='proposal-restore')<=?3
           {replay}
           AND NOT EXISTS (SELECT 1 FROM coven_ward_audit_reservations
                           WHERE instr(token,o.proposal_id)>0)
           AND (?4 OR NOT EXISTS (SELECT 1 FROM coven_restore_publications p
                                  WHERE p.proposal_id=o.proposal_id AND p.state='prepared'))
           AND (?1 IS NULL OR o.proposal_id=?1)
           AND (?2 IS NULL OR CASE WHEN json_valid(o.detail)
                THEN coalesce(julianday(json_extract(o.detail,'$.deadline'))<=julianday(?2),1)
                ELSE 1 END)",
    ))?;
    let ids = statement.query_map(
        rusqlite::params![only, due_by, restores, owner_retry],
        |row| row.get(0),
    )?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

// Caller owns the write/audit lock. Recheck the inventory and both committed
// receipts under the same durable write transaction as the typed close.
pub(super) fn settle_due_orphans(home: &Path, conn: &rusqlite::Connection) -> Result<usize> {
    if audit_only_candidates(home, conn)?.is_empty() {
        return Ok(0);
    }
    crate::store::durable_transaction(conn, || {
        let now = crate::threads_clock::now(home)?;
        let mut completed = 0;
        for id in audit_only_candidates(home, conn)? {
            if settle_one_orphan(conn, &id, now)? {
                completed += 1;
            }
        }
        Ok(completed)
    })
}

struct OrphanReceipts {
    submission: String,
    opening: String,
    staged: String,
    familiar: String,
    hash: Vec<u8>,
    targets: String,
    channel: String,
    tier: String,
}

/// A window whose two committed receipts were checked against each other and
/// whose deadline is derived from the submission. Automatic closes additionally
/// require that deadline to have passed. Owner review can precede it.
struct ProvenWindow {
    familiar: String,
    hash: Vec<u8>,
    targets: Vec<String>,
    approval_path_label: String,
    channel: coven_threads_core::Channel,
    /// The submission receipt's `windowReplayV1` digest of the staged bytes.
    replay_digest: String,
    evidence_hash: String,
}

fn settle_one_orphan(
    conn: &rusqlite::Connection,
    id: &str,
    now: time::OffsetDateTime,
) -> Result<bool> {
    let Some(window) = proven_window(conn, id, Some(now))? else {
        return Ok(false);
    };
    if matches!(
        owner_restore::committed_receipt(conn, id, &window)?,
        owner_restore::CommittedReceipt::Mismatched
    ) {
        return Ok(false);
    }
    append_recovery_close(
        conn,
        id,
        &window,
        coven_threads_core::WindowCloseReason::RevalidationFailed,
        now,
    )?;
    Ok(true)
}

fn append_recovery_close(
    conn: &rusqlite::Connection,
    id: &str,
    window: &ProvenWindow,
    reason: coven_threads_core::WindowCloseReason,
    now: time::OffsetDateTime,
) -> Result<()> {
    let close = coven_threads_core::ProposalWindowCloseAuditDetail {
        reason,
        replay_hash_matched: Some(false),
        rationale: None,
    };
    append_proposal_decision_audit(
        conn,
        ProposalDecisionAudit {
            event_type: coven_threads_core::AuditEventType::ProposalRejected,
            proposal_id: id,
            familiar_id: &window.familiar,
            weave_hash: &window.hash,
            approver: None,
            files_touched: &window.targets,
            decision: close.reason.tag(),
            approval_rationale: None,
            approval_path_label: &window.approval_path_label,
            window_close: Some(&close),
            channel: window.channel,
        },
        now,
    )
}

// Recheck both committed receipts against each other, against the opening
// the classification implies, and against the original deadline.
fn proven_window(
    conn: &rusqlite::Connection,
    id: &str,
    due_at: Option<time::OffsetDateTime>,
) -> Result<Option<ProvenWindow>> {
    let OrphanReceipts { submission, opening, staged, familiar, hash, targets, channel, tier } = conn.query_row(
        "SELECT s.detail,o.detail,s.submitted_at,s.familiar_id,s.ward_hash,s.files_touched,s.channel,s.tier
         FROM ward_audit s JOIN ward_audit o ON o.proposal_id=s.proposal_id
         WHERE s.proposal_id=?1 AND s.event_type='proposal_submitted' AND o.event_type='proposal_window_opened'",
        [id], |row| Ok(OrphanReceipts {
            submission: row.get(0)?,
            opening: row.get(1)?,
            staged: row.get(2)?,
            familiar: row.get(3)?,
            hash: row.get(4)?,
            targets: row.get(5)?,
            channel: row.get(6)?,
            tier: row.get(7)?,
        }),
    )?;
    let (Ok(receipt), Ok(actual), Ok(targets), Ok(staged)) = (
        serde_json::from_str::<Value>(&submission),
        serde_json::from_str::<Value>(&opening),
        serde_json::from_str::<Vec<String>>(&targets),
        time::OffsetDateTime::parse(&staged, &time::format_description::well_known::Rfc3339),
    ) else {
        return Ok(None);
    };
    let Ok(classification) = serde_json::from_value::<coven_threads_core::ProposalClassification>(
        receipt["classification"].clone(),
    ) else {
        return Ok(None);
    };
    let Some(window) = classification.approval_path.veto_window() else {
        return Ok(None);
    };
    let (Ok(deadline), Ok(earliest)) = (window.deadline(staged), window.earliest_close(staged))
    else {
        return Ok(None);
    };
    let expected = committed_opening_detail(&classification, deadline, earliest);
    if due_at.is_some_and(|now| now < deadline)
        || actual != serde_json::to_value(&expected)?
        || receipt["veto_deadline"] != serde_json::to_value(deadline)?
        || receipt["earliest_close"] != serde_json::to_value(earliest)?
        || classification.proposal_id.0.to_string() != id
        || classification.familiar_id != crate::threads_gate::familiar_weave_id(&familiar)
        || hash.len() != 32
        || !(1..=3).contains(&classification.path_tier_floor)
        || tier != classification.path_tier_floor.to_string()
        || channel != format!("{:?}", classification.channel).to_lowercase()
        || targets.is_empty()
        || !targets
            .iter()
            .map(String::as_str)
            .eq(classification.affected_surfaces.iter().map(|s| s.as_str()))
        || !receipt["windowReplayV1"]
            .as_str()
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Ok(None);
    }
    let replay_digest = receipt["windowReplayV1"]
        .as_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    Ok(Some(ProvenWindow {
        familiar,
        hash,
        targets,
        approval_path_label: expected.approval_path_label,
        channel: classification.channel,
        replay_digest,
        evidence_hash: expected.evidence_replay_hash_hex,
    }))
}

/// Settle quarantined and untrusted windows after their deadline (#1899,
/// memo §7). Only a post-marker window qualifies whose sole retained
/// artifacts are quarantined pending items or untrusted names. Any claim name,
/// live or quarantined, holds it: an unreadable or applying claim cannot show
/// that no write started. The close never moves or deletes a quarantined or
/// untrusted file; they stay for investigation. One matching owner restore
/// receipt does not change the outcome; any other holds the window (#2169).
/// Caller owns the write/audit lock.
///
/// The bound replay copy and each quarantined pending item are tried as
/// evidence. Untrusted names never are, so a window that kept only those
/// settles on the bound copy alone (#2169).
///
/// | Bound evidence | Quarantined pending item | Only untrusted names |
/// |---|---|---|
/// | none re-derives to the receipt's digest | `revalidation_failed` | `revalidation_failed` |
/// | re-derives, replay still matches | held, for the owner restore path (#1900) | held, for the owner restore path (#1900) |
/// | re-derives, replay diverged | `evidence_diverged` | `evidence_diverged` |
/// | re-derives, replay undetermined | held, retried | held, retried |
/// | re-derives, authority no longer proves out | held | held |
///
/// It never fails the scheduler pass. A window that cannot be decided, for
/// any reason including an error, is held and logged, and the other windows
/// and the rest of the pass go on.
pub(super) fn settle_due_quarantined(home: &Path, conn: &rusqlite::Connection) -> usize {
    let log = |what: &str, error: &anyhow::Error| {
        crate::daemon::append_daemon_recovery_log(
            home,
            &format!("threads recovery: {what} held: {error:#}"),
        );
    };
    let candidates = match crate::threads_clock::now(home)
        .and_then(|now| Ok((now, quarantined_candidates(home, conn, now)?)))
    {
        Ok(found) => found,
        Err(error) => {
            log("quarantined windows", &error);
            return 0;
        }
    };
    let (now, candidates) = candidates;
    let mut completed = 0;
    for id in candidates {
        match settle_one_quarantined(home, conn, &id, now) {
            Ok(true) => completed += 1,
            Ok(false) => {}
            Err(error) => log(&format!("quarantined window {id}"), &error),
        }
    }
    completed
}

// Candidate discovery only: one inventory for the pass, of due windows.
// Settlement repeats every check for each window.
fn quarantined_candidates(
    home: &Path,
    conn: &rusqlite::Connection,
    now: time::OffsetDateTime,
) -> Result<BTreeSet<String>> {
    let due_by = now.format(&time::format_description::well_known::Rfc3339)?;
    let mut candidates =
        post_marker_receipt_pairs(conn, ReplayCopy::Any, None, Some(&due_by), false)?;
    if candidates.is_empty() {
        return Ok(candidates);
    }
    let Some(observed) = crate::proposal_store::with_store_lock(home, || {
        crate::ward_audit_census::observe_all_window_artifacts(home, conn)
    })?
    else {
        return Ok(BTreeSet::new());
    };
    candidates.retain(|id| {
        Uuid::parse_str(id)
            .ok()
            .and_then(|id| observed.get(&id))
            .is_some_and(|a| {
                a.pending + a.claims + a.restore_stages == 0 && a.quarantine + a.untrusted > 0
            })
    });
    Ok(candidates)
}

/// What remains of a proposal on disk when only damaged state is left.
struct DamagedArtifacts {
    /// Each quarantined pending item small enough to be the staged envelope.
    /// Untrusted names are never read.
    copies: Vec<PathBuf>,
}

/// Observed under the proposal store lock. `None` holds the window: an
/// unattributed name anywhere, a pending item, a claim name (live, untrusted
/// or quarantined), or no quarantined or untrusted entry at all.
fn damaged_artifacts(
    home: &Path,
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<Option<DamagedArtifacts>> {
    let Ok(proposal) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    crate::proposal_store::with_store_lock(home, || {
        damaged_artifacts_locked(home, conn, proposal, false)
    })
}

fn damaged_artifacts_locked(
    home: &Path,
    conn: &rusqlite::Connection,
    proposal: Uuid,
    owner_retry: bool,
) -> Result<Option<DamagedArtifacts>> {
    let Some(artifacts) = crate::ward_audit_census::observe_window_artifacts(home, conn, proposal)?
    else {
        return Ok(None);
    };
    if artifacts.pending + artifacts.claims > 0
        || (!owner_retry && artifacts.restore_stages > 0)
        || artifacts.quarantine + artifacts.untrusted == 0
    {
        return Ok(None);
    }
    let pending = home.join("pending");
    let mut copies = Vec::new();
    for (directory, quarantine) in [(pending.clone(), false), (pending.join("quarantine"), true)] {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                return Ok(None);
            };
            let Some((owner, suffix)) = crate::ward_audit_census::artifact_id(&name) else {
                continue;
            };
            if owner != proposal {
                continue;
            }
            if suffix.contains(".deciding") {
                return Ok(None);
            }
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if quarantine
                && metadata.is_file()
                && metadata.len() <= crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES
            {
                copies.push(path);
            }
        }
    }
    Ok(Some(DamagedArtifacts { copies }))
}

// Decide outside the write transaction, which a held window never opens.
// Only a close decides again under the transaction before it appends.
fn settle_one_quarantined(
    home: &Path,
    conn: &rusqlite::Connection,
    id: &str,
    now: time::OffsetDateTime,
) -> Result<bool> {
    let Some(reason) = quarantine_close(home, conn, id, now)? else {
        return Ok(false);
    };
    #[cfg(feature = "threads-test-clock")]
    if home
        .join("test-fixtures/threads-deterministic-clock/recovery-before-terminal-transaction")
        .exists()
    {
        pause_threads_final_commit_fixture(home)?;
    }
    crate::store::durable_transaction(conn, || {
        let Some(window) = proven_window(conn, id, Some(now))? else {
            return Ok(false);
        };
        if quarantine_close(home, conn, id, now)?.as_ref() != Some(&reason) {
            return Ok(false);
        }
        // Appending a terminal also releases the bound replay copy. The
        // quarantined and untrusted files stay.
        append_recovery_close(conn, id, &window, reason.clone(), now)?;
        Ok(true)
    })
}

/// The close option A allows for a damaged window now, if any.
fn quarantine_close(
    home: &Path,
    conn: &rusqlite::Connection,
    id: &str,
    now: time::OffsetDateTime,
) -> Result<Option<coven_threads_core::WindowCloseReason>> {
    let due_by = now.format(&time::format_description::well_known::Rfc3339)?;
    if !post_marker_receipt_pairs(conn, ReplayCopy::Any, Some(id), Some(&due_by), false)?
        .contains(id)
    {
        return Ok(None);
    }
    let Some(window) = proven_window(conn, id, Some(now))? else {
        return Ok(None);
    };
    // A restore interrupted before publication, or damaged again after it, left
    // its receipt. That receipt records a review, not a write, so the window
    // keeps the same exits. One that does not match this window holds it.
    if matches!(
        owner_restore::committed_receipt(conn, id, &window)?,
        owner_restore::CommittedReceipt::Mismatched
    ) {
        return Ok(None);
    }
    let Some(damaged) = damaged_artifacts(home, conn, id)? else {
        return Ok(None);
    };
    use rusqlite::OptionalExtension;
    let retained: Option<Vec<u8>> = conn
        .query_row(
            "SELECT r.envelope FROM coven_window_replay r JOIN ward_audit a ON a.id=r.submission_id
             WHERE r.proposal_id=?1 AND a.proposal_id=?1 AND a.event_type='proposal_submitted'
               AND typeof(r.envelope)='blob'",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    // A readable replay blob that disagrees with its committed digest is an
    // integrity incident. Keep the bytes even if a damaged file also exists.
    if retained
        .as_ref()
        .is_some_and(|body| crate::threads_gate::sha256_hex(body) != window.replay_digest)
    {
        return Ok(None);
    }
    // The bound copy first, then each quarantined item, read one at a time.
    // A quarantined item proves out only while the bound record exists, so
    // without it an intact item is unprovable and holds.
    let mut evidence = None;
    let mut bodies = retained.into_iter().map(Ok).chain(
        damaged
            .copies
            .iter()
            .map(|path| fs::read(path).map_err(anyhow::Error::from)),
    );
    for body in bodies.by_ref() {
        // An unreadable quarantined item is not proof of absence.
        let Ok(body) = body else {
            return Ok(None);
        };
        match bound_replay_document(conn, id, &window.replay_digest, &body)? {
            BoundCopy::Usable(document) => {
                evidence = Some(document);
                break;
            }
            BoundCopy::NotEvidence => {}
            // The bytes are the staged body, but its authority no longer
            // proves out against the receipts. That is not a proven absence.
            BoundCopy::Unprovable => return Ok(None),
        }
    }
    Ok(match evidence {
        None => Some(coven_threads_core::WindowCloseReason::RevalidationFailed),
        Some(document) => match deadline_replay_matches(home, conn, &document, now)? {
            Some(false) => Some(coven_threads_core::WindowCloseReason::EvidenceDiverged),
            Some(true) | None => None,
        },
    })
}

enum BoundCopy {
    /// The staged body the receipt binds, with its authority proven.
    Usable(Box<ProposalEnvelopeDocument>),
    /// Bytes that are not the bound staged body.
    NotEvidence,
    /// The bound body, but its authority no longer proves out.
    Unprovable,
}

/// Whether `body` is the exact staged envelope the submission receipt binds.
fn bound_replay_document(
    conn: &rusqlite::Connection,
    id: &str,
    digest: &str,
    body: &[u8],
) -> Result<BoundCopy> {
    if body.is_empty()
        || body.len() as u64 > crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES
        || crate::threads_gate::sha256_hex(body) != digest
        || validate_proposal_envelope_preflight(body).is_err()
    {
        return Ok(BoundCopy::NotEvidence);
    }
    let Ok(doc) = ProposalEnvelopeDocument::parse_preflighted(body) else {
        return Ok(BoundCopy::NotEvidence);
    };
    let Some(scheduled) = doc.scheduled() else {
        return Ok(BoundCopy::NotEvidence);
    };
    if doc.pending().id.to_string() != id
        || doc.decision_state.is_some()
        || doc.decision_request.is_some()
        || doc.review_kind.is_some()
        || scheduled.veto_deadline().is_none()
    {
        return Ok(BoundCopy::NotEvidence);
    }
    match original_submission_detail(conn, doc.pending()) {
        Ok(_) => (),
        Err(error) if invalid_scheduled_submission_authority(&error) => {
            return Ok(BoundCopy::Unprovable)
        }
        Err(error) => return Err(error),
    }
    let (familiar, weave) = match scheduled_submission_authority(
        conn,
        scheduled,
        doc.identity_evidence,
        doc.auto_regression_evidence,
    ) {
        Ok(pair) => pair,
        Err(e) if invalid_scheduled_submission_authority(&e) => return Ok(BoundCopy::Unprovable),
        Err(e) => return Err(e),
    };
    match original_opened_window_proof(conn, scheduled, familiar, weave) {
        Ok(_) => (),
        Err(e) if invalid_scheduled_submission_authority(&e) => return Ok(BoundCopy::Unprovable),
        Err(e) => return Err(e),
    }
    Ok(BoundCopy::Usable(Box::new(doc)))
}

fn restore_one(home: &Path, conn: &rusqlite::Connection, id: &str) -> Result<()> {
    use rusqlite::OptionalExtension;
    let row: Option<(Vec<u8>, String, i64)> = conn.query_row(
        "SELECT r.envelope,a.detail,r.submission_id FROM coven_window_replay r JOIN ward_audit a ON a.id=r.submission_id
         WHERE r.proposal_id=?1 AND a.proposal_id=?1 AND a.event_type='proposal_submitted'
           AND typeof(r.envelope)='blob' AND length(r.envelope) BETWEEN 1 AND ?2",
        rusqlite::params![id, crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES as i64],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    let Some((body, detail, submission_id)) = row else {
        return Ok(());
    };
    let Ok(detail) = serde_json::from_str::<Value>(&detail) else {
        return Ok(());
    };
    let Some(digest) = detail["windowReplayV1"].as_str() else {
        return Ok(());
    };
    // The input remains inspectable after its deadline. The decision path
    // enforces the original veto deadline and the persisted visibility hold.
    let BoundCopy::Usable(doc) = bound_replay_document(conn, id, digest, &body)? else {
        return Ok(());
    };
    let Some(window) = proven_window(conn, id, None)? else {
        return Ok(());
    };
    let receipt_id = match owner_restore::committed_receipt(conn, id, &window)? {
        owner_restore::CommittedReceipt::Absent => None,
        owner_restore::CommittedReceipt::Matching { row, .. } => Some(row),
        owner_restore::CommittedReceipt::Mismatched => return Ok(()),
    };
    let stage_name = format!(".restore-{}.staged", Uuid::new_v4());
    let pending_name = doc.pending().file_name();
    let dir = home.join("pending");
    crate::durable_fs::create_dir_all(&dir)?;
    let lock = crate::proposal_store::lock_for_restore(home)?;
    let publication_id = store::durable_transaction(conn, || {
        if !post_marker_receipt_pairs(conn, ReplayCopy::Any, Some(id), None, false)?.contains(id)
            || proven_window(conn, id, None)?
                .as_ref()
                .is_none_or(|current| current.replay_digest != digest)
            || !matches!(
                crate::ward_audit_census::observe_window_artifacts(home, conn, Uuid::parse_str(id)?)?,
                Some(artifacts) if artifacts.pending + artifacts.claims + artifacts.quarantine
                    + artifacts.untrusted == 0
            )
            || dir.join(&pending_name).try_exists()?
        {
            return Ok(None);
        }
        let current: Option<Vec<u8>> = conn.query_row(
            "SELECT envelope FROM coven_window_replay WHERE proposal_id=?1 AND submission_id=?2 AND typeof(envelope)='blob'",
            rusqlite::params![id,submission_id], |row| row.get(0),
        ).optional()?;
        if current.as_deref() != Some(body.as_slice()) {
            return Ok(None);
        }
        let current_receipt = match owner_restore::committed_receipt(conn, id, &window)? {
            owner_restore::CommittedReceipt::Absent => None,
            owner_restore::CommittedReceipt::Matching { row, .. } => Some(row),
            owner_restore::CommittedReceipt::Mismatched => return Ok(None),
        };
        if current_receipt != receipt_id {
            return Ok(None);
        }
        ensure_publication_row_capacity(conn, id)?;
        let stage_capacity = crate::proposal_store::recorded_stage_capacity(conn)?;
        lock.check_recorded_stage_capacity(
            home,
            &dir.join(&pending_name),
            body.len() as u64,
            stage_capacity,
        )?;
        anyhow::ensure!(
            conn.execute(
                "UPDATE coven_window_replay SET visibility_interrupted=1 WHERE proposal_id=?1",
                [id]
            )? == 1
        );
        conn.execute(
            "INSERT INTO coven_restore_publications
             (proposal_id,submission_id,restore_receipt_id,stage_name,pending_name,replay_sha256,state)
             VALUES (?1,?2,?3,?4,?5,?6,'prepared')",
            rusqlite::params![id,submission_id,receipt_id,stage_name,pending_name,digest],
        )?;
        Ok(Some((conn.last_insert_rowid(), stage_capacity)))
    })?;
    let Some((publication_id, stage_capacity)) = publication_id else {
        return Ok(());
    };
    lock.publish_recorded(
        home,
        &dir.join(&pending_name),
        &stage_name,
        &body,
        stage_capacity,
    )?;
    store::durable_transaction(conn, || {
        anyhow::ensure!(
            lock.verify_and_sync_recorded_pending(home, &dir.join(&pending_name), &body)?,
            "automatic restoration pending bytes changed before confirmation"
        );
        anyhow::ensure!(
            post_marker_receipt_pairs(conn, ReplayCopy::Any, Some(id), None, true)?.contains(id),
            "automatic restoration history changed before confirmation"
        );
        let Some(current) = proven_window(conn, id, None)? else {
            anyhow::bail!("automatic restoration opening changed before confirmation");
        };
        anyhow::ensure!(
            current.replay_digest == digest,
            "automatic restoration replay binding changed before confirmation"
        );
        let replay: Option<Vec<u8>> = conn.query_row(
            "SELECT envelope FROM coven_window_replay WHERE proposal_id=?1 AND submission_id=?2 AND typeof(envelope)='blob'",
            rusqlite::params![id,submission_id], |row| row.get(0),
        ).optional()?;
        anyhow::ensure!(
            replay.as_deref() == Some(body.as_slice()),
            "automatic restoration replay copy changed before confirmation"
        );
        let current_receipt = match owner_restore::committed_receipt(conn, id, &current)? {
            owner_restore::CommittedReceipt::Absent => None,
            owner_restore::CommittedReceipt::Matching { row, .. } => Some(row),
            owner_restore::CommittedReceipt::Mismatched => {
                anyhow::bail!("automatic restoration receipt changed before confirmation")
            }
        };
        anyhow::ensure!(
            current_receipt == receipt_id,
            "automatic restoration receipt changed before confirmation"
        );
        anyhow::ensure!(
            conn.execute(
                "UPDATE coven_restore_publications SET state='durable',
                 state_changed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE publication_id=?1 AND state='prepared' AND proposal_id=?2
                   AND restore_receipt_id IS ?3 AND stage_name=?4",
                rusqlite::params![publication_id, id, receipt_id, stage_name],
            )? == 1,
            "automatic restoration publication changed before confirmation"
        );
        Ok(())
    })
}

// Avoid creating a decision claim on every tick while the recovered
// proposal remains on hold. The decision boundary repeats these checks.
pub(super) fn deadline_replay_matches(
    home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
    now: time::OffsetDateTime,
) -> Result<Option<bool>> {
    let Some(scheduled) = document.scheduled() else {
        return Ok(None);
    };
    if scheduled
        .veto_deadline()
        .is_none_or(|deadline| now < deadline)
        || scheduled
            .earliest_close()
            .is_none_or(|earliest| now < earliest)
    {
        return Ok(None);
    }
    replay_matches(home, conn, document, scheduled)
}

fn replay_matches(
    home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
    scheduled: &crate::proposal_scheduler::ScheduledProposal,
) -> Result<Option<bool>> {
    let Some(familiar) = human_familiar_id_for_weave(home, document.pending().familiar_id)? else {
        return Ok(None);
    };
    let workspace = crate::cockpit_sources::familiar_workspace(home, &familiar);
    let Some(config) = ward::WardConfig::load(&workspace)? else {
        return Ok(None);
    };
    // An unavailable input cannot establish divergence or authorize fresh intake.
    if let Err(reason) = revalidate_scheduled_materialized_before(&workspace, scheduled) {
        return Ok((reason == "proposal-evidence-diverged").then_some(false));
    }
    if let Err(reason) = revalidate_scheduled_approval_policy(&config, scheduled) {
        return Ok(matches!(
            reason,
            "proposal-live-approval-policy-changed"
                | "proposal-live-approval-policy-missing"
                | "proposal-live-region-unbound"
        )
        .then_some(false));
    }
    Ok(match revalidate_auto_regression(conn, &config, document) {
        Ok(()) => Some(true),
        Err((_, coven_threads_core::WindowCloseReason::EvidenceDiverged)) => Some(false),
        Err(_) => None,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FreshIntakeFor {
    proposal_id: Uuid,
    expected_revision: String,
}

pub(super) enum FreshIntake {
    Stage(Uuid),
    Respond(ApiResponse),
}

// The caller holds the Ward write lock through normal intake and publication.
// Bind one retry identity to the reviewed original and the exact edit request.
pub(super) fn fresh_intake(
    home: &Path,
    familiar: &str,
    reference: &Value,
    edits: &[ward::FileEdit],
    authorization: &ward::Authorization,
) -> Result<FreshIntake> {
    let blocked = |code, why| {
        json_response(code, &json!({"blocked":true,"why":why})).map(FreshIntake::Respond)
    };
    let Ok(reference) = serde_json::from_value::<FreshIntakeFor>(reference.clone()) else {
        return blocked(400, "invalid-fresh-intake-reference");
    };
    if reference.expected_revision.len() != 64
        || !reference
            .expected_revision
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    {
        return blocked(400, "invalid-fresh-intake-revision");
    }
    let revision = reference.expected_revision.to_ascii_lowercase();
    let original = reference.proposal_id;
    let targets: Vec<_> = edits
        .iter()
        .map(|e| (&e.target, crate::threads_gate::sha256_hex(&e.new_contents)))
        .collect();
    let digest = Sha256::digest(serde_json::to_vec(&(
        "coven:restored-window-fresh-intake:v1",
        original,
        &revision,
        familiar,
        &authorization.principal_signature_fingerprint,
        targets,
    ))?);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    let replacement = uuid::Builder::from_custom_bytes(bytes).into_uuid();
    let store = store_path(home);
    let conn = store::open_store(&store)?;
    let deferred = reconcile_scheduled_submission_reservations_with_conn(
        home,
        &store,
        &conn,
        Some(replacement),
    )?;
    if deferred.proposal_ids.contains(&replacement) {
        return blocked(409, "fresh-intake-reconciliation-pending");
    }
    let receipts: i64 = conn.query_row("SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND familiar_id=?2 AND event_type='proposal_submitted' AND decision='staged:scheduled'", rusqlite::params![replacement.to_string(), familiar], |row| row.get(0))?;
    if receipts == 1 {
        store::durable_barrier(&conn)?;
        return Ok(FreshIntake::Respond(json_response(
            202,
            &json!({"ok":true,"idempotent":true,"disposition":"submitted","proposalId":replacement}),
        )?));
    }
    if receipts != 0
        || !matches!(
            replacement_proposal_candidate(home, replacement)?,
            ReplacementProposalCandidate::Missing
        )
    {
        return blocked(409, "fresh-intake-ambiguous");
    }
    let id = original.to_string();
    restore_for_review(home, &conn, Some(&id))?;
    if publication_unconfirmed(&conn, &id)?
        || !visibility_interrupted(&conn, &id)?
        || proposal_terminal_event(&conn, &id)?.is_some()
    {
        return blocked(409, "fresh-intake-original-not-held");
    }
    let ReplacementProposalCandidate::Pending(path) =
        replacement_proposal_candidate(home, original)?
    else {
        return blocked(409, "fresh-intake-original-not-pending");
    };
    let doc = read_pending_proposal_document(&path)?;
    if doc.pending().id.0 != original
        || doc.revision()? != revision
        || doc.decision_request.is_some()
        || doc.decision_state.is_some()
        || doc.pending().familiar_id != crate::threads_gate::familiar_weave_id(familiar)
        || staged_edits_to_ward_edits(doc.pending())? != edits
        || authorization_from_writer(&doc.pending().writer).principal_signature_fingerprint
            != authorization.principal_signature_fingerprint
        || !matches!(
            validate_proposal_submission_document(home, &conn, &doc)?,
            ScheduledSubmissionValidation::Verified
        )
        || deadline_replay_matches(home, &conn, &doc, crate::threads_clock::now(home)?)?
            != Some(true)
    {
        return blocked(409, "fresh-intake-original-mismatch");
    }
    Ok(FreshIntake::Stage(replacement))
}
