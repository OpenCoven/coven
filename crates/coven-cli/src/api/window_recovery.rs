//! Restore the exact staged envelope for owner review. A lost file leaves an
//! unmeasurable gap in veto visibility. Persist that fact before republishing
//! anything the scheduler could see, including across a crash at publication.
use super::*;

pub(super) fn visibility_interrupted(conn: &rusqlite::Connection, id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM coven_window_replay WHERE proposal_id=?1 AND visibility_interrupted=1)",
        [id], |row| row.get(0),
    )?)
}

// Caller holds the same write/audit lock as claim acquisition and settlement.
pub(super) fn restore_for_review(
    home: &Path,
    conn: &rusqlite::Connection,
    requested: Option<&str>,
) -> Result<()> {
    for id in missing_windows(home, conn, requested)? {
        if let Err(error) = restore_one(home, conn, &id) {
            // A full file store can delay republication. Keep other proposals
            // visible in the list and preserve the receipt for the next read.
            if requested.is_none() && crate::proposal_store::quota_failure(&error).is_some() {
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
    let mut stmt = conn.prepare(
        "SELECT r.proposal_id FROM coven_window_replay r
         WHERE (?1 IS NULL OR r.proposal_id=?1)
           AND EXISTS (SELECT 1 FROM ward_audit WHERE proposal_id=r.proposal_id AND event_type='proposal_window_opened')
           AND NOT EXISTS (SELECT 1 FROM ward_audit WHERE proposal_id=r.proposal_id AND
               (event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed','apply_audit') OR decision='proposal-apply-intent'))
           AND NOT EXISTS (SELECT 1 FROM coven_ward_audit_reservations WHERE token IN
               ('proposal:'||r.proposal_id||':approve','proposal:'||r.proposal_id||':reject','proposal:'||r.proposal_id||':expiry'))"
    )?;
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
    Ok(missing)
}

fn restore_one(home: &Path, conn: &rusqlite::Connection, id: &str) -> Result<()> {
    use rusqlite::OptionalExtension;
    let row: Option<(Vec<u8>, String)> = conn.query_row(
        "SELECT r.envelope,a.detail FROM coven_window_replay r JOIN ward_audit a ON a.id=r.submission_id
         WHERE r.proposal_id=?1 AND a.proposal_id=?1 AND a.event_type='proposal_submitted'
           AND typeof(r.envelope)='blob' AND length(r.envelope) BETWEEN 1 AND ?2",
        rusqlite::params![id, crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES as i64],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let Some((body, detail)) = row else {
        return Ok(());
    };
    let Ok(detail) = serde_json::from_str::<Value>(&detail) else {
        return Ok(());
    };
    let hash = crate::threads_gate::sha256_hex(&body);
    if detail["windowReplayV1"].as_str() != Some(&hash) {
        return Ok(());
    }
    if validate_proposal_envelope_preflight(&body).is_err() {
        return Ok(());
    }
    let Ok(doc) = ProposalEnvelopeDocument::parse_preflighted(&body) else {
        return Ok(());
    };
    let Some(scheduled) = doc.scheduled() else {
        return Ok(());
    };
    if doc.pending().id.to_string() != id
        || doc.decision_state.is_some()
        || doc.decision_request.is_some()
        || doc.review_kind.is_some()
    {
        return Ok(());
    }
    // The input remains inspectable after its deadline. The decision path
    // enforces the original veto deadline and the persisted visibility hold.
    if scheduled.veto_deadline().is_none() {
        return Ok(());
    }
    match original_submission_detail(conn, doc.pending()) {
        Ok(_) => (),
        Err(error) if invalid_scheduled_submission_authority(&error) => return Ok(()),
        Err(error) => return Err(error),
    }
    let (familiar, weave) = match scheduled_submission_authority(
        conn,
        scheduled,
        doc.identity_evidence,
        doc.auto_regression_evidence,
    ) {
        Ok(pair) => pair,
        Err(e) if invalid_scheduled_submission_authority(&e) => return Ok(()),
        Err(e) => return Err(e),
    };
    match original_opened_window_proof(conn, scheduled, familiar, weave) {
        Ok(_) => (),
        Err(e) if invalid_scheduled_submission_authority(&e) => return Ok(()),
        Err(e) => return Err(e),
    }
    store::durable_transaction(conn, || {
        anyhow::ensure!(
            conn.execute(
                "UPDATE coven_window_replay SET visibility_interrupted=1 WHERE proposal_id=?1",
                [id]
            )? == 1
        );
        Ok(())
    })?;
    let dir = home.join("pending");
    crate::durable_fs::create_dir_all(&dir)?;
    crate::proposal_store::restore_missing(home, &dir.join(doc.pending().file_name()), &body)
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
    if !visibility_interrupted(&conn, &id)? || proposal_terminal_event(&conn, &id)?.is_some() {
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
