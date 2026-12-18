use super::*;

#[cfg(test)]
pub(super) fn proposal_decision_request(
    raw_value: &Value,
) -> Result<Option<ProposalDecisionRequest>> {
    raw_value
        .get("decisionRequest")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .context("proposal decision request is corrupt")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProposalRecoveryVersion {
    HistoricalV2,
    V3,
}

pub(super) fn proposal_recovery_version(
    origin: &TrustedProposalDecisionOrigin,
    applying: &ProposalApplyingState,
) -> Result<ProposalRecoveryVersion> {
    if applying.baseline_snapshot.is_some() {
        return Ok(ProposalRecoveryVersion::V3);
    }
    anyhow::ensure!(
        matches!(
            origin,
            TrustedProposalDecisionOrigin::Legacy
                | TrustedProposalDecisionOrigin::HistoricalRequest
        ),
        "current decision cannot downgrade to a historical v2 recovery commitment"
    );
    Ok(ProposalRecoveryVersion::HistoricalV2)
}

pub(super) fn proposal_recovery_baselines(
    conn: &rusqlite::Connection,
    familiar_id: &str,
    pending: &coven_threads_core::PendingProposal,
    applying: &ProposalApplyingState,
    version: ProposalRecoveryVersion,
) -> Result<BTreeMap<String, Option<Vec<u8>>>> {
    match version {
        ProposalRecoveryVersion::V3 => reload_proposal_baselines(
            conn,
            familiar_id,
            applying
                .baseline_snapshot
                .as_ref()
                .context("v3 recovery requires its baseline snapshot")?,
        ),
        ProposalRecoveryVersion::HistoricalV2 => pending
            .edits
            .iter()
            .map(|edit| {
                let target = edit.surface.as_str();
                Ok((
                    target.to_string(),
                    crate::threads_gate::load_baseline(conn, familiar_id, target)?,
                ))
            })
            .collect(),
    }
}

pub(super) struct ProposalRecoveryContext<'a> {
    pub(super) coven_home: &'a Path,
    pub(super) workspace: &'a Path,
    pub(super) familiar_id: &'a str,
    pub(super) authorization: &'a ward::Authorization,
    pub(super) baseline_snapshot: &'a BTreeMap<String, Option<Vec<u8>>>,
    pub(super) identity_context: Option<&'a coven_threads_core::CandidateIdentityContext>,
    pub(super) require_bound_identity_context: bool,
    pub(super) version: ProposalRecoveryVersion,
}

pub(super) fn proposal_recovery_commitment(
    config: &ward::WardConfig,
    document: &ProposalEnvelopeDocument,
    context: ProposalRecoveryContext<'_>,
) -> Result<Vec<u8>> {
    let ProposalRecoveryContext {
        coven_home,
        workspace,
        familiar_id,
        authorization,
        baseline_snapshot,
        identity_context,
        require_bound_identity_context,
        version,
    } = context;
    let mut hasher = blake3::Hasher::new();
    let config_bytes = match version {
        ProposalRecoveryVersion::HistoricalV2 => {
            hasher.update(b"coven:proposal-decision-recovery:v2");
            config.historical_recovery_v2_bytes()?
        }
        ProposalRecoveryVersion::V3 => {
            hasher.update(b"coven:proposal-decision-recovery:v3");
            serde_json::to_vec(config).context("serializing Ward config")?
        }
    };
    hasher.update(&(config_bytes.len() as u64).to_be_bytes());
    hasher.update(&config_bytes);
    let authority_bytes = document.authority_bytes()?;
    hasher.update(&(authority_bytes.len() as u64).to_be_bytes());
    hasher.update(&authority_bytes);
    for (surface, baseline) in baseline_snapshot {
        hasher.update(&(surface.len() as u64).to_be_bytes());
        hasher.update(surface.as_bytes());
        match baseline {
            Some(bytes) => {
                hasher.update(&[1]);
                hasher.update(&(bytes.len() as u64).to_be_bytes());
                hasher.update(bytes);
            }
            None => {
                hasher.update(&[0]);
            }
        };
    }
    if config.identity_invariant_set()?.is_some() {
        let live_identity_context;
        let identity_context = match identity_context {
            Some(identity_context) => identity_context,
            None if require_bound_identity_context => {
                anyhow::bail!("validated candidate identity context is required")
            }
            None => {
                live_identity_context = crate::ward_identity::candidate_identity_context(
                    coven_home,
                    familiar_id,
                    workspace,
                    config,
                    &staged_edits_to_ward_edits(document.pending())?,
                    authorization,
                    None,
                )
                .context("candidate identity evidence is unavailable")?;
                &live_identity_context
            }
        };
        hasher.update(b"identity-candidate-commitment");
        hasher.update(&identity_context.candidate_commitment);
    }
    Ok(hasher.finalize().as_bytes().to_vec())
}

#[derive(Debug)]
pub(super) struct ProposalFinalAuthorityDrift {
    pub(super) reason: &'static str,
    pub(super) source: Option<anyhow::Error>,
}

impl std::fmt::Display for ProposalFinalAuthorityDrift {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.source {
            Some(source) => write!(
                formatter,
                "proposal final authority evidence changed before approved commit: {}: {source:#}",
                self.reason
            ),
            None => write!(
                formatter,
                "proposal final authority evidence changed before approved commit: {}",
                self.reason
            ),
        }
    }
}

impl std::error::Error for ProposalFinalAuthorityDrift {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|source| source.as_ref())
    }
}

pub(super) fn final_authority_drift(
    reason: &'static str,
    source: Option<anyhow::Error>,
) -> anyhow::Error {
    ProposalFinalAuthorityDrift { reason, source }.into()
}

pub(super) fn is_final_authority_drift(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<ProposalFinalAuthorityDrift>()
            .is_some()
    })
}

pub(super) fn final_authority_drift_response(
    proposal_id: &str,
    terminal: bool,
    failure: &ward::ApprovedApplyFailure,
) -> Result<ApiResponse> {
    let mut body = json!({
        "blocked": true,
        "why": "proposal-revalidation-failed",
        "proposalId": proposal_id,
        "terminal": terminal,
    });
    if let ward::ApprovedApplyFailure::RolledBackCleanupFailed { targets } = failure {
        body.as_object_mut()
            .expect("proposal revalidation response is an object")
            .insert(
                "cleanupFailure".to_string(),
                json!({
                    "temporaryArtifactsRemain": true,
                    "targets": targets,
                }),
            );
    }
    json_response(409, &body)
}

pub(super) fn reload_proposal_baselines(
    conn: &rusqlite::Connection,
    familiar_id: &str,
    expected: &BTreeMap<String, Option<Vec<u8>>>,
) -> Result<BTreeMap<String, Option<Vec<u8>>>> {
    expected
        .keys()
        .map(|surface| {
            Ok((
                surface.clone(),
                crate::threads_gate::load_baseline(conn, familiar_id, surface)?,
            ))
        })
        .collect()
}

pub(super) fn revalidate_auto_regression(
    conn: &rusqlite::Connection,
    config: &ward::WardConfig,
    document: &ProposalEnvelopeDocument,
) -> std::result::Result<(), (&'static str, coven_threads_core::WindowCloseReason)> {
    use coven_threads_core::{ApprovalPath, WindowCloseReason};
    let unavailable = || {
        (
            "proposal-auto-regression-unavailable",
            WindowCloseReason::RevalidationFailed,
        )
    };
    let diverged = (
        "proposal-auto-regression-evidence-diverged",
        WindowCloseReason::EvidenceDiverged,
    );
    let Some(scheduled) = document.scheduled().filter(|scheduled| {
        matches!(
            scheduled.classification().approval_path,
            ApprovalPath::AutoRegression { .. }
        )
    }) else {
        return if document.auto_regression_evidence.is_some() {
            Err(unavailable())
        } else {
            Ok(())
        };
    };
    let expected = document.auto_regression_evidence.ok_or_else(unavailable)?;
    revalidate_auto_regression_evidence(config, document, expected)?;
    let mut statement = conn.prepare(
        "SELECT detail FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
    ).map_err(|_| unavailable())?;
    let details = statement
        .query_map([scheduled.pending().id.0.to_string()], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|_| unavailable())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| unavailable())?;
    let [detail] = details.as_slice() else {
        return Err(unavailable());
    };
    let anchor: Value = serde_json::from_str(detail).map_err(|_| unavailable())?;
    if anchor.get("autoRegressionEvidence") != Some(&json!(expected)) {
        return Err(diverged);
    }
    Ok(())
}

pub(super) fn revalidate_auto_regression_evidence(
    config: &ward::WardConfig,
    document: &ProposalEnvelopeDocument,
    expected: [u8; 32],
) -> std::result::Result<(), (&'static str, coven_threads_core::WindowCloseReason)> {
    use coven_threads_core::WindowCloseReason;
    let unavailable = || {
        (
            "proposal-auto-regression-unavailable",
            WindowCloseReason::RevalidationFailed,
        )
    };
    let scheduled = document.scheduled().ok_or_else(unavailable)?;
    let (current, reports) = crate::output_format_auto::regression_evidence(
        config,
        scheduled.materialized_diff(),
        &scheduled.classification().evidence_replay_hash,
        document.identity_evidence,
    )
    .map_err(|_| unavailable())?;
    let stored: Vec<crate::ward_probes::SurfaceProbeReport> =
        serde_json::from_str(document.probes.as_ref().ok_or_else(unavailable)?.get())
            .map_err(|_| unavailable())?;
    if expected != current
        || crate::output_format_auto::authoritative_projection(&stored)
            != crate::output_format_auto::authoritative_projection(&reports)
    {
        return Err((
            "proposal-auto-regression-evidence-diverged",
            WindowCloseReason::EvidenceDiverged,
        ));
    }
    Ok(())
}

pub(super) fn ensure_proposal_final_authority_unchanged(
    conn: &rusqlite::Connection,
    config: &ward::WardConfig,
    document: &ProposalEnvelopeDocument,
    context: ProposalRecoveryContext<'_>,
    expected_recovery_commitment: &[u8],
) -> Result<()> {
    if !ward_config_is_unchanged(context.workspace, config)
        .map_err(|error| final_authority_drift("ward-config-unavailable", Some(error)))?
    {
        return Err(final_authority_drift("ward-config-changed", None));
    }
    let live_baselines =
        reload_proposal_baselines(conn, context.familiar_id, context.baseline_snapshot)
            .map_err(|error| final_authority_drift("baseline-evidence-unavailable", Some(error)))?;
    let current = proposal_recovery_commitment(
        config,
        document,
        ProposalRecoveryContext {
            coven_home: context.coven_home,
            workspace: context.workspace,
            familiar_id: context.familiar_id,
            authorization: context.authorization,
            baseline_snapshot: &live_baselines,
            identity_context: context.identity_context,
            require_bound_identity_context: context.require_bound_identity_context,
            version: context.version,
        },
    )
    .map_err(|error| final_authority_drift("authority-evidence-unavailable", Some(error)))?;
    if current != expected_recovery_commitment {
        return Err(final_authority_drift("authority-evidence-changed", None));
    }
    revalidate_auto_regression(conn, config, document)
        .map_err(|(reason, _)| final_authority_drift(reason, None))?;
    Ok(())
}

#[cfg(feature = "threads-test-clock")]
pub(super) fn pause_threads_final_commit_fixture(coven_home: &Path) -> Result<()> {
    crate::threads_clock::pause_final_commit_if_requested(coven_home)
}

#[cfg(not(feature = "threads-test-clock"))]
pub(super) fn pause_threads_final_commit_fixture(_coven_home: &Path) -> Result<()> {
    Ok(())
}

pub(super) fn proposal_before_images(
    workspace: &Path,
    decisions: &[ward::Decision],
    scheduled: Option<&crate::proposal_scheduler::ScheduledProposal>,
    review_kind: PendingReviewKind,
    coherence_reports: Option<&[crate::ward_probes::SurfaceProbeReport]>,
    budget: &mut ward::WardEditBudget,
) -> Result<Vec<ProposalBeforeImage>> {
    decisions
        .iter()
        .map(|decision| {
            let target = &decision.target;
            let contents = if let Some(scheduled) = scheduled {
                let surface = scheduled
                    .materialized_diff()
                    .for_surface(&coven_threads_core::SurfaceId::new(target))
                    .with_context(|| {
                        format!("scheduled materialized diff is missing target {target}")
                    })?;
                if let Some(before) = surface.before.as_deref() {
                    budget.reserve_proposed_content(before)?;
                    Some(before.to_vec())
                } else {
                    None
                }
            } else if review_kind == PendingReviewKind::Coherence {
                let report = coherence_reports
                    .context("coherence before-images require current probe reports")?
                    .iter()
                    .find(|report| report.target == *target)
                    .with_context(|| {
                        format!("missing coherence probe report for target {target}")
                    })?;
                if report.surface != decision.resolved {
                    anyhow::bail!(
                        "coherence probe surface for {target} diverged from live Gate-2 resolution"
                    );
                }
                crate::threads_gate::read_surface_if_exists_with_budget(
                    workspace,
                    &decision.resolved,
                    budget,
                )?
            } else {
                Some(
                    crate::threads_gate::read_surface_if_exists_with_budget(
                        workspace,
                        &decision.resolved,
                        budget,
                    )?
                    .unwrap_or_default(),
                )
            };
            Ok(ProposalBeforeImage {
                target: target.clone(),
                resolved: Some(decision.resolved.clone()),
                contents: contents
                    .as_deref()
                    .map(coven_threads_core::StagedContents::from_bytes),
            })
        })
        .collect()
}

pub(super) fn verify_coherence_before_images_match_reports(
    before_images: &[ProposalBeforeImage],
    reports: &[crate::ward_probes::SurfaceProbeReport],
) -> Result<()> {
    if before_images.len() != reports.len() {
        anyhow::bail!("coherence probe reports do not match approved targets");
    }
    let mut reports_by_target = BTreeMap::new();
    for report in reports {
        if reports_by_target
            .insert(report.target.as_str(), report)
            .is_some()
        {
            anyhow::bail!("duplicate coherence probe report for {}", report.target);
        }
    }
    for before in before_images {
        let report = reports_by_target
            .get(before.target.as_str())
            .with_context(|| format!("missing coherence probe report for {}", before.target))?;
        let actual_sha256 = before
            .contents
            .as_ref()
            .map(|contents| {
                contents
                    .to_bytes()
                    .map_err(anyhow::Error::msg)
                    .map(|bytes| {
                        Sha256::digest(bytes)
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>()
                    })
            })
            .transpose()?;
        if actual_sha256 != report.baseline_sha256 {
            anyhow::bail!("surface {} changed after coherence re-probe", before.target);
        }
    }
    Ok(())
}

pub(super) fn proposal_expected_before(
    applying: &ProposalApplyingState,
) -> Result<BTreeMap<String, Option<Vec<u8>>>> {
    applying
        .before_images
        .iter()
        .map(|before| {
            Ok((
                before.target.clone(),
                before
                    .contents
                    .as_ref()
                    .map(|contents| contents.to_bytes().map_err(anyhow::Error::msg))
                    .transpose()?,
            ))
        })
        .collect()
}

pub(super) fn proposal_expected_after(
    edits: &[ward::FileEdit],
) -> BTreeMap<String, Option<Vec<u8>>> {
    edits
        .iter()
        .map(|edit| (edit.target.clone(), Some(edit.new_contents.clone())))
        .collect()
}

#[derive(Clone, Copy)]
pub(super) struct ApprovedApplyContext<'a> {
    pub(super) scheduled: Option<&'a crate::proposal_scheduler::ScheduledProposal>,
    pub(super) expected_before: &'a BTreeMap<String, Option<Vec<u8>>>,
    pub(super) expected_resolved: &'a BTreeMap<String, String>,
}

pub(super) fn apply_after_review_approval(
    ward: &ward::Ward,
    review_kind: PendingReviewKind,
    edits: &[ward::FileEdit],
    authorization: &ward::Authorization,
    context: ApprovedApplyContext<'_>,
    mode: ward::ApprovedApplyMode,
    final_authority_check: ward::ApprovedCommitCheck<'_>,
) -> Result<ward::ApplyReport> {
    if context.scheduled.is_some() {
        return ward.apply_after_scheduled_approval_with_commit_check(
            edits,
            authorization,
            context.expected_before,
            context.expected_resolved,
            mode,
            final_authority_check,
        );
    }
    match review_kind {
        PendingReviewKind::Authority => {
            let required = context
                .expected_before
                .iter()
                .map(|(target, contents)| {
                    Ok((
                        target.clone(),
                        contents.clone().with_context(|| {
                            format!("approved target {target} has no approved before-image")
                        })?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>>>()?;
            ward.apply_after_threads_approval_with_commit_check(
                edits,
                authorization,
                &required,
                context.expected_resolved,
                mode,
                final_authority_check,
            )
        }
        PendingReviewKind::Coherence => ward.apply_after_coherence_approval_with_commit_check(
            edits,
            authorization,
            context.expected_before,
            context.expected_resolved,
            mode,
            final_authority_check,
        ),
    }
}

pub(super) fn approved_bytes_by_resolved(
    report: &ward::ApplyReport,
    edits: &[ward::FileEdit],
) -> Result<BTreeMap<String, Vec<u8>>> {
    if report.changes.len() != edits.len() {
        anyhow::bail!("Ward apply report length does not match approved edits");
    }
    report
        .changes
        .iter()
        .zip(edits)
        .map(|(change, edit)| Ok((change.decision.resolved.clone(), edit.new_contents.clone())))
        .collect()
}

pub(super) fn proposal_rollback_edits(
    applying: &ProposalApplyingState,
) -> Result<Vec<ward::FileEdit>> {
    applying
        .before_images
        .iter()
        .map(|before| {
            let contents = before.contents.as_ref().with_context(|| {
                format!(
                    "created target {} cannot be represented as a rollback edit",
                    before.target
                )
            })?;
            Ok(ward::FileEdit::new(
                before.target.clone(),
                contents.to_bytes().map_err(anyhow::Error::msg)?,
            ))
        })
        .collect()
}

pub(super) fn persist_proposal_applying_state(
    claim_path: &Path,
    document: &ProposalEnvelopeDocument,
    request: Option<&ProposalDecisionRequest>,
    state: &ProposalApplyingState,
) -> Result<()> {
    let body = document.serialize_with_decision(request, Some(state))?;
    crate::proposal_store::replace_existing(claim_path, &body)
}

pub(super) fn proposal_expected_resolved_surfaces(
    applying: &ProposalApplyingState,
    decisions: &[ward::Decision],
) -> Result<BTreeMap<String, String>> {
    let mut live = BTreeMap::new();
    for decision in decisions {
        if live
            .insert(decision.target.as_str(), decision.resolved.as_str())
            .is_some()
        {
            anyhow::bail!("duplicate Ward decision for {}", decision.target);
        }
    }
    let mut expected = BTreeMap::new();
    for before in &applying.before_images {
        let live_resolved = live
            .get(before.target.as_str())
            .with_context(|| format!("missing Ward decision for {}", before.target))?;
        let resolved = before.resolved.as_deref().unwrap_or(live_resolved);
        if resolved != *live_resolved {
            anyhow::bail!(
                "surface {} no longer has its approved Gate-2 resolution",
                before.target
            );
        }
        if expected
            .insert(before.target.clone(), resolved.to_string())
            .is_some()
        {
            anyhow::bail!("duplicate before image for {}", before.target);
        }
    }
    if expected.len() != live.len() {
        anyhow::bail!("live Ward decisions do not match approved targets");
    }
    Ok(expected)
}

pub(super) fn verify_recoverable_apply_state(
    workspace: &Path,
    pending: &coven_threads_core::PendingProposal,
    applying: &ProposalApplyingState,
    decisions: &[ward::Decision],
) -> Result<BTreeMap<String, String>> {
    let staged: std::collections::BTreeMap<&str, Vec<u8>> = pending
        .edits
        .iter()
        .map(|edit| {
            Ok((
                edit.surface.as_str(),
                edit.contents.to_bytes().map_err(anyhow::Error::msg)?,
            ))
        })
        .collect::<Result<_>>()?;
    let mut before_images = std::collections::BTreeMap::new();
    for before in &applying.before_images {
        if before_images
            .insert(before.target.as_str(), before.contents.as_ref())
            .is_some()
        {
            anyhow::bail!("duplicate before image for {}", before.target);
        }
    }
    if before_images.keys().copied().collect::<Vec<_>>()
        != staged.keys().copied().collect::<Vec<_>>()
    {
        anyhow::bail!("proposal before images do not match staged targets");
    }
    let resolved_surfaces = proposal_expected_resolved_surfaces(applying, decisions)?;
    if resolved_surfaces
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>()
        != staged.keys().copied().collect::<Vec<_>>()
    {
        anyhow::bail!("live Ward decisions do not match staged targets");
    }
    for before in &applying.before_images {
        let expected_resolved = resolved_surfaces
            .get(before.target.as_str())
            .with_context(|| format!("missing Ward decision for {}", before.target))?;
        let current = crate::threads_gate::read_surface_if_exists(workspace, expected_resolved)?;
        let before_bytes = before
            .contents
            .as_ref()
            .map(|contents| contents.to_bytes().map_err(anyhow::Error::msg))
            .transpose()?;
        let after_bytes = staged
            .get(before.target.as_str())
            .with_context(|| format!("missing staged contents for {}", before.target))?;
        if current != before_bytes && current.as_deref() != Some(after_bytes.as_slice()) {
            anyhow::bail!(
                "surface {} diverged from both before and staged contents during recovery",
                before.target
            );
        }
    }
    Ok(resolved_surfaces)
}

pub(super) struct ProposalTerminalAudit {
    pub(super) replacement: Option<ProposalReplacementIntent>,
    pub(super) event_type: String,
    pub(super) files_touched: Vec<String>,
    pub(super) window_close: Option<coven_threads_core::ProposalWindowCloseAuditDetail>,
}

pub(super) struct ProposalWindowContext {
    pub(super) familiar_id: String,
    pub(super) weave_hash: Vec<u8>,
}

pub(super) fn terminal_decision_label(terminal: &ProposalTerminalAudit) -> &'static str {
    match terminal.event_type.as_str() {
        // Outcome unknown, may have been written: never "approved" or
        // "rejected" (coven-threads#144). Its label is the Threads close reason.
        event if event == coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag() => {
            coven_threads_core::WindowCloseReason::RecoveryUnresolved.tag()
        }
        "proposal_approved" => "approved",
        "proposal_vetoed" => "vetoed",
        "proposal_rejected"
            if terminal.window_close.as_ref().is_some_and(|close| {
                close.reason == coven_threads_core::WindowCloseReason::Superseded
            }) =>
        {
            "superseded"
        }
        _ => "rejected",
    }
}

pub(super) fn proposal_terminal_event(
    conn: &rusqlite::Connection,
    proposal_id: &str,
) -> Result<Option<ProposalTerminalAudit>> {
    use rusqlite::OptionalExtension;

    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            &format!(
                "SELECT event_type, files_touched, detail
         FROM ward_audit
         WHERE proposal_id = ?1
           AND event_type IN ('proposal_approved', 'proposal_rejected', 'proposal_vetoed',
                              '{}')
         ORDER BY id DESC
         LIMIT 1",
                coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag()
            ),
            [proposal_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .context("loading proposal terminal audit event")?;
    row.map(|(event_type, files_touched, detail)| {
        Ok(ProposalTerminalAudit {
            replacement: if event_type == "proposal_rejected" {
                let detail: Option<Value> =
                    detail.as_deref().map(serde_json::from_str).transpose()?;
                match detail.as_ref().map(|d| {
                    (
                        d.get("replacementProposalId"),
                        d.get("replacementProposalRevision"),
                    )
                }) {
                    Some((Some(id), Some(revision))) => Some(ProposalReplacementIntent {
                        proposal_id: serde_json::from_value(id.clone())?,
                        proposal_revision: serde_json::from_value(revision.clone())?,
                    }),
                    None | Some((None, None)) => None,
                    _ => anyhow::bail!("incomplete terminal replacement identity"),
                }
            } else {
                None
            },
            window_close: if event_type
                == coven_threads_core::AuditEventType::ProposalRejected.tag()
            {
                detail
                    .map(|detail| {
                        serde_json::from_str(&detail)
                            .context("terminal audit close detail is invalid")
                    })
                    .transpose()?
            } else if event_type
                == coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag()
            {
                // Outcome unknown: no replay, the owner's rationale is kept.
                let detail = detail.context("outcome-unresolved close has no detail")?;
                let close: coven_threads_core::OwnerAttestedCloseAuditDetail =
                    serde_json::from_str(&detail)
                        .context("outcome-unresolved close detail is invalid")?;
                Some(coven_threads_core::ProposalWindowCloseAuditDetail {
                    reason: close.reason,
                    replay_hash_matched: close.replay_hash_matched,
                    rationale: Some(close.rationale),
                })
            } else {
                None
            },
            event_type,
            files_touched: serde_json::from_str(&files_touched)
                .context("terminal audit files_touched is invalid")?,
        })
    })
    .transpose()
}

pub(super) fn proposal_surface_scope(
    pending: &coven_threads_core::PendingProposal,
) -> Option<std::collections::BTreeSet<String>> {
    let mut scope = BTreeSet::new();
    for edit in &pending.edits {
        if !scope.insert(edit.surface.as_str().to_string()) {
            return None;
        }
    }
    Some(scope)
}

pub(super) fn proposal_authority_signature(
    document: &ProposalEnvelopeDocument,
    review_kind: PendingReviewKind,
) -> Result<String> {
    let mut signature = json!({
        "reviewKind": review_kind.as_str(),
        "scheduled": document.scheduled().is_some(),
    });
    if let Some(scheduled) = document.scheduled() {
        let mut affected_regions = BTreeSet::new();
        for region in &scheduled.classification().affected_regions {
            anyhow::ensure!(
                affected_regions.insert(region.as_str().to_string()),
                "proposal classification has duplicate affected regions"
            );
        }
        signature["pathTierFloor"] = json!(scheduled.classification().path_tier_floor);
        signature["approvalPath"] = serde_json::to_value(&scheduled.classification().approval_path)
            .context("serializing proposal approval path")?;
        signature["affectedRegions"] = json!(affected_regions.into_iter().collect::<Vec<_>>());
    }
    serde_json::to_string(&signature).context("serializing proposal authority signature")
}

pub(super) enum ReplacementProposalCandidate {
    Missing,
    Claimed,
    Pending(PathBuf),
    Ambiguous,
}

pub(super) fn replacement_proposal_candidate(
    coven_home: &Path,
    proposal_id: Uuid,
) -> Result<ReplacementProposalCandidate> {
    let pending_dir = coven_home.join("pending");
    let entries = match fs::read_dir(&pending_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ReplacementProposalCandidate::Missing);
        }
        Err(err) => return Err(err).with_context(|| format!("reading {}", pending_dir.display())),
    };
    let pending_suffix = format!("-{proposal_id}.json");
    let exact_pending = format!("{proposal_id}.json");
    let approve_suffix = format!("{pending_suffix}.approve.deciding");
    let exact_approve = format!("{proposal_id}.json.approve.deciding");
    let reject_suffix = format!("{pending_suffix}.reject.deciding");
    let exact_reject = format!("{proposal_id}.json.reject.deciding");
    let mut pending = None;
    let mut claimed = 0_u8;
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !crate::proposal_store::is_active_proposal_file(name) {
            continue;
        }
        if name == exact_pending || name.ends_with(&pending_suffix) {
            if pending.replace(path).is_some() {
                return Ok(ReplacementProposalCandidate::Ambiguous);
            }
            continue;
        }
        if name == exact_approve
            || name.ends_with(&approve_suffix)
            || name == exact_reject
            || name.ends_with(&reject_suffix)
        {
            claimed = claimed.saturating_add(1);
            if claimed > 1 {
                return Ok(ReplacementProposalCandidate::Ambiguous);
            }
        }
    }
    Ok(match (pending, claimed) {
        (Some(path), 0) => ReplacementProposalCandidate::Pending(path),
        (None, 0) => ReplacementProposalCandidate::Missing,
        (None, 1) => ReplacementProposalCandidate::Claimed,
        _ => ReplacementProposalCandidate::Ambiguous,
    })
}

pub(super) fn validate_superseding_replacement(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    current: &ProposalEnvelopeDocument,
    current_review_kind: PendingReviewKind,
    replacement: &ProposalReplacementIntent,
    restored_window: Option<(time::OffsetDateTime, time::OffsetDateTime)>,
) -> std::result::Result<(), &'static str> {
    if replacement.proposal_id == current.pending().id.0 {
        return Err("proposal-replacement-self-reference");
    }
    let replacement_terminal = proposal_terminal_event(conn, &replacement.proposal_id.to_string())
        .map_err(|_| "proposal-replacement-ambiguous")?;
    let replacement_path = match replacement_proposal_candidate(coven_home, replacement.proposal_id)
        .map_err(|_| "proposal-replacement-ambiguous")?
    {
        ReplacementProposalCandidate::Missing => {
            return Err(if replacement_terminal.is_some() {
                "proposal-replacement-already-decided"
            } else {
                "proposal-replacement-not-found"
            });
        }
        ReplacementProposalCandidate::Claimed => {
            return Err(if replacement_terminal.is_some() {
                "proposal-replacement-ambiguous"
            } else {
                "proposal-replacement-decision-in-progress"
            });
        }
        ReplacementProposalCandidate::Pending(path) => {
            if replacement_terminal.is_some() {
                return Err("proposal-replacement-ambiguous");
            }
            path
        }
        ReplacementProposalCandidate::Ambiguous => return Err("proposal-replacement-ambiguous"),
    };
    let replacement_document = read_pending_proposal_document(&replacement_path)
        .map_err(|_| "proposal-replacement-ambiguous")?;
    if replacement_document.decision_request.is_some()
        || replacement_document.decision_state.is_some()
    {
        return Err("proposal-replacement-decision-in-progress");
    }
    if replacement_document
        .revision()
        .map_err(|_| "proposal-replacement-ambiguous")?
        != replacement.proposal_revision
    {
        return Err("proposal-replacement-revision-mismatch");
    }
    let replacement_staged_at = replacement_document.pending().staged_at;
    if let Some((original_deadline, claimed_at)) = restored_window {
        let id = replacement.proposal_id.to_string();
        if replacement_staged_at < original_deadline
            || replacement_document
                .scheduled()
                .and_then(|s| s.veto_deadline())
                .is_none_or(|end| end <= claimed_at)
            || !proposal_window_opened(conn, &id).map_err(|_| "proposal-replacement-ambiguous")?
            || window_recovery::visibility_interrupted(conn, &id)
                .map_err(|_| "proposal-replacement-ambiguous")?
            || !matches!(
                validate_proposal_submission_document(coven_home, conn, &replacement_document),
                Ok(ScheduledSubmissionValidation::Verified)
            )
        {
            return Err("proposal-replacement-fresh-window-required");
        }
        if window_recovery::deadline_replay_matches(coven_home, conn, current, claimed_at)
            .map_err(|_| "proposal-replacement-replay-unavailable")?
            != Some(true)
        {
            return Err("proposal-replacement-replay-unavailable");
        }
    }
    let current_staged_at = current.pending().staged_at;
    if replacement_staged_at == current_staged_at {
        return Err("proposal-replacement-ambiguous");
    }
    if replacement_staged_at < current_staged_at {
        return Err("proposal-replacement-not-newer");
    }
    let replacement_review_kind =
        PendingReviewKind::from_stored_value(replacement_document.review_kind.as_deref())
            .ok_or("proposal-replacement-ambiguous")?;
    let current_pending = current.pending();
    let replacement_pending = replacement_document.pending();
    let current_scope =
        proposal_surface_scope(current_pending).ok_or("proposal-replacement-ambiguous")?;
    let replacement_scope =
        proposal_surface_scope(replacement_pending).ok_or("proposal-replacement-ambiguous")?;
    if current_pending.familiar_id != replacement_pending.familiar_id
        || current_pending.writer != replacement_pending.writer
        || current_pending.channel != replacement_pending.channel
        || current_review_kind != replacement_review_kind
        || current_scope != replacement_scope
        || proposal_authority_signature(current, current_review_kind)
            .map_err(|_| "proposal-replacement-ambiguous")?
            != proposal_authority_signature(&replacement_document, replacement_review_kind)
                .map_err(|_| "proposal-replacement-ambiguous")?
    {
        return Err("proposal-replacement-mismatch");
    }
    Ok(())
}

pub(super) fn proposal_window_opened(
    conn: &rusqlite::Connection,
    proposal_id: &str,
) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS (
             SELECT 1
             FROM ward_audit
             WHERE proposal_id = ?1
               AND event_type = 'proposal_window_opened'
         )",
        [proposal_id],
        |row| row.get(0),
    )
    .context("checking proposal window audit state")
}

pub(super) fn proposal_window_context(
    conn: &rusqlite::Connection,
    proposal_id: &str,
) -> Result<Option<ProposalWindowContext>> {
    use rusqlite::OptionalExtension;

    conn.query_row(
        "SELECT familiar_id, ward_hash
         FROM ward_audit
         WHERE proposal_id = ?1
           AND event_type = 'proposal_window_opened'
         ORDER BY id DESC
         LIMIT 1",
        [proposal_id],
        |row| {
            Ok(ProposalWindowContext {
                familiar_id: row.get(0)?,
                weave_hash: row.get(1)?,
            })
        },
    )
    .optional()
    .context("loading proposal window audit context")
}

pub(super) fn proposal_window_opened_weave_hash(
    conn: &rusqlite::Connection,
    proposal_id: &str,
) -> Result<Option<Vec<u8>>> {
    use rusqlite::OptionalExtension;

    conn.query_row(
        "SELECT ward_hash
         FROM ward_audit
         WHERE proposal_id = ?1
           AND event_type = 'proposal_window_opened'
         ORDER BY id DESC
         LIMIT 1",
        [proposal_id],
        |row| row.get(0),
    )
    .optional()
    .context("loading proposal window weave hash")
}

pub(super) fn revalidation_failure_weave_hash(
    coven_home: &Path,
    proposal_id: &str,
    state: Result<crate::threads_gate::WeaveState>,
    opened: Option<&ProposalWindowContext>,
) -> Result<Vec<u8>> {
    match state {
        Ok(state) => Ok(state.weave.weave_hash().to_vec()),
        Err(error) => {
            let Some(opened) = opened else {
                return Err(error);
            };
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads proposal {proposal_id}: rejection replay failed: {error:#}; \
                     closing against committed window evidence with replay_hash_matched=false"
                ),
            );
            Ok(opened.weave_hash.clone())
        }
    }
}

pub(super) fn append_open_window_revalidation_failure(
    conn: &rusqlite::Connection,
    pending: &coven_threads_core::PendingProposal,
    opened: &ProposalWindowContext,
    approval_path_label: &str,
    approver: Option<&coven_threads_core::WriterId>,
    rationale: Option<&str>,
    now: time::OffsetDateTime,
) -> Result<()> {
    let proposal_id = pending.id.0.to_string();
    let files_touched: Vec<String> = pending
        .edits
        .iter()
        .map(|edit| edit.surface.as_str().to_string())
        .collect();
    let window_close = coven_threads_core::ProposalWindowCloseAuditDetail {
        reason: coven_threads_core::WindowCloseReason::RevalidationFailed,
        replay_hash_matched: Some(false),
        rationale: rationale.map(str::to_string),
    };
    append_proposal_decision_audit(
        conn,
        ProposalDecisionAudit {
            event_type: coven_threads_core::AuditEventType::ProposalRejected,
            proposal_id: &proposal_id,
            familiar_id: &opened.familiar_id,
            weave_hash: &opened.weave_hash,
            approver,
            files_touched: &files_touched,
            decision: coven_threads_core::WindowCloseReason::RevalidationFailed.tag(),
            approval_rationale: rationale,
            approval_path_label,
            window_close: Some(&window_close),
            channel: pending.channel,
        },
        now,
    )
}

pub(super) fn find_any_pending_decision_claim(
    coven_home: &Path,
    proposal_id: &str,
) -> Option<(PathBuf, String)> {
    let pending_dir = coven_home.join("pending");
    let entries = fs::read_dir(pending_dir).ok()?;
    let marker = format!("-{proposal_id}.json.");
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some((_, suffix)) = name.split_once(&marker) else {
            continue;
        };
        let Some(decision) = suffix.strip_suffix(".deciding").map(str::to_string) else {
            continue;
        };
        if matches!(decision.as_str(), "approve" | "reject") {
            return Some((path, decision));
        }
    }
    None
}

#[cfg(test)]
pub(super) fn find_pending_decision_claim(
    coven_home: &Path,
    proposal_id: &str,
    decision: &str,
) -> Option<PathBuf> {
    find_any_pending_decision_claim(coven_home, proposal_id)
        .filter(|(_, claimed_decision)| claimed_decision == decision)
        .map(|(path, _)| path)
}

pub(super) fn cleanup_terminal_proposal_artifacts(
    coven_home: &Path,
    proposal_id: Uuid,
) -> Result<()> {
    if let Some((claim, _)) = find_any_pending_decision_claim(coven_home, &proposal_id.to_string())
    {
        crate::proposal_store::remove_existing(&claim)
            .with_context(|| format!("removing terminal proposal claim {}", claim.display()))?;
    }
    if let Some(pending) = find_pending_proposal(coven_home, proposal_id)? {
        crate::proposal_store::remove_existing(&pending).with_context(|| {
            format!(
                "removing terminal proposal pending file {}",
                pending.display()
            )
        })?;
    }
    Ok(())
}

pub(super) fn human_familiar_id_for_weave(
    coven_home: &Path,
    familiar_uuid: coven_threads_core::FamiliarId,
) -> Result<Option<String>> {
    for familiar in crate::cockpit_sources::read_familiars(coven_home)? {
        if crate::threads_gate::familiar_weave_id(&familiar.id) == familiar_uuid {
            return Ok(Some(familiar.id));
        }
    }
    Ok(None)
}

pub(super) fn authorization_from_writer(
    writer: &coven_threads_core::WriterId,
) -> ward::Authorization {
    writer
        .as_str()
        .strip_prefix("principal:")
        .map(|fp| ward::Authorization::signed_by(fp.to_string()))
        .unwrap_or_else(ward::Authorization::unsigned)
}

#[cfg(test)]
pub(super) type WardConfigCheckHook = std::sync::Mutex<BTreeMap<PathBuf, Vec<u8>>>;

#[cfg(test)]
pub(super) fn ward_config_check_hook() -> &'static WardConfigCheckHook {
    static HOOK: std::sync::OnceLock<WardConfigCheckHook> = std::sync::OnceLock::new();
    HOOK.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

#[cfg(test)]
pub(super) fn set_ward_config_check_hook(path: &Path, replacement: Vec<u8>) {
    ward_config_check_hook()
        .lock()
        .expect("Ward config check hook lock poisoned")
        .insert(path.to_path_buf(), replacement);
}

#[cfg(test)]
pub(super) fn maybe_run_ward_config_check_hook(workspace: &Path) -> Result<()> {
    let path = workspace.join(ward::WARD_CONFIG_FILE);
    let replacement = ward_config_check_hook()
        .lock()
        .map_err(|_| anyhow::anyhow!("Ward config check hook lock poisoned"))?
        .remove(&path);
    if let Some(replacement) = replacement {
        std::fs::write(&path, replacement)
            .with_context(|| format!("running Ward config check hook for {}", path.display()))?;
    }
    Ok(())
}

#[cfg(not(test))]
pub(super) fn maybe_run_ward_config_check_hook(_workspace: &Path) -> Result<()> {
    Ok(())
}

pub(super) fn ward_config_is_unchanged(
    workspace: &Path,
    expected: &ward::WardConfig,
) -> Result<bool> {
    maybe_run_ward_config_check_hook(workspace)?;
    Ok(ward::WardConfig::load(workspace)?.as_ref() == Some(expected))
}

pub(super) fn staged_edits_to_ward_edits(
    pending: &coven_threads_core::PendingProposal,
) -> Result<Vec<ward::FileEdit>> {
    pending
        .edits
        .iter()
        .map(|edit| {
            let bytes = edit
                .contents
                .to_bytes()
                .map_err(|err| anyhow::anyhow!("decoding staged contents: {err}"))?;
            let contents = String::from_utf8(bytes)
                .context("staged proposal contents are not utf8; Ward FileEdit is text-only")?;
            Ok(ward::FileEdit::new(edit.surface.as_str(), contents))
        })
        .collect()
}

// Refusal evidence shares the decision's clock without copying its borrowed inputs.
#[allow(clippy::too_many_arguments)]
pub(super) fn append_proposal_refusal_audit(
    conn: &rusqlite::Connection,
    proposal_id: &str,
    familiar_id: &str,
    weave_hash: &[u8],
    approver: Option<&coven_threads_core::WriterId>,
    files_touched: &[String],
    channel: coven_threads_core::Channel,
    now: time::OffsetDateTime,
) -> Result<()> {
    append_proposal_decision_audit(
        conn,
        ProposalDecisionAudit {
            event_type: coven_threads_core::AuditEventType::ValidationVerdict,
            proposal_id,
            familiar_id,
            weave_hash,
            approver,
            files_touched,
            decision: "proposal-revalidation-failed",
            approval_rationale: None,
            approval_path_label: "human_review",
            window_close: None,
            channel,
        },
        now,
    )
}

pub(super) struct ProposalDecisionAudit<'a> {
    pub(super) event_type: coven_threads_core::AuditEventType,
    pub(super) proposal_id: &'a str,
    pub(super) familiar_id: &'a str,
    pub(super) weave_hash: &'a [u8],
    pub(super) approver: Option<&'a coven_threads_core::WriterId>,
    pub(super) files_touched: &'a [String],
    pub(super) decision: &'a str,
    pub(super) approval_rationale: Option<&'a str>,
    pub(super) approval_path_label: &'a str,
    pub(super) window_close: Option<&'a coven_threads_core::ProposalWindowCloseAuditDetail>,
    pub(super) channel: coven_threads_core::Channel,
}

pub(super) struct ApprovedProposalFinalization<'a> {
    pub(super) proposal_id: &'a str,
    pub(super) familiar_id: &'a str,
    pub(super) workspace: &'a Path,
    pub(super) weave_hash: &'a [u8],
    pub(super) approver: Option<&'a coven_threads_core::WriterId>,
    pub(super) apply_report: &'a ward::ApplyReport,
    pub(super) gated_targets: &'a [String],
    pub(super) approved_bytes: &'a BTreeMap<String, Vec<u8>>,
    pub(super) files_touched: &'a [String],
    pub(super) rationale: Option<&'a str>,
    pub(super) approval_path_label: &'a str,
    pub(super) window_close: Option<&'a coven_threads_core::ProposalWindowCloseAuditDetail>,
    pub(super) channel: coven_threads_core::Channel,
    pub(super) probe_summary: Option<&'a crate::ward_probes::ProbeSummary>,
    pub(super) decided_at: time::OffsetDateTime,
}

pub(super) fn finalize_approved_proposal(
    conn: &rusqlite::Connection,
    finalization: ApprovedProposalFinalization<'_>,
) -> Result<()> {
    store::durable_transaction(conn, || {
        crate::threads_gate::append_apply_audit_records_at(
            conn,
            Some(finalization.proposal_id),
            finalization.familiar_id,
            finalization.weave_hash,
            finalization.apply_report,
            finalization.channel,
            finalization.decided_at,
        )?;
        for target in finalization.gated_targets {
            let expected_bytes = finalization
                .approved_bytes
                .get(target)
                .with_context(|| format!("approved target {target} is missing staged contents"))?;
            crate::threads_gate::advance_surface_baseline_from_bytes(
                conn,
                finalization.familiar_id,
                finalization.workspace,
                target,
                expected_bytes,
            )?;
        }
        append_proposal_decision_audit_with_evidence(
            conn,
            ProposalDecisionAudit {
                event_type: coven_threads_core::AuditEventType::ProposalApproved,
                proposal_id: finalization.proposal_id,
                familiar_id: finalization.familiar_id,
                weave_hash: finalization.weave_hash,
                approver: finalization.approver,
                files_touched: finalization.files_touched,
                decision: "approved",
                approval_rationale: finalization.rationale,
                approval_path_label: finalization.approval_path_label,
                window_close: finalization.window_close,
                channel: finalization.channel,
            },
            finalization.probe_summary,
            None,
            finalization.decided_at,
        )?;
        Ok(())
    })
}

pub(super) fn append_proposal_decision_audit(
    conn: &rusqlite::Connection,
    audit: ProposalDecisionAudit<'_>,
    now: time::OffsetDateTime,
) -> Result<()> {
    append_proposal_decision_audit_with_evidence(conn, audit, None, None, now)
}

pub(super) fn append_proposal_decision_audit_with_evidence(
    conn: &rusqlite::Connection,
    audit: ProposalDecisionAudit<'_>,
    probe_summary: Option<&crate::ward_probes::ProbeSummary>,
    replacement: Option<&ProposalReplacementIntent>,
    now: time::OffsetDateTime,
) -> Result<()> {
    anyhow::ensure!(
        audit.event_type != coven_threads_core::AuditEventType::ProposalOutcomeUnresolved,
        "only the owner command writes an outcome-unknown close"
    );
    let terminal = matches!(
        audit.event_type,
        coven_threads_core::AuditEventType::ProposalApproved
            | coven_threads_core::AuditEventType::ProposalRejected
            | coven_threads_core::AuditEventType::ProposalVetoed
    );
    if terminal {
        anyhow::ensure!(
            proposal_terminal_event(conn, audit.proposal_id)?.is_none(),
            "proposal already has a terminal audit event"
        );
        let opened = proposal_window_opened(conn, audit.proposal_id)?;
        anyhow::ensure!(
            opened == audit.window_close.is_some(),
            if opened {
                "opened proposal window requires typed terminal close evidence"
            } else {
                "human proposal path must not fabricate window close evidence"
            }
        );
    }
    let files_touched = serde_json::to_string(audit.files_touched)?;
    let detail = match audit.event_type {
        coven_threads_core::AuditEventType::ProposalApproved => {
            let mut detail =
                serde_json::to_value(&coven_threads_core::ProposalApprovalAuditDetail {
                    approval_path_label: audit.approval_path_label.to_string(),
                    rationale: audit.approval_rationale.map(str::to_string),
                    window_close: audit.window_close.cloned(),
                })?;
            if let Some(probe_summary) = probe_summary {
                detail
                    .as_object_mut()
                    .expect("proposal approval detail is an object")
                    .insert("probeSummary".to_string(), json!(probe_summary));
            }
            if audit
                .approver
                .is_some_and(|actor| actor.as_str() == HISTORICAL_UNKNOWN_DECISION_ACTOR)
            {
                detail
                    .as_object_mut()
                    .expect("proposal approval detail is an object")
                    .insert(
                        "decisionOrigin".to_string(),
                        json!({"kind": "historical_unknown"}),
                    );
            }
            Some(serde_json::to_string(&detail)?)
        }
        coven_threads_core::AuditEventType::ProposalRejected
        | coven_threads_core::AuditEventType::ProposalVetoed => {
            let mut detail = audit.window_close.map(serde_json::to_value).transpose()?;
            if let (Some(detail), Some(replacement)) = (&mut detail, replacement) {
                detail["replacementProposalId"] = json!(replacement.proposal_id);
                detail["replacementProposalRevision"] = json!(replacement.proposal_revision);
            }
            detail.map(|value| value.to_string())
        }
        _ => None,
    };
    let now = now.format(&time::format_description::well_known::Rfc3339)?;
    let write = || {
        conn.execute(
            "INSERT INTO ward_audit (
            event_type, proposal_id, familiar_id, ward_version, ward_hash,
            tier, decision, approver, diff_hash, detail, files_touched,
            channel, thread_id, submitted_at, decided_at
        ) VALUES (?1, ?2, ?3, NULL, ?4, NULL, ?5, ?6, NULL, ?7, ?8, ?9, NULL, ?10, ?10)",
            rusqlite::params![
                audit.event_type.tag(),
                audit.proposal_id,
                audit.familiar_id,
                audit.weave_hash,
                audit.decision,
                audit.approver.map(|w| w.as_str().to_string()),
                detail,
                files_touched,
                format!("{:?}", audit.channel).to_lowercase(),
                now,
            ],
        )
        .context("appending proposal decision to ward_audit")?;
        if terminal {
            conn.execute(
                "DELETE FROM coven_window_replay WHERE proposal_id=?1",
                [audit.proposal_id],
            )?;
        }
        Ok(())
    };
    if terminal {
        store::durable_transaction(conn, write)
    } else {
        write()
    }
}

/// Serialize one Ward per-edit outcome for the `/familiars/{id}/edits` response.
pub(super) fn ward_change_json(change: &crate::ward::AppliedChange) -> Value {
    use crate::ward::{Disposition, Verdict};

    let disposition = match change.disposition {
        Disposition::Applied => "applied",
        Disposition::HeldForCoherence => "held",
        Disposition::Refused => "refused",
    };
    let verdict = match &change.decision.verdict {
        Verdict::Allow => json!({ "kind": "allow" }),
        Verdict::AllowWithLog => json!({ "kind": "allowWithLog" }),
        Verdict::RequiresCoherenceReview => json!({ "kind": "requiresCoherenceReview" }),
        Verdict::AuthorizedProtectedChange => json!({ "kind": "authorizedProtectedChange" }),
        Verdict::Blocked { reason } => {
            json!({ "kind": "blocked", "reason": reason.to_string() })
        }
    };
    let mut value = json!({
        "target": change.decision.target,
        "resolved": change.decision.resolved,
        "tier": u8::from(change.decision.tier),
        "verdict": verdict,
        "disposition": disposition,
    });
    if let Some(audit) = &change.audit {
        value["audit"] = serde_json::to_value(audit).unwrap_or(Value::Null);
    }
    value
}

#[cfg(feature = "threads-test-clock")]
pub(super) fn deterministic_threads_clock_response(
    coven_home: &Path,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let request: DeterministicThreadsClockRequest =
        match serde_json::from_str(body.unwrap_or_default()) {
            Ok(request) => request,
            Err(error) => {
                return api_error(
                    400,
                    "invalid_request",
                    &format!("Deterministic Threads clock request is invalid: {error}"),
                    None,
                );
            }
        };
    match crate::threads_clock::set_now(coven_home, &request.capability, request.now) {
        Ok(snapshot) => json_response(
            200,
            &json!({
                "ok": true,
                "now": snapshot.now.format(&time::format_description::well_known::Rfc3339)?,
                "source": snapshot.source.as_str(),
            }),
        ),
        Err(error) => map_deterministic_threads_clock_error(error),
    }
}

/// Owner-IPC control of the synthetic Ward power-loss fixture (#1640).
#[cfg(feature = "threads-test-clock")]
pub(super) fn ward_power_loss_fixture_response(
    coven_home: &Path,
    body: Option<&str>,
) -> Result<ApiResponse> {
    use crate::ward_power_loss_fixture as fixture;
    let request: fixture::ControlRequest = match serde_json::from_str(body.unwrap_or_default()) {
        Ok(request) => request,
        Err(error) => {
            return api_error(
                400,
                "invalid_request",
                &format!("Synthetic Ward power-loss request is invalid: {error}"),
                None,
            );
        }
    };
    match fixture::control(coven_home, &request) {
        Ok(report) => json_response(200, &json!({ "ok": true, "report": report })),
        Err(error) if error.is::<fixture::InactiveFixture>() => api_error(
            409,
            "ward_power_loss_fixture_inactive",
            "The synthetic Ward power-loss fixture is not active for this daemon.",
            None,
        ),
        Err(error) if error.is::<fixture::InvalidFixtureCapability>() => api_error(
            403,
            "ward_power_loss_fixture_forbidden",
            "The synthetic Ward power-loss capability was rejected.",
            None,
        ),
        Err(error) if error.is::<fixture::FixtureNotQuiescent>() => api_error(
            503,
            "ward_power_loss_fixture_not_quiescent",
            &format!("{error}"),
            None,
        ),
        Err(error) => api_error(
            500,
            "ward_power_loss_fixture_failed",
            &format!("{error:#}"),
            None,
        ),
    }
}

#[cfg(feature = "threads-test-clock")]
pub(super) fn deterministic_threads_tick_response(
    coven_home: &Path,
    body: Option<&str>,
) -> Result<ApiResponse> {
    use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
    let request: DeterministicThreadsTickRequest =
        match serde_json::from_str(body.unwrap_or_default()) {
            Ok(request) => request,
            Err(error) => {
                return api_error(
                    400,
                    "invalid_request",
                    &format!("Deterministic Threads scheduler tick request is invalid: {error}"),
                    None,
                );
            }
        };
    let workers = request.workers.unwrap_or(1);
    if !matches!(workers, 1 | 2) {
        return api_error(
            400,
            "invalid_request",
            "Deterministic Threads ticks support one or two recovery workers.",
            None,
        );
    }
    checkpoint(Phase::TickLockWait);
    let _clock_guard = crate::threads_clock::fixture_control_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("deterministic Threads clock lock is poisoned"))?;
    checkpoint(Phase::TickLockAcquired);
    match crate::threads_clock::authorize_fixture(coven_home, &request.capability) {
        Ok(snapshot) => {
            checkpoint(Phase::TickAuthorized);
            let worker_results = if workers == 2 {
                std::thread::scope(|scope| -> Result<Vec<usize>> {
                    let first = scope.spawn(|| process_due_threads_proposals(coven_home));
                    let second = scope.spawn(|| process_due_threads_proposals(coven_home));
                    let first = first.join();
                    let second = second.join();
                    Ok(vec![
                        first.map_err(|_| {
                            anyhow::anyhow!("first Threads recovery worker panicked")
                        })??,
                        second.map_err(|_| {
                            anyhow::anyhow!("second Threads recovery worker panicked")
                        })??,
                    ])
                })?
            } else {
                vec![process_due_threads_proposals(coven_home)?]
            };
            checkpoint(Phase::TickWorkersReady);
            let mut body = json!({
                "ok": true,
                "processed": worker_results.iter().sum::<usize>(),
                "now": snapshot.now.format(&time::format_description::well_known::Rfc3339)?,
                "source": snapshot.source.as_str(),
            });
            if workers == 2 {
                body["workerResults"] = json!(worker_results);
            }
            json_response(200, &body)
        }
        Err(error) => map_deterministic_threads_clock_error(error),
    }
}

#[cfg(feature = "threads-test-clock")]
pub(super) fn map_deterministic_threads_clock_error(error: anyhow::Error) -> Result<ApiResponse> {
    if error
        .downcast_ref::<crate::threads_clock::InactiveFixture>()
        .is_some()
    {
        return api_error(
            404,
            "not_found",
            "Deterministic Threads clock control is inactive for this Coven home.",
            None,
        );
    }
    if error
        .downcast_ref::<crate::threads_clock::InvalidFixtureCapability>()
        .is_some()
    {
        return api_error(
            403,
            "transport_forbidden",
            "Deterministic Threads clock control rejected the supplied fixture capability.",
            Some(json!({ "requiredAuthority": "synthetic_fixture_capability" })),
        );
    }
    if let Some(non_monotonic) =
        error.downcast_ref::<crate::threads_clock::NonMonotonicFixtureTime>()
    {
        return api_error(
            409,
            "threads_test_clock_not_monotonic",
            &non_monotonic.to_string(),
            Some(json!({
                "current": non_monotonic.current.format(&time::format_description::well_known::Rfc3339)?,
                "requested": non_monotonic.requested.format(&time::format_description::well_known::Rfc3339)?,
            })),
        );
    }
    api_error(
        409,
        "threads_test_clock_invalid",
        "Deterministic Threads clock fixture is invalid.",
        Some(json!({ "error": error.to_string() })),
    )
}
