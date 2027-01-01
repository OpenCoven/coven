use super::*;

/// Lowercase hex of raw hash bytes for API payloads.
pub(super) fn hex_string(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `GET /api/v1/threads/proposals[/:id]` — the pending-proposal read surface
/// (Gate 3 PR 3, `docs/design/ward-gate3-coherence.md` G3.3).
///
/// Lists what is waiting at `~/.coven/pending/` for the principal: both
/// authority-lane (Tier-0 `DegradeToProposal`) and coherence-lane (Tier-1
/// hold) proposals, distinguished by `reviewKind` (absent in a staged file ⇒
/// `authority`). A missing directory is an empty list; an unreadable or
/// corrupt pending file is reported once as a `degraded` entry and quarantined
/// rather than aborting the fleet read. List calls parse at most 64 entries in
/// stable filename/cursor order; detail calls parse only the addressed file.
pub(super) fn quarantine_degraded_proposal(
    coven_home: &Path,
    path: &Path,
    file_name: &str,
    reason: &'static str,
) -> Value {
    let quarantined = match crate::proposal_store::quarantine(coven_home, path, "invalid") {
        Ok(Some(destination)) => {
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads proposals: quarantined invalid pending file {} at {}",
                    path.display(),
                    destination.display()
                ),
            );
            true
        }
        Ok(None) => false,
        Err(error) => {
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads proposals: failed to quarantine invalid pending file {}: {error:#}",
                    path.display()
                ),
            );
            false
        }
    };
    json!({
        "degraded": {
            "file": file_name,
            "reason": reason,
            "quarantined": quarantined,
        },
    })
}

pub(super) fn threads_proposals_response(
    coven_home: &Path,
    id: Option<&str>,
    query: Option<&str>,
) -> Result<ApiResponse> {
    const DEFAULT_LIMIT: usize = crate::proposal_store::MAX_PENDING_PROPOSALS;
    const MAX_LIMIT: usize = crate::proposal_store::MAX_PENDING_PROPOSALS;

    let (requested_limit, requested_cursor) = if id.is_some() {
        (1, None)
    } else {
        let limit = match query.and_then(|query| query_param(query, "limit")) {
            Some(raw) => match raw.parse::<usize>() {
                Ok(limit) if (1..=MAX_LIMIT).contains(&limit) => limit,
                _ => {
                    return api_error(
                        400,
                        "invalid_request",
                        "Query parameter `limit` must be between 1 and 64.",
                        Some(json!({ "limit": raw, "maxLimit": MAX_LIMIT })),
                    )
                }
            },
            None => DEFAULT_LIMIT,
        };
        let cursor = match query.and_then(|query| decoded_query_param(query, "cursor")) {
            Some(encoded) => {
                let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(encoded.as_bytes())
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                match decoded {
                    Some(cursor)
                        if !cursor.is_empty()
                            && cursor.len() <= 255
                            && !cursor.contains(['/', '\\'])
                            && cursor.ends_with(".json") =>
                    {
                        Some(cursor)
                    }
                    _ => {
                        return api_error(
                            400,
                            "invalid_request",
                            "Query parameter `cursor` is not a valid proposal-list cursor.",
                            None,
                        )
                    }
                }
            }
            None => None,
        };
        (limit, cursor)
    };

    let pending_dir = coven_home.join("pending");
    let recovery_store = store_path(coven_home);
    let conn = recovery_store
        .try_exists()?
        .then(|| store::open_store(&recovery_store))
        .transpose()?;
    if let Some(conn) = &conn {
        // Ordinary inspection of a live proposal must not wait behind a
        // decision. Recheck all evidence under the write lock only on loss.
        if !window_recovery::missing_windows(coven_home, conn, id)?.is_empty() {
            let _guard = ward_write_audit_lock()
                .lock()
                .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
            window_recovery::restore_for_review(coven_home, conn, id)?;
        }
    }
    crate::proposal_store::reconcile_invalid_active_names(coven_home)?;
    let entries = match fs::read_dir(&pending_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return match id {
                None => json_response(
                    200,
                    &json!({
                        "proposals": [],
                        "limit": requested_limit,
                        "hasMore": false,
                        "nextCursor": Value::Null,
                    }),
                ),
                Some(id) => api_error(
                    404,
                    "proposal_not_found",
                    "No pending proposal with that id.",
                    Some(json!({ "id": id })),
                ),
            }
        }
        Err(err) => return Err(err).with_context(|| format!("reading {}", pending_dir.display())),
    };

    let (paths, limit, has_more, next_cursor): (Vec<PathBuf>, usize, bool, Option<String>) =
        if let Some(id) = id {
            let proposal_id =
                Uuid::parse_str(id).context("validated proposal id stopped parsing")?;
            (
                find_pending_proposal(coven_home, proposal_id)?
                    .into_iter()
                    .collect(),
                1,
                false,
                None,
            )
        } else {
            let mut candidates = BTreeMap::new();
            let candidate_cap = requested_limit.saturating_add(1);
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let Some(file_name) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if !crate::proposal_store::is_pending_proposal_file(&file_name) {
                    continue;
                }
                if requested_cursor
                    .as_ref()
                    .is_some_and(|cursor| file_name.as_str() <= cursor.as_str())
                {
                    continue;
                }
                candidates.insert(file_name, path);
                if candidates.len() > candidate_cap {
                    candidates.pop_last();
                }
            }
            let has_more = candidates.len() > requested_limit;
            if has_more {
                candidates.pop_last();
            }
            let next_cursor = has_more
                .then(|| candidates.last_key_value().map(|(name, _)| name))
                .flatten()
                .map(|name| {
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(name.as_bytes())
                });
            (
                candidates.into_values().collect(),
                requested_limit,
                has_more,
                next_cursor,
            )
        };

    let mut proposals = Vec::new();
    for path in paths {
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(raw) = read_pending_proposal_file(&path).ok() else {
            proposals.push(quarantine_degraded_proposal(
                coven_home,
                &path,
                &file_name,
                "proposal-unparseable",
            ));
            continue;
        };
        let Some(document) = ProposalEnvelopeDocument::parse_preflighted(&raw).ok() else {
            proposals.push(quarantine_degraded_proposal(
                coven_home,
                &path,
                &file_name,
                "proposal-unparseable",
            ));
            continue;
        };
        drop(raw);
        let (mut probes, mut probe_evidence_degraded) = match document.probes.as_deref() {
            Some(value) => {
                match serde_json::from_str::<Vec<crate::ward_probes::SurfaceProbeReport>>(
                    value.get(),
                ) {
                    Ok(probes) => (Some(probes), None),
                    Err(_) => (None, Some("proposal-probes-unparseable")),
                }
            }
            None => (None, None),
        };
        let scheduled = document.scheduled();
        let proposal = document.pending();
        let Some(familiar_id) = human_familiar_id_for_weave(coven_home, proposal.familiar_id)?
        else {
            // A proposal whose familiar vanished from familiars.toml cannot
            // be decided; degrade it instead of emitting familiarId: null.
            proposals.push(json!({
                "degraded": { "file": file_name, "reason": "proposal-familiar-missing" },
            }));
            continue;
        };
        if let Some(reports) = probes.as_deref() {
            let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
            let validation = match ward::WardConfig::load(&workspace) {
                Ok(Some(config)) => crate::ward_probes::validate_staged_reports(
                    &workspace, &config, proposal, reports,
                ),
                Ok(None) | Err(_) => crate::ward_probes::ProbeEvidenceValidation::Inconsistent,
            };
            match validation {
                crate::ward_probes::ProbeEvidenceValidation::Valid => {}
                crate::ward_probes::ProbeEvidenceValidation::Stale => {
                    probes = None;
                    probe_evidence_degraded = Some("proposal-probes-stale");
                }
                crate::ward_probes::ProbeEvidenceValidation::Inconsistent => {
                    probes = None;
                    probe_evidence_degraded = Some("proposal-probes-inconsistent");
                }
            }
        }
        let targets: Vec<String> = proposal
            .edits
            .iter()
            .map(|edit| edit.surface.as_str().to_string())
            .collect();
        let probe_summary = probes
            .as_deref()
            .map(crate::ward_probes::ProbeSummary::from_reports)
            .unwrap_or_else(|| crate::ward_probes::ProbeSummary::unscored_targets(targets.len()));
        let format = time::format_description::well_known::Rfc3339;
        let mut view = json!({
            "proposalId": proposal.id.0.to_string(),
            "familiarId": familiar_id,
            "familiarUuid": proposal.familiar_id.0.to_string(),
            "writer": proposal.writer.as_str(),
            "stagedAt": proposal.staged_at.format(&format).ok(),
            "targets": targets,
            "proposalRevision": document.revision()?,
            "probeSummary": probe_summary,
        });
        if let Some(conn) = &conn {
            if window_recovery::publication_unconfirmed(conn, &proposal.id.to_string())? {
                view["automaticSettlementBlockedReason"] = json!("restore-publication-unconfirmed");
            } else if window_recovery::visibility_interrupted(conn, &proposal.id.to_string())? {
                view["automaticSettlementBlockedReason"] =
                    json!("proposal-window-visibility-interrupted");
            }
        }
        if let Some(reason) = probe_evidence_degraded {
            view.as_object_mut()
                .expect("proposal view is always a JSON object")
                .insert(
                    "probeEvidenceDegraded".to_string(),
                    json!({ "reason": reason }),
                );
        }
        if id.is_some() {
            view.as_object_mut()
                .expect("proposal view is always a JSON object")
                .insert("probes".to_string(), json!(probes.unwrap_or_default()));
        }
        if let Some(scheduled) = &scheduled {
            let approval_path = coven_threads_core::ApprovalPathWireEnvelope::from_classification(
                scheduled.classification(),
                Some(proposal.staged_at),
            )
            .map_err(anyhow::Error::msg)
            .context("building approval path wire envelope")?;
            let affected_regions: Vec<&str> = scheduled
                .classification()
                .affected_regions
                .iter()
                .map(coven_threads_core::SurfaceRegionId::as_str)
                .collect();
            let view = view
                .as_object_mut()
                .expect("proposal view is always a JSON object");
            view.insert(
                "approvalPath".to_string(),
                serde_json::to_value(approval_path)?,
            );
            let lifecycle = serde_json::to_value(scheduled.lifecycle())?;
            view.insert(
                "lifecycle".to_string(),
                lifecycle.get("state").cloned().unwrap_or(Value::Null),
            );
            if let Some(reason) = lifecycle.get("reason") {
                view.insert("blockedReason".to_string(), reason.clone());
            }
            view.insert(
                "earliestClose".to_string(),
                json!(scheduled
                    .earliest_close()
                    .and_then(|value| value.format(&format).ok())),
            );
            view.insert("affectedRegions".to_string(), json!(affected_regions));
        } else {
            let review_kind = document.review_kind.as_deref().unwrap_or("authority");
            view.as_object_mut()
                .expect("proposal view is always a JSON object")
                .insert("reviewKind".to_string(), json!(review_kind));
        }
        proposals.push(view);
    }

    match id {
        None => json_response(
            200,
            &json!({
                "proposals": proposals,
                "limit": limit,
                "hasMore": has_more,
                "nextCursor": next_cursor,
            }),
        ),
        Some(id) => match proposals
            .into_iter()
            .find(|proposal| proposal["proposalId"] == id)
        {
            Some(proposal) => json_response(200, &json!({ "proposal": proposal })),
            None => api_error(
                404,
                "proposal_not_found",
                "No pending proposal with that id.",
                Some(json!({ "id": id })),
            ),
        },
    }
}

pub(super) fn threads_weaves_response(
    coven_home: &Path,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let entries = with_read_store(pool, coven_home, |conn| {
        let mut entries = Vec::new();
        for familiar in crate::cockpit_sources::read_familiars(coven_home)? {
            let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar.id);
            let config = match ward::WardConfig::load(&workspace) {
                Ok(Some(config)) => config,
                Ok(None) => continue,
                Err(error) => {
                    let message = format!(
                        "threads/weaves: skipping familiar {} because ward config failed to load: {error:#}",
                        familiar.id
                    );
                    eprintln!("coven daemon: {message}");
                    crate::daemon::append_daemon_recovery_log(coven_home, &message);
                    entries.push(json!({
                        "degraded": {
                            "familiarId": familiar.id,
                            "reason": DEGRADED_WARD_CONFIG_UNPARSEABLE,
                            "error": sanitize_ward_config_error(&error, &workspace),
                        }
                    }));
                    continue;
                }
            };
            let state = crate::threads_gate::build_weave_state(
                conn,
                &familiar.id,
                &workspace,
                &config,
                &[],
                false,
            )?;
            let coherence = state.weave.coherence();
            let mut weave = serde_json::to_value(state.weave.to_record())
                .context("serializing weave record for Cave threads response")?;
            if let Some(obj) = weave.as_object_mut() {
                obj.insert("familiar_id".to_string(), json!(familiar.id));
            }
            entries.push(json!({ "weave": weave, "coherence": coherence }));
        }
        Ok(entries)
    })?;
    json_response(200, &entries)
}

pub(super) fn sanitize_ward_config_error(error: &anyhow::Error, workspace: &Path) -> String {
    let ward_path = workspace.join(ward::WARD_CONFIG_FILE);
    let mut sanitized = format!("{error:#}");
    let ward_path_display = ward_path.display().to_string();
    if !ward_path_display.is_empty() {
        sanitized = sanitized.replace(&ward_path_display, ward::WARD_CONFIG_FILE);
    }
    let workspace_display = workspace.display().to_string();
    if !workspace_display.is_empty() {
        sanitized = sanitized.replace(&workspace_display, ".");
    }
    sanitized.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) struct ProposalDecisionSemantics {
    pub(super) rejection_event: coven_threads_core::AuditEventType,
    pub(super) rejection_decision: &'static str,
    pub(super) approval_path_label: String,
    pub(super) window_close: Option<coven_threads_core::ProposalWindowCloseAuditDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProposalReplacementIntent {
    pub(super) proposal_id: Uuid,
    pub(super) proposal_revision: String,
}

pub(super) fn proposal_decision_semantics(
    scheduled: Option<&crate::proposal_scheduler::ScheduledProposal>,
    decision: &str,
    note: Option<&str>,
    now: time::OffsetDateTime,
    expired: bool,
    superseded: bool,
    owner_replacing_restored_window: bool,
) -> std::result::Result<ProposalDecisionSemantics, &'static str> {
    if expired {
        if decision != "reject" {
            return Err("proposal-expiry-decision-invalid");
        }
        let window_close = scheduled
            .filter(|proposal| proposal.veto_deadline().is_some())
            .map(|_| coven_threads_core::ProposalWindowCloseAuditDetail {
                reason: coven_threads_core::WindowCloseReason::RevalidationFailed,
                replay_hash_matched: Some(false),
                rationale: note.map(str::to_string),
            });
        return Ok(ProposalDecisionSemantics {
            rejection_event: coven_threads_core::AuditEventType::ProposalRejected,
            rejection_decision: if window_close.is_some() {
                coven_threads_core::WindowCloseReason::RevalidationFailed.tag()
            } else {
                "expired"
            },
            approval_path_label: scheduled
                .map(|proposal| {
                    proposal
                        .classification()
                        .approval_path
                        .display_label()
                        .to_string()
                })
                .unwrap_or_else(|| "human_review".to_string()),
            window_close,
        });
    }
    let Some(scheduled) = scheduled else {
        return Ok(ProposalDecisionSemantics {
            rejection_event: coven_threads_core::AuditEventType::ProposalRejected,
            rejection_decision: "rejected",
            approval_path_label: "human_review".to_string(),
            window_close: None,
        });
    };
    let path = &scheduled.classification().approval_path;
    let approval_path_label = path.display_label().to_string();
    match (decision, path) {
        ("approve", coven_threads_core::ApprovalPath::HumanApproval) => {}
        ("approve", coven_threads_core::ApprovalPath::HumanApprovalWithRationale) => {
            if note.is_none_or(|note| note.trim().is_empty()) {
                return Err("proposal-rationale-required");
            }
        }
        (
            "approve",
            coven_threads_core::ApprovalPath::AutoRegression { veto: Some(_) }
            | coven_threads_core::ApprovalPath::FamiliarCoherence { .. },
        ) => {
            if scheduled.earliest_close().is_some_and(|close| now < close) {
                return Err("proposal-minimum-visibility-open");
            }
            if scheduled
                .veto_deadline()
                .is_some_and(|deadline| now < deadline)
            {
                return Err("proposal-veto-window-open");
            }
        }
        ("approve", coven_threads_core::ApprovalPath::AutoRegression { veto: None }) => {}
        (
            "reject",
            coven_threads_core::ApprovalPath::AutoRegression { veto: Some(_) }
            | coven_threads_core::ApprovalPath::FamiliarCoherence { .. },
        ) => {
            if !(superseded && owner_replacing_restored_window)
                && scheduled
                    .veto_deadline()
                    .is_some_and(|deadline| now >= deadline)
            {
                return Err("proposal-veto-window-closed");
            }
            return Ok(ProposalDecisionSemantics {
                rejection_event: if superseded {
                    coven_threads_core::AuditEventType::ProposalRejected
                } else {
                    coven_threads_core::AuditEventType::ProposalVetoed
                },
                rejection_decision: if superseded { "superseded" } else { "vetoed" },
                approval_path_label,
                window_close: Some(coven_threads_core::ProposalWindowCloseAuditDetail {
                    reason: if superseded {
                        coven_threads_core::WindowCloseReason::Superseded
                    } else {
                        coven_threads_core::WindowCloseReason::Vetoed
                    },
                    replay_hash_matched: None,
                    rationale: note.map(str::to_string),
                }),
            });
        }
        (
            "reject",
            coven_threads_core::ApprovalPath::HumanApproval
            | coven_threads_core::ApprovalPath::HumanApprovalWithRationale,
        ) => {
            return Ok(ProposalDecisionSemantics {
                rejection_event: coven_threads_core::AuditEventType::ProposalRejected,
                rejection_decision: "rejected",
                approval_path_label,
                window_close: None,
            });
        }
        ("reject", coven_threads_core::ApprovalPath::AutoRegression { veto: None }) => {
            return Err("proposal-not-human-decidable");
        }
        _ => return Err("proposal-decision-invalid"),
    }

    let window_close =
        scheduled
            .veto_deadline()
            .map(|_| coven_threads_core::ProposalWindowCloseAuditDetail {
                reason: coven_threads_core::WindowCloseReason::Applied,
                replay_hash_matched: Some(true),
                rationale: note.map(str::to_string),
            });
    Ok(ProposalDecisionSemantics {
        rejection_event: coven_threads_core::AuditEventType::ProposalRejected,
        rejection_decision: "rejected",
        approval_path_label,
        window_close,
    })
}

pub(super) fn scheduled_rejection_window_close(
    scheduled: Option<&crate::proposal_scheduler::ScheduledProposal>,
    reason: coven_threads_core::WindowCloseReason,
    replay_hash_matched: Option<bool>,
    rationale: Option<&str>,
) -> Option<coven_threads_core::ProposalWindowCloseAuditDetail> {
    scheduled
        .filter(|proposal| proposal.veto_deadline().is_some())
        .map(|_| coven_threads_core::ProposalWindowCloseAuditDetail {
            reason,
            replay_hash_matched,
            rationale: rationale.map(str::to_string),
        })
}

pub(super) fn revalidate_scheduled_materialized_before(
    workspace: &Path,
    scheduled: &crate::proposal_scheduler::ScheduledProposal,
) -> std::result::Result<(), &'static str> {
    for surface in scheduled.materialized_diff().surfaces() {
        match surface.before.as_deref() {
            Some(expected_before) => {
                let current = crate::threads_gate::read_surface_if_exists(
                    workspace,
                    surface.surface.as_str(),
                )
                .map_err(|_| "proposal-evidence-replay-failed")?;
                if current.as_deref() != Some(expected_before) {
                    return Err("proposal-evidence-diverged");
                }
            }
            None => {
                let current = crate::threads_gate::read_surface_if_exists(
                    workspace,
                    surface.surface.as_str(),
                )
                .map_err(|_| "proposal-evidence-replay-failed")?;
                if current.is_some() {
                    return Err("proposal-evidence-diverged");
                }
            }
        }
    }
    Ok(())
}

pub(super) fn revalidate_scheduled_approval_policy(
    config: &ward::WardConfig,
    scheduled: &crate::proposal_scheduler::ScheduledProposal,
) -> std::result::Result<(), &'static str> {
    let classification = scheduled.classification();
    let bindings = config
        .compiled_approval_tiers()
        .map_err(|_| "proposal-live-approval-policy-invalid")?;
    if classification.affected_regions.is_empty() {
        return if bindings.is_none() {
            Ok(())
        } else {
            Err("proposal-live-approval-policy-changed")
        };
    }
    let bindings = bindings.ok_or("proposal-live-approval-policy-missing")?;
    let mut live_path: Option<coven_threads_core::ApprovalPath> = None;
    for region in &classification.affected_regions {
        let path = bindings
            .approval_path_for(region)
            .cloned()
            .ok_or("proposal-live-region-unbound")?;
        live_path = Some(match live_path {
            Some(existing) => existing.highest(path),
            None => path,
        });
    }
    if live_path.as_ref() != Some(&classification.approval_path) {
        return Err("proposal-live-approval-policy-changed");
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn proposal_revision(authority_value: &Value) -> Result<String> {
    let bytes =
        serde_json::to_vec(authority_value).context("serializing proposal revision authority")?;
    parse_proposal_envelope(&bytes)?.revision()
}

pub(super) fn ward_tier_number(tier: ward::Tier) -> u8 {
    match tier {
        ward::Tier::Protected => 0,
        ward::Tier::Reviewed => 1,
        ward::Tier::Logged => 2,
        ward::Tier::Free => 3,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingReviewKind {
    Authority,
    Coherence,
}

impl PendingReviewKind {
    pub(super) fn from_stored_value(value: Option<&str>) -> Option<Self> {
        match value {
            None | Some("authority") => Some(Self::Authority),
            Some("coherence") => Some(Self::Coherence),
            Some(_) => None,
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Authority => "authority",
            Self::Coherence => "coherence",
        }
    }
}

pub(super) struct CoherenceDecisionEvidence {
    pub(super) validation: crate::ward_probes::ProbeEvidenceValidation,
    pub(super) summary: crate::ward_probes::ProbeSummary,
    pub(super) reports: Option<Vec<crate::ward_probes::SurfaceProbeReport>>,
    pub(super) degraded_reason: Option<&'static str>,
}

pub(super) fn coherence_decision_evidence(
    probes_value: Option<&serde_json::value::RawValue>,
    workspace: &Path,
    config: &ward::WardConfig,
    pending: &coven_threads_core::PendingProposal,
) -> CoherenceDecisionEvidence {
    let targets = pending.edits.len();
    let reports = probes_value
        .map(|raw| serde_json::from_str::<Vec<crate::ward_probes::SurfaceProbeReport>>(raw.get()))
        .transpose();
    let Ok(Some(reports)) = reports else {
        return CoherenceDecisionEvidence {
            validation: crate::ward_probes::ProbeEvidenceValidation::Inconsistent,
            summary: crate::ward_probes::ProbeSummary::unscored_targets(targets),
            reports: None,
            degraded_reason: Some(if probes_value.is_some() {
                "proposal-probes-unparseable"
            } else {
                "proposal-probes-missing"
            }),
        };
    };
    let revalidated =
        crate::ward_probes::revalidate_staged_reports(workspace, config, pending, &reports);
    match (revalidated.validation, revalidated.current) {
        (crate::ward_probes::ProbeEvidenceValidation::Valid, Some(current)) => {
            let summary = crate::ward_probes::ProbeSummary::from_reports(&current);
            CoherenceDecisionEvidence {
                validation: revalidated.validation,
                summary,
                reports: Some(current),
                degraded_reason: None,
            }
        }
        (crate::ward_probes::ProbeEvidenceValidation::Valid, None)
        | (crate::ward_probes::ProbeEvidenceValidation::Inconsistent, _) => {
            CoherenceDecisionEvidence {
                validation: crate::ward_probes::ProbeEvidenceValidation::Inconsistent,
                summary: crate::ward_probes::ProbeSummary::unscored_targets(targets),
                reports: None,
                degraded_reason: Some("proposal-probes-inconsistent"),
            }
        }
        (crate::ward_probes::ProbeEvidenceValidation::Stale, _) => CoherenceDecisionEvidence {
            validation: revalidated.validation,
            summary: crate::ward_probes::ProbeSummary::unscored_targets(targets),
            reports: None,
            degraded_reason: Some("proposal-probes-stale"),
        },
    }
}

#[cfg(test)]
pub(super) fn parse_proposal_envelope(raw: &[u8]) -> Result<ProposalEnvelopeDocument> {
    validate_proposal_envelope_preflight(raw)?;
    ProposalEnvelopeDocument::parse_preflighted(raw)
}

pub(super) fn read_bounded_proposal_file(path: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(path)
        .with_context(|| format!("opening proposal envelope {}", path.display()))?;
    let observed_bytes = file
        .metadata()
        .with_context(|| format!("reading proposal metadata {}", path.display()))?
        .len();
    if observed_bytes > PROPOSAL_ENVELOPE_MAX_BYTES {
        return Err(ward::WardEditBudgetFailure::ProposalEnvelopeBytes {
            attempted_bytes: observed_bytes,
            max_bytes: PROPOSAL_ENVELOPE_MAX_BYTES,
        }
        .into());
    }
    let mut raw = Vec::with_capacity(usize::try_from(observed_bytes).unwrap_or(0));
    file.take(PROPOSAL_ENVELOPE_MAX_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .with_context(|| format!("reading proposal envelope {}", path.display()))?;
    let attempted_bytes = u64::try_from(raw.len()).unwrap_or(u64::MAX);
    if attempted_bytes > PROPOSAL_ENVELOPE_MAX_BYTES {
        return Err(ward::WardEditBudgetFailure::ProposalEnvelopeBytes {
            attempted_bytes,
            max_bytes: PROPOSAL_ENVELOPE_MAX_BYTES,
        }
        .into());
    }
    Ok(raw)
}

pub(super) fn read_and_preflight_proposal_file(path: &Path) -> Result<Vec<u8>> {
    let raw = read_bounded_proposal_file(path)?;
    validate_proposal_envelope_preflight(&raw)?;
    Ok(raw)
}

#[cfg(test)]
pub(super) fn staged_contents_value_len(contents: &Value) -> Result<u64> {
    let encoding = contents
        .get("encoding")
        .and_then(Value::as_str)
        .context("staged contents are missing string encoding")?;
    let data = contents
        .get("data")
        .and_then(Value::as_str)
        .context("staged contents are missing string data")?;
    ward::staged_contents_decoded_len(encoding, data)
}

#[cfg(test)]
pub(super) fn validate_pending_value_edit_budget(
    raw_value: &Value,
) -> Result<ward::WardEditBudget> {
    let pending = raw_value.get("pending").unwrap_or(raw_value);
    let edits = pending
        .get("edits")
        .and_then(Value::as_array)
        .context("pending proposal edits are not an array")?;
    let mut budget = ward::WardEditBudget::for_edit_count(edits.len())?;
    let mut pending_after = BTreeMap::new();
    for edit in edits {
        let contents = edit
            .get("contents")
            .context("pending proposal edit is missing contents")?;
        budget.reserve_retained_content(staged_contents_value_len(contents)?)?;
        let surface = edit
            .get("surface")
            .and_then(Value::as_str)
            .context("pending proposal edit is missing string surface")?;
        let staged: coven_threads_core::StagedContents =
            serde_json::from_value(contents.clone()).context("decoding pending staged contents")?;
        let after = staged.to_bytes().map_err(anyhow::Error::msg)?;
        if pending_after.insert(surface.to_string(), after).is_some() {
            anyhow::bail!("pending proposal contains duplicate surface {surface}");
        }
    }

    let mut materialized_budget = budget;
    if let Some(surfaces) = raw_value
        .pointer("/materialized_diff/surfaces")
        .and_then(Value::as_array)
    {
        ward::WardEditBudget::for_edit_count(surfaces.len())?;
        let mut after_budget = ward::WardEditBudget::for_edit_count(surfaces.len())?;
        let mut materialized_after = BTreeMap::new();
        for surface in surfaces {
            let name = surface
                .get("surface")
                .and_then(Value::as_str)
                .context("materialized surface is missing string surface")?;
            if let Some(before) = surface.get("before").filter(|value| !value.is_null()) {
                let before: Vec<u8> = serde_json::from_value(before.clone())
                    .context("materialized before-image is not a byte array")?;
                materialized_budget
                    .reserve_retained_content(u64::try_from(before.len()).unwrap_or(u64::MAX))?;
            }
            let after = surface
                .get("after")
                .filter(|value| !value.is_null())
                .context("materialized surface is missing after contents")?;
            let after: Vec<u8> = serde_json::from_value(after.clone())
                .context("materialized after-image is not a byte array")?;
            after_budget
                .reserve_retained_content(u64::try_from(after.len()).unwrap_or(u64::MAX))?;
            if materialized_after.insert(name.to_string(), after).is_some() {
                anyhow::bail!("materialized diff contains duplicate surface {name}");
            }
        }
        if pending_after != materialized_after {
            anyhow::bail!("pending edits do not match the materialized diff");
        }
    }

    let mut recovery_budget = budget;
    let before_images = raw_value
        .pointer("/decisionState/beforeImages")
        .and_then(Value::as_array);
    if let Some(before_images) = before_images {
        ward::WardEditBudget::for_edit_count(before_images.len())?;
        for before in before_images {
            if let Some(contents) = before.get("contents").filter(|value| !value.is_null()) {
                recovery_budget.reserve_retained_content(staged_contents_value_len(contents)?)?;
            }
        }
    }

    if let Some(evidence) = raw_value.get("region_evidence").and_then(Value::as_array) {
        let mut replay_budget = ward::WardEditBudget::for_edit_count(evidence.len())?;
        for item in evidence {
            if let Some(replay) = item.get("replay_bytes").filter(|value| !value.is_null()) {
                let replay: Vec<u8> = serde_json::from_value(replay.clone())
                    .context("region replay evidence is not a byte array")?;
                replay_budget
                    .reserve_retained_content(u64::try_from(replay.len()).unwrap_or(u64::MAX))?;
            }
        }
    }

    Ok(if before_images.is_some() {
        recovery_budget
    } else if raw_value.get("materialized_diff").is_some() {
        materialized_budget
    } else {
        budget
    })
}

pub(crate) fn decide_threads_proposal(
    coven_home: &Path,
    proposal_id: &str,
    decision: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    decide_threads_proposal_inner(
        coven_home,
        proposal_id,
        decision,
        body,
        true,
        false,
        Some(OWNER_LOCAL_DECISION_ACTOR),
    )
}

pub(super) fn decide_threads_proposal_automatic(
    coven_home: &Path,
    proposal_id: &str,
    decision: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
    checkpoint(Phase::SchedulerDecisionBegin);
    let response =
        decide_threads_proposal_inner(coven_home, proposal_id, decision, body, false, false, None);
    checkpoint(Phase::SchedulerDecisionReturned);
    response
}

pub(super) fn expire_threads_proposal(coven_home: &Path, proposal_id: &str) -> Result<ApiResponse> {
    decide_threads_proposal_inner(coven_home, proposal_id, "reject", None, false, true, None)
}

pub(super) fn scheduler_response_completed(response: &ApiResponse, path: &Path) -> bool {
    if response.status == 200 {
        return true;
    }
    !path.exists()
        && serde_json::from_str::<Value>(&response.body)
            .ok()
            .and_then(|body| body.get("terminal").and_then(Value::as_bool))
            == Some(true)
}

pub(super) fn proposal_retention_expired(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
    now: time::OffsetDateTime,
) -> Result<bool> {
    if bound_proposal_expiry_transition(coven_home, conn, document)?.is_some() {
        return Ok(true);
    }
    if document.scheduled().is_none() {
        match validate_legacy_submission_document(conn, document) {
            Ok(()) => {}
            Err(error)
                if invalid_scheduled_submission_authority(&error)
                    || error.is::<HistoricalDecisionReviewRequired>() =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
    }
    match rejection_only_submission_proof(coven_home, conn, document) {
        Ok(Some(_)) => return Ok(false),
        Ok(None) => {}
        Err(error) if invalid_scheduled_submission_authority(&error) => {
            // Let the receipt gate quarantine corrupt evidence without first
            // replacing its original request with a new expiry decision.
            return Ok(false);
        }
        Err(error) => return Err(error),
    }
    if document
        .scheduled()
        .is_some_and(|proposal| proposal.veto_deadline().is_some())
    {
        return Ok(false);
    }
    Ok(document
        .pending()
        .staged_at
        .checked_add(time::Duration::days(
            crate::proposal_store::PENDING_PROPOSAL_RETENTION_DAYS,
        ))
        .is_some_and(|deadline| now >= deadline)
        && proposal_recovery_is_proven_unapplied(coven_home, conn, document))
}

pub(super) fn proposal_recovery_is_proven_unapplied(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> bool {
    proposal_recovery_is_proven_unapplied_with_origin(coven_home, conn, document, None)
}

pub(super) fn proposal_recovery_is_proven_unapplied_with_origin(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
    superseded_origin: Option<TrustedProposalDecisionOrigin>,
) -> bool {
    let Some(applying) = document.decision_state.as_ref() else {
        return true;
    };
    if applying.decision != "approve" {
        return false;
    }
    let pending = document.pending();
    let Some(familiar_id) = human_familiar_id_for_weave(coven_home, pending.familiar_id)
        .ok()
        .flatten()
    else {
        return false;
    };
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
    let Some(config) = ward::WardConfig::load(&workspace).ok().flatten() else {
        return false;
    };
    let proposal_id = pending.id.0.to_string();
    let trusted_approver = match superseded_origin.map(Ok).unwrap_or_else(|| {
        trusted_decision_approver(
            conn,
            &proposal_id,
            document
                .decision_request
                .as_ref()
                .map_or(applying.decision.as_str(), |request| {
                    request.decision.as_str()
                }),
            document.decision_request.as_ref(),
            true,
        )
    }) {
        Ok(origin) => origin,
        Err(_) => return false,
    };
    let Some(intent) = load_proposal_apply_intent(conn, &proposal_id)
        .ok()
        .flatten()
    else {
        return false;
    };
    if intent.state != *applying
        || (trusted_approver.verify_apply_intent_actor()
            && intent.approver.as_deref()
                != trusted_approver
                    .approver()
                    .map(coven_threads_core::WriterId::as_str))
    {
        return false;
    }
    let Ok(version) = proposal_recovery_version(&trusted_approver, applying) else {
        return false;
    };
    let Ok(live_baselines) =
        proposal_recovery_baselines(conn, &familiar_id, pending, applying, version)
    else {
        return false;
    };
    let Ok(commitment) = proposal_recovery_commitment(
        &config,
        document,
        ProposalRecoveryContext {
            coven_home,
            workspace: &workspace,
            familiar_id: &familiar_id,
            authorization: &authorization_from_writer(&pending.writer),
            baseline_snapshot: &live_baselines,
            identity_context: None,
            require_bound_identity_context: false,
            version,
        },
    ) else {
        return false;
    };
    if commitment != applying.recovery_commitment {
        return false;
    }
    if applying.before_images.len() != pending.edits.len() {
        return false;
    }
    let mut observed = BTreeSet::new();
    for before in &applying.before_images {
        if !observed.insert(before.target.as_str()) {
            return false;
        }
        let Some(resolved) = before.resolved.as_deref() else {
            return false;
        };
        if !pending
            .edits
            .iter()
            .any(|edit| edit.surface.as_str() == before.target)
        {
            return false;
        }
        let Ok(current) = crate::threads_gate::read_surface_if_exists(&workspace, resolved) else {
            return false;
        };
        let before = match before.contents.as_ref() {
            Some(contents) => match contents.to_bytes() {
                Ok(contents) => Some(contents),
                Err(_) => return false,
            },
            None => None,
        };
        if current != before {
            return false;
        }
    }
    true
}

pub(super) fn proposal_requires_terminal_expiry(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    proposal_id: Uuid,
    now: time::OffsetDateTime,
) -> Result<bool> {
    let path = find_any_pending_decision_claim(coven_home, &proposal_id.to_string())
        .map(|(path, _)| path)
        .or_else(|| {
            find_pending_proposal(coven_home, proposal_id)
                .ok()
                .flatten()
        });
    let Some(path) = path else {
        return Ok(false);
    };
    let Ok(raw) = read_pending_proposal_file(&path) else {
        return Ok(false);
    };
    match ProposalEnvelopeDocument::parse_preflighted(&raw) {
        Ok(document) => proposal_retention_expired(coven_home, conn, &document, now),
        Err(_) => Ok(false),
    }
}

pub(super) fn proposal_authority_read_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<std::io::Error>())
}

pub(super) fn decide_threads_proposal_inner(
    coven_home: &Path,
    proposal_id: &str,
    decision: &str,
    body: Option<&str>,
    revision_required: bool,
    expired: bool,
    decision_actor: Option<&str>,
) -> Result<ApiResponse> {
    maybe_probe_proposal_write_lock(coven_home, proposal_id);
    let _decision_guard = ward_write_audit_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
    let proposal_uuid = match Uuid::parse_str(proposal_id) {
        Ok(uuid) => uuid,
        Err(_) => {
            return json_response(
                404,
                &json!({ "blocked": true, "why": "proposal-not-found" }),
            )
        }
    };
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(_) => return json_response(400, &json!({ "blocked": true, "why": "invalid-json" })),
    };
    let note = match payload.get("note") {
        None | Some(Value::Null) => None,
        Some(Value::String(note)) => Some(note.clone()),
        Some(_) => return json_response(400, &json!({ "blocked": true, "why": "invalid-note" })),
    };
    let expected_revision = match payload.get("expectedRevision") {
        None | Some(Value::Null) => None,
        Some(Value::String(revision))
            if revision.len() == 64 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            Some(revision.to_ascii_lowercase())
        }
        Some(_) => {
            return json_response(
                400,
                &json!({ "blocked": true, "why": "invalid-proposal-revision" }),
            )
        }
    };
    let replacement_proposal_id = match payload.get("replacementProposalId") {
        None | Some(Value::Null) => None,
        Some(Value::String(proposal_id)) => match Uuid::parse_str(proposal_id) {
            Ok(proposal_id) => Some(proposal_id),
            Err(_) => {
                return json_response(
                    400,
                    &json!({ "blocked": true, "why": "invalid-replacement-proposal-id" }),
                )
            }
        },
        Some(_) => {
            return json_response(
                400,
                &json!({ "blocked": true, "why": "invalid-replacement-proposal-id" }),
            )
        }
    };
    let replacement_proposal_revision = match payload.get("replacementProposalRevision") {
        None | Some(Value::Null) => None,
        Some(Value::String(revision))
            if revision.len() == 64 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            Some(revision.to_ascii_lowercase())
        }
        Some(_) => {
            return json_response(
                400,
                &json!({ "blocked": true, "why": "invalid-replacement-proposal-revision" }),
            )
        }
    };
    if replacement_proposal_id.is_some() != replacement_proposal_revision.is_some() {
        return json_response(
            400,
            &json!({ "blocked": true, "why": "invalid-replacement-proposal" }),
        );
    }
    let requested_replacement = match (replacement_proposal_id, replacement_proposal_revision) {
        (Some(proposal_id), Some(proposal_revision)) => Some(ProposalReplacementIntent {
            proposal_id,
            proposal_revision,
        }),
        (None, None) => None,
        _ => unreachable!("guard established replacement intent is complete"),
    };
    if requested_replacement.is_some() && (decision != "reject" || expired) {
        return json_response(
            400,
            &json!({ "blocked": true, "why": "invalid-replacement-proposal" }),
        );
    }
    let proposal_store_path = store_path(coven_home);
    let conn = store::open_store(&proposal_store_path)?;
    reconcile_scheduled_submission_reservations_with_conn(
        coven_home,
        &proposal_store_path,
        &conn,
        Some(proposal_uuid),
    )?;
    if window_recovery::publication_unconfirmed(&conn, proposal_id)? {
        return json_response(
            409,
            &json!({"blocked":true,"why":"restore-publication-unconfirmed","terminal":false}),
        );
    }
    let decision_now = crate::threads_clock::now(coven_home)?;
    if let Some(terminal) = proposal_terminal_event(&conn, proposal_id)? {
        store::durable_barrier(&conn)?;
        release_terminal_proposal_reservations(&conn, proposal_uuid)?;
        let matches_request = matches!(
            (decision, terminal.event_type.as_str()),
            ("approve", "proposal_approved")
                | ("reject", "proposal_rejected")
                | ("reject", "proposal_vetoed")
        ) && requested_replacement
            .as_ref()
            .is_none_or(|requested| terminal.replacement.as_ref() == Some(requested));
        cleanup_terminal_proposal_artifacts(coven_home, proposal_uuid)?;
        if !matches_request {
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-already-decided",
                    "eventType": terminal.event_type,
                }),
            );
        }
        return json_response(
            200,
            &json!({
                "ok": true,
                "decision": terminal_decision_label(&terminal),
                "proposalId": proposal_id,
                "filesTouched": terminal.files_touched,
                "idempotent": true,
            }),
        );
    }
    if decision_actor == Some(OWNER_LOCAL_DECISION_ACTOR) && decision == "reject" {
        window_recovery::restore_for_review(coven_home, &conn, Some(proposal_id))?;
    }
    let visibility_interrupted = window_recovery::visibility_interrupted(&conn, proposal_id)?;
    if decision == "approve" && visibility_interrupted && decision_actor.is_some() {
        return json_response(
            409,
            &json!({"blocked": true, "why": "proposal-window-visibility-interrupted", "terminal": false}),
        );
    }
    let mut effective_decision = decision;
    let mut effective_expired = expired;
    if !effective_expired
        && proposal_requires_terminal_expiry(coven_home, &conn, proposal_uuid, decision_now)?
    {
        effective_decision = "reject";
        effective_expired = true;
    }
    let (mut audit_reservation, mut claim, reservation_decision) = loop {
        let (existing_claim, proposal_path, inspected_document) =
            inspect_proposal_decision_document(coven_home, proposal_uuid);
        let proposal_found = proposal_path.is_some();
        if let (Some(path), Some(document)) = (proposal_path.as_ref(), inspected_document.as_ref())
        {
            if document.scheduled().is_none()
                && PendingReviewKind::from_stored_value(document.review_kind.as_deref()).is_some()
            {
                if let Some(response) =
                    legacy_submission_preflight_response(coven_home, &conn, path, document)?
                {
                    return Ok(response);
                }
            }
        }
        let existing_request = inspected_document
            .as_ref()
            .and_then(|document| document.decision_request.as_ref());
        let write_applied_if_capacity_blocked = (!existing_claim).then_some(false);
        let planned_request = if effective_expired {
            existing_request
                .as_ref()
                .filter(|request| request.expired)
                .is_none()
                .then(|| {
                    inspected_document
                        .as_ref()
                        .map(proposal_expiry_request)
                        .transpose()
                })
                .transpose()?
                .flatten()
        } else if proposal_found && !existing_claim && existing_request.is_none() {
            Some(ProposalDecisionRequest {
                decision: effective_decision.to_string(),
                rationale: note.clone(),
                claimed_at: decision_now,
                expected_revision: expected_revision.clone(),
                revision_required,
                expired: false,
                decision_actor: decision_actor.map(str::to_string),
                replacement_proposal_id: requested_replacement
                    .as_ref()
                    .map(|intent| intent.proposal_id),
                replacement_proposal_revision: requested_replacement
                    .as_ref()
                    .map(|intent| intent.proposal_revision.clone()),
            })
        } else {
            None
        };
        let expiry_purpose = effective_expired
            .then(|| {
                planned_request
                    .as_ref()
                    .or(existing_request.filter(|request| request.expired))
                    .map(|request| bound_proposal_decision_purpose("proposal-expiry", request))
                    .transpose()
            })
            .transpose()?
            .flatten();
        let expiry_transition_prevalidated = inspected_document
            .as_ref()
            .map(|document| bound_proposal_expiry_transition(coven_home, &conn, document))
            .transpose()?
            .flatten()
            .is_some();
        let expiry_recovery_prevalidated = if effective_expired {
            if expiry_transition_prevalidated {
                true
            } else {
                match inspected_document.as_ref() {
                    Some(document) => {
                        anyhow::ensure!(
                            proposal_recovery_is_proven_unapplied(coven_home, &conn, document),
                            "proposal apply recovery is not proven safe for terminal expiry"
                        );
                        true
                    }
                    None => false,
                }
            }
        } else {
            false
        };
        if let Some(expiry_purpose) = expiry_purpose
            .as_deref()
            .filter(|_| planned_request.is_some())
        {
            mark_proposal_reservations_superseded_by_expiry(&conn, proposal_id, expiry_purpose)?;
        }
        let reservation_decision =
            proposal_reservation_decision(effective_decision, effective_expired);
        let reservation_bytes =
            proposal_decision_audit_reservation_bytes(&conn, effective_decision)?;
        let reservation_purpose = proposal_decision_reservation_purpose(
            effective_decision,
            effective_expired,
            decision_actor,
        );
        let reservation_purpose = planned_request
            .as_ref()
            .map(|request| bound_proposal_decision_purpose(reservation_purpose, request))
            .transpose()?
            .unwrap_or_else(|| reservation_purpose.to_string());
        let mut audit_reservation = match store::WardAuditReservation::acquire(
            &conn,
            &proposal_store_path,
            format!("proposal:{proposal_id}:{reservation_decision}"),
            &reservation_purpose,
            reservation_bytes,
        ) {
            Ok(reservation) => reservation,
            Err(error) if store::ward_audit_capacity_failure(&error).is_some() => {
                let limit = store::ward_audit_capacity_failure(&error)
                    .expect("guard established a typed Ward audit capacity failure");
                return ward_audit_capacity_exceeded_response(
                    limit,
                    write_applied_if_capacity_blocked,
                );
            }
            Err(error) => return Err(error),
        };
        if planned_request.is_some() {
            audit_reservation.replace_purpose(&reservation_purpose)?;
        }
        // The decision claim is file- and directory-synced. Commit the
        // reservation (and its bound purpose) durably first, or power loss can
        // keep the claim while losing the authority a retry must reuse. On
        // failure nothing is published; the reservation drops and is released.
        store::durable_barrier(audit_reservation.connection())?;
        let mut claim = match PendingDecisionClaim::acquire(
            coven_home,
            proposal_uuid,
            PendingDecisionClaimRequest {
                audit_conn: &conn,
                decision: effective_decision,
                expired: effective_expired,
                new_request: planned_request.as_ref(),
                expiry_recovery_prevalidated,
                now: decision_now,
            },
        ) {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                audit_reservation.release_if_unneeded()?;
                return json_response(
                    404,
                    &json!({ "blocked": true, "why": "proposal-not-found" }),
                );
            }
            Err(error)
                if error
                    .downcast_ref::<ProposalDecisionRequestPossiblyPersisted>()
                    .is_some() =>
            {
                if let Some(limit) = crate::proposal_store::quota_failure(&error) {
                    audit_reservation.finish()?;
                    return proposal_quota_exceeded_response(limit);
                }
                if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                    audit_reservation.finish()?;
                    return ward_apply_too_large_response(limit);
                }
                audit_reservation.preserve()?;
                return Err(error);
            }
            Err(error)
                if !effective_expired
                    && error.downcast_ref::<ProposalExpiredBeforeClaim>().is_some() =>
            {
                audit_reservation.release_if_unneeded()?;
                effective_decision = "reject";
                effective_expired = true;
                continue;
            }
            Err(error) if ward::ward_edit_budget_failure(&error).is_some() => {
                let limit = ward::ward_edit_budget_failure(&error)
                    .expect("guard established a typed Ward edit-budget failure");
                audit_reservation.release_if_unneeded()?;
                return ward_apply_too_large_response(limit);
            }
            Err(error) if crate::proposal_store::quota_failure(&error).is_some() => {
                let limit = crate::proposal_store::quota_failure(&error)
                    .expect("guard established a typed pending proposal quota failure");
                audit_reservation.release_if_unneeded()?;
                return proposal_quota_exceeded_response(limit);
            }
            Err(error)
                if error
                    .chain()
                    .any(|cause| cause.downcast_ref::<serde_json::Error>().is_some()) =>
            {
                audit_reservation.release_if_unneeded()?;
                return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
            }
            Err(error) if error.to_string().contains("already claimed") => {
                audit_reservation.release_if_unneeded()?;
                return json_response(
                    409,
                    &json!({ "blocked": true, "why": "proposal-decision-in-progress" }),
                );
            }
            Err(error) if error.downcast_ref::<ProposalRevisionMismatch>().is_some() => {
                audit_reservation.release_if_unneeded()?;
                return json_response(
                    409,
                    &json!({ "blocked": true, "why": "proposal-revision-mismatch" }),
                );
            }
            Err(error) => return Err(error),
        };
        if effective_expired {
            claim.preserve();
            if !claim.request_preexisting || audit_reservation.reused_existing() {
                audit_reservation.preserve_if_unfinished();
                release_superseded_proposal_reservations(&conn, proposal_uuid)?;
            }
        }
        break (audit_reservation, claim, reservation_decision);
    };
    let decision = effective_decision;
    let expired = effective_expired;
    if claim.recovery {
        claim.preserve();
        if audit_reservation.reused_existing() {
            audit_reservation.preserve_if_unfinished();
        }
    }
    let raw = match read_pending_proposal_file(&claim.path) {
        Ok(raw) => raw,
        Err(error) if ward::ward_edit_budget_failure(&error).is_some() => {
            let limit = ward::ward_edit_budget_failure(&error)
                .expect("guard established a typed Ward proposal limit");
            audit_reservation.release_if_unneeded()?;
            return ward_apply_too_large_response(limit);
        }
        Err(error) if crate::proposal_store::quota_failure(&error).is_some() => {
            let limit = crate::proposal_store::quota_failure(&error)
                .expect("guard established a typed pending proposal quota failure");
            audit_reservation.release_if_unneeded()?;
            return proposal_quota_exceeded_response(limit);
        }
        Err(error)
            if error
                .chain()
                .any(|cause| cause.downcast_ref::<serde_json::Error>().is_some()) =>
        {
            audit_reservation.release_if_unneeded()?;
            return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("reading proposal decision claim {}", claim.path.display())
            })
        }
    };
    let mut document = match ProposalEnvelopeDocument::parse_preflighted(&raw) {
        Ok(document) => document,
        Err(error) => {
            if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                audit_reservation.release_if_unneeded()?;
                return ward_apply_too_large_response(limit);
            }
            audit_reservation.release_if_unneeded()?;
            return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
        }
    };
    drop(raw);
    if document.pending().id.0 != proposal_uuid {
        audit_reservation.release_if_unneeded()?;
        return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
    }
    let mut opened_window_rejection = None;
    let mut auto_regression_rejection = None;
    // Unknown legacy lanes still reach the existing corrupt-envelope handler below.
    if document.scheduled().is_some()
        || PendingReviewKind::from_stored_value(document.review_kind.as_deref()).is_some()
    {
        match validate_proposal_submission_document(coven_home, &conn, &document) {
            Ok(ScheduledSubmissionValidation::Verified) => {}
            Ok(ScheduledSubmissionValidation::Reject(
                ScheduledSubmissionRejection::OpenedWindow(proof),
            )) => {
                opened_window_rejection = Some(proof);
            }
            Ok(ScheduledSubmissionValidation::Reject(
                ScheduledSubmissionRejection::AutoRegression(proof),
            )) => {
                auto_regression_rejection = Some(proof);
            }
            Err(error)
                if error
                    .downcast_ref::<HistoricalDecisionReviewRequired>()
                    .is_some() =>
            {
                if document.decision_state.is_none() && document.scheduled().is_some() {
                    claim.restore_pending(&document)?;
                    audit_reservation.finish()?;
                } else {
                    claim.preserve();
                    audit_reservation.preserve()?;
                }
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": "proposal-decision-review-required",
                        "proposalId": proposal_id,
                        "terminal": false,
                        "error": error.to_string(),
                    }),
                );
            }
            Err(error) if invalid_scheduled_submission_authority(&error) => {
                let claim_path = claim.path.clone();
                claim.preserve();
                audit_reservation.release_if_unneeded()?;
                let quarantine = crate::proposal_store::quarantine(
                    coven_home,
                    &claim_path,
                    "submission-receipt",
                )?;
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": "proposal-submission-receipt-invalid",
                        "proposalId": proposal_id,
                        "quarantined": true,
                        "quarantinePath": quarantine.map(|path| path.display().to_string()),
                        "error": error.to_string(),
                    }),
                );
            }
            Err(error) => {
                if !claim.recovery && !claim.request_preexisting {
                    claim.restore_pending(&document)?;
                    audit_reservation.finish()?;
                } else {
                    audit_reservation.preserve_if_unfinished();
                }
                return Err(error);
            }
        }
    }
    let Some(review_kind) = PendingReviewKind::from_stored_value(document.review_kind.as_deref())
    else {
        let opened_window = proposal_window_context(&conn, proposal_id)?;
        if document.decision_state.is_some() {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "recovery-corrupt",
                "proposal-recovery-corrupt",
                "applied recovery state is corrupt",
            );
        } else if let Some(opened) = opened_window.as_ref() {
            let approval_path_label = document
                .scheduled()
                .map(|proposal| proposal.classification().approval_path.display_label())
                .unwrap_or("familiar_review");
            claim.preserve();
            append_open_window_revalidation_failure(
                &conn,
                document.pending(),
                opened,
                approval_path_label,
                None,
                None,
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-corrupt",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        } else {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
        }
    };
    let durable_request = document.decision_request.take();
    if let Err(error) = maybe_fail_proposal_decision(
        ProposalDecisionFailpoint::ClaimBeforeValidation,
        proposal_id,
    ) {
        audit_reservation.preserve_if_unfinished();
        return Err(error);
    }
    if durable_request
        .as_ref()
        .is_some_and(|request| request.decision != decision)
    {
        if claim.recovery && decision_actor.is_none() {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "applying-request-conflict",
                "proposal-recovery-corrupt",
                "applying recovery request conflicts with its claimed decision",
            );
        }
        audit_reservation.release_if_unneeded()?;
        return json_response(
            409,
            &json!({ "blocked": true, "why": "proposal-decision-conflict" }),
        );
    }
    if claim.request_preexisting && !audit_reservation.reused_existing() {
        return quarantine_proposal_recovery_claim(
            coven_home,
            &mut claim,
            audit_reservation,
            proposal_id,
            "decision-origin",
            "proposal-decision-origin-invalid",
            "persisted decision request had no pre-existing durable authority",
        );
    }
    if durable_request.is_some() {
        audit_reservation.preserve_if_unfinished();
    }
    let request_is_expiry = expired
        || durable_request
            .as_ref()
            .is_some_and(|request| request.expired);
    if let Some(request) = durable_request.as_ref() {
        if !request_is_expiry && note.is_some() && note != request.rationale {
            audit_reservation.release_if_unneeded()?;
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-recovery-request-conflict" }),
            );
        }
        if !request_is_expiry
            && expected_revision.is_some()
            && expected_revision != request.expected_revision
        {
            audit_reservation.release_if_unneeded()?;
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-recovery-request-conflict" }),
            );
        }
        if !request_is_expiry
            && requested_replacement.is_some()
            && requested_replacement != request.replacement_intent()
        {
            audit_reservation.release_if_unneeded()?;
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-recovery-request-conflict" }),
            );
        }
    }
    let expired = durable_request
        .as_ref()
        .map(|request| request.expired)
        .unwrap_or(expired);
    let note = durable_request
        .as_ref()
        .map(|request| request.rationale.clone())
        .unwrap_or(note);
    let replacement_intent = durable_request
        .as_ref()
        .and_then(ProposalDecisionRequest::replacement_intent)
        .or(requested_replacement);
    let applying_state = document.decision_state.take();
    if applying_state.is_some() {
        claim.preserve();
    }
    // Revision/replacement cleanup must not discard an unauthenticated request
    // and its bound reservation before decision-origin evidence is checked.
    let decision_origin = match trusted_decision_approver(
        &conn,
        proposal_id,
        &reservation_decision,
        durable_request.as_ref(),
        applying_state.is_some(),
    ) {
        Ok(origin) => origin,
        Err(error)
            if error
                .downcast_ref::<HistoricalDecisionReviewRequired>()
                .is_some() =>
        {
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                claim.preserve();
                audit_reservation.preserve()?;
            }
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-decision-review-required",
                    "proposalId": proposal_id,
                    "terminal": false,
                    "error": error.to_string(),
                }),
            );
        }
        Err(error) if invalid_proposal_decision_origin(&error) => {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "decision-origin",
                "proposal-decision-origin-invalid",
                &error.to_string(),
            );
        }
        Err(error) => {
            claim.preserve();
            audit_reservation.preserve()?;
            return Err(error);
        }
    };
    let phase5_shape = document.scheduled().is_some();
    let actual_revision = document.revision()?;
    if let Some(request) = durable_request.as_ref() {
        if !request.expired
            && request
                .expected_revision
                .as_ref()
                .is_some_and(|expected| expected != &actual_revision)
        {
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                return quarantine_proposal_recovery_claim(
                    coven_home,
                    &mut claim,
                    audit_reservation,
                    proposal_id,
                    "applying-revision-conflict",
                    "proposal-recovery-corrupt",
                    "applying recovery revision conflicts with its durable request",
                );
            }
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-revision-mismatch" }),
            );
        }
        if !request.expired
            && phase5_shape
            && request.revision_required
            && request.expected_revision.is_none()
        {
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                return quarantine_proposal_recovery_claim(
                    coven_home,
                    &mut claim,
                    audit_reservation,
                    proposal_id,
                    "applying-revision-missing",
                    "proposal-recovery-corrupt",
                    "applying recovery request lacks its required revision",
                );
            }
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-revision-required" }),
            );
        }
    };
    let scheduled = document.scheduled();
    let pending = document.pending();
    let claimed_at = durable_request
        .as_ref()
        .map(|request| request.claimed_at)
        .unwrap_or(decision_now);
    let restored_deadline = scheduled
        .and_then(|s| s.veto_deadline())
        .filter(|deadline| visibility_interrupted && claimed_at >= *deadline);
    if let Some(replacement) = replacement_intent.as_ref() {
        match validate_superseding_replacement(
            coven_home,
            &conn,
            &document,
            review_kind,
            replacement,
            restored_deadline.map(|deadline| (deadline, claimed_at)),
        ) {
            Ok(()) => {}
            Err(why) => {
                audit_reservation.release_if_unneeded()?;
                if claim.request_preexisting {
                    claim.preserve();
                } else if applying_state.is_none() {
                    claim.restore_pending(&document)?;
                } else {
                    claim.preserve();
                }
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": why,
                        "proposalId": proposal_id,
                        "replacementProposalId": replacement.proposal_id.to_string(),
                    }),
                );
            }
        }
    }
    // The pinned audit contract requires a nonempty approver on human paths.
    // This reserved sentinel records absence of historical attribution, not a
    // human or the proposal writer; approval detail also marks it as unknown.
    let historical_unknown_actor = matches!(
        decision_origin,
        TrustedProposalDecisionOrigin::Legacy | TrustedProposalDecisionOrigin::HistoricalRequest
    )
    .then(|| coven_threads_core::WriterId::new(HISTORICAL_UNKNOWN_DECISION_ACTOR));
    let decision_approver = decision_origin
        .approver()
        .or(historical_unknown_actor.as_ref());
    if let Some(proof) = opened_window_rejection {
        claim.preserve();
        append_open_window_revalidation_failure(
            &conn,
            pending,
            &proof.opened,
            &proof.approval_path_label,
            decision_approver,
            note.as_deref(),
            decision_now,
        )?;
        audit_reservation.finish()?;
        maybe_fail_proposal_decision(ProposalDecisionFailpoint::AuditBeforeCleanup, proposal_id)?;
        claim.consume()?;
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "proposal-window-state-inconsistent",
                "proposalId": proposal_id,
                "terminal": true,
            }),
        );
    }
    if let Some(proof) = auto_regression_rejection {
        let window_close = scheduled_rejection_window_close(
            scheduled,
            proof.close_reason,
            Some(false),
            note.as_deref(),
        );
        let targets = pending
            .edits
            .iter()
            .map(|edit| edit.surface.as_str().to_string())
            .collect::<Vec<_>>();
        claim.preserve();
        append_proposal_decision_audit(
            &conn,
            ProposalDecisionAudit {
                event_type: coven_threads_core::AuditEventType::ProposalRejected,
                proposal_id,
                familiar_id: &proof.familiar_id,
                weave_hash: &proof.weave_hash,
                approver: decision_approver,
                files_touched: &targets,
                decision: window_close
                    .as_ref()
                    .map_or(proof.why, |close| close.reason.tag()),
                approval_rationale: note.as_deref(),
                approval_path_label: scheduled
                    .context("AUTO refusal has scheduled authority")?
                    .classification()
                    .approval_path
                    .display_label(),
                window_close: window_close.as_ref(),
                channel: pending.channel,
            },
            decision_now,
        )?;
        audit_reservation.finish()?;
        maybe_fail_proposal_decision(ProposalDecisionFailpoint::AuditBeforeCleanup, proposal_id)?;
        claim.consume()?;
        return json_response(
            409,
            &json!({
                "blocked": true, "why": proof.why, "proposalId": proposal_id, "terminal": true,
            }),
        );
    }
    if decision == "approve"
        && matches!(&decision_origin, TrustedProposalDecisionOrigin::Automatic)
        && scheduled.is_none_or(|proposal| {
            matches!(
                &proposal.classification().approval_path,
                coven_threads_core::ApprovalPath::HumanApproval
                    | coven_threads_core::ApprovalPath::HumanApprovalWithRationale
            )
        })
    {
        return quarantine_proposal_recovery_claim(
            coven_home,
            &mut claim,
            audit_reservation,
            proposal_id,
            "decision-origin",
            "proposal-decision-origin-invalid",
            "automatic approval cannot satisfy a human-only approval path",
        );
    }
    let verify_apply_intent_actor = decision_origin.verify_apply_intent_actor();
    if decision == "approve" {
        if let Err(error) = ward::validate_staged_edit_budget(&pending.edits) {
            if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                if applying_state.is_none() {
                    claim.restore_pending(&document)?;
                    audit_reservation.finish()?;
                } else {
                    audit_reservation.release_if_unneeded()?;
                }
                return ward_apply_too_large_response(limit);
            }
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                audit_reservation.release_if_unneeded()?;
            }
            return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
        }
    }
    let note = if let Some(applying) = applying_state.as_ref() {
        if applying.decision != decision {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "applying-decision-conflict",
                "proposal-recovery-corrupt",
                "applying recovery decision conflicts with its durable request",
            );
        }
        if note != applying.rationale {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "applying-rationale-conflict",
                "proposal-recovery-corrupt",
                "applying recovery rationale conflicts with its durable request",
            );
        }
        applying.rationale.clone()
    } else {
        note
    };
    let approval_path_label = scheduled
        .map(|proposal| proposal.classification().approval_path.display_label())
        .unwrap_or("human_review");
    let mut opened_window = proposal_window_context(&conn, proposal_id)?;
    if scheduled.is_some_and(|proposal| proposal.veto_deadline().is_some())
        && opened_window.is_none()
    {
        ensure_proposal_window_opened_audit_with_conn(
            coven_home,
            &conn,
            scheduled.expect("guard established scheduled proposal"),
            document.identity_evidence,
            document.auto_regression_evidence,
            decision_now,
        )?;
        opened_window = proposal_window_context(&conn, proposal_id)?;
    }
    let familiar_result = human_familiar_id_for_weave(coven_home, pending.familiar_id);
    let familiar_read_failed = familiar_result
        .as_ref()
        .is_err_and(proposal_authority_read_failure);
    let familiar_id = match familiar_result {
        Ok(Some(familiar_id)) => familiar_id,
        Ok(None) | Err(_) if applying_state.is_some() && !familiar_read_failed => {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "familiar-unavailable",
                "proposal-recovery-familiar-unavailable",
                "interrupted apply has no readable live familiar authority",
            );
        }
        Ok(None) | Err(_)
            if opened_window.is_some() && applying_state.is_none() && !familiar_read_failed =>
        {
            claim.preserve();
            append_open_window_revalidation_failure(
                &conn,
                pending,
                opened_window
                    .as_ref()
                    .expect("guard established opened window context"),
                approval_path_label,
                decision_approver,
                note.as_deref(),
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-familiar-missing",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        }
        Ok(None) => {
            if claim.request_preexisting {
                audit_reservation.preserve_if_unfinished();
            } else {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            }
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-familiar-missing" }),
            );
        }
        Err(error) => {
            if durable_request.is_some() || applying_state.is_some() {
                claim.preserve();
                audit_reservation.preserve_if_unfinished();
            } else {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            }
            return Err(error);
        }
    };
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
    let config_result = ward::WardConfig::load(&workspace);
    let config_read_failed = config_result
        .as_ref()
        .is_err_and(proposal_authority_read_failure);
    let config = match config_result {
        Ok(Some(config)) => config,
        Ok(None) | Err(_) if applying_state.is_some() && !config_read_failed => {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "ward-unavailable",
                "proposal-recovery-ward-unavailable",
                "interrupted apply has no readable live Ward authority",
            );
        }
        Ok(None) | Err(_)
            if opened_window.is_some() && applying_state.is_none() && !config_read_failed =>
        {
            claim.preserve();
            append_open_window_revalidation_failure(
                &conn,
                pending,
                opened_window
                    .as_ref()
                    .expect("guard established opened window context"),
                approval_path_label,
                decision_approver,
                note.as_deref(),
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "ward-not-configured",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        }
        Ok(None) => {
            if claim.request_preexisting {
                audit_reservation.preserve_if_unfinished();
            } else {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            }
            return json_response(
                409,
                &json!({ "blocked": true, "why": "ward-not-configured" }),
            );
        }
        Err(error) => {
            if durable_request.is_some() || applying_state.is_some() {
                claim.preserve();
                audit_reservation.preserve_if_unfinished();
            } else {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            }
            return Err(error);
        }
    };
    if scheduled.is_none_or(|proposal| proposal.veto_deadline().is_none())
        && applying_state.is_some()
        && opened_window.is_some()
    {
        return quarantine_proposal_recovery_claim(
            coven_home,
            &mut claim,
            audit_reservation,
            proposal_id,
            "window-state-inconsistent",
            "proposal-recovery-window-state-inconsistent",
            "applied recovery state conflicts with an opened veto window",
        );
    } else if scheduled.is_none_or(|proposal| proposal.veto_deadline().is_none()) {
        if let Some(opened) = opened_window.as_ref() {
            claim.preserve();
            append_open_window_revalidation_failure(
                &conn,
                pending,
                opened,
                approval_path_label,
                decision_approver,
                note.as_deref(),
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-window-state-inconsistent",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        }
    }
    let authorization = authorization_from_writer(&pending.writer);
    let edits = match staged_edits_to_ward_edits(pending) {
        Ok(edits) => edits,
        Err(_) => {
            audit_reservation.release_if_unneeded()?;
            return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
        }
    };
    let targets: Vec<String> = edits.iter().map(|edit| edit.target.clone()).collect();
    let ward = match ward::Ward::new(&workspace, config.clone()) {
        Ok(ward) => ward,
        Err(error) if applying_state.is_some() => {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "ward-invalid",
                "proposal-recovery-ward-invalid",
                &format!("interrupted apply cannot reconstruct live Ward authority: {error:#}"),
            );
        }
        Err(_error) if opened_window.is_some() && applying_state.is_none() => {
            claim.preserve();
            append_open_window_revalidation_failure(
                &conn,
                pending,
                opened_window
                    .as_ref()
                    .expect("guard established opened window context"),
                approval_path_label,
                decision_approver,
                note.as_deref(),
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-revalidation-failed",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        }
        Err(error) => return Err(error),
    };
    let adjudication = ward.evaluate(&ward::Proposal {
        targets: targets.clone(),
        authorization: authorization.clone(),
    });
    let protected_targets = protected_proposal_targets(&adjudication, &ward)?;
    if !protected_targets.is_empty() {
        if applying_state.is_some() {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "protected-target",
                "protected-proposal-recovery-quarantined",
                "applied recovery target is now protected",
            );
        }
        let state_result = crate::threads_gate::build_weave_state_for_writer_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &protected_targets,
            false,
            decision_now,
            Some(&pending.writer),
        );
        let weave_hash = revalidation_failure_weave_hash(
            coven_home,
            proposal_id,
            state_result,
            opened_window.as_ref(),
        )?;
        let window_was_opened: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM ward_audit
                WHERE proposal_id = ?1 AND event_type = 'proposal_window_opened'
            )",
            [proposal_id],
            |row| row.get(0),
        )?;
        let window_close =
            window_was_opened.then_some(coven_threads_core::ProposalWindowCloseAuditDetail {
                reason: coven_threads_core::WindowCloseReason::RevalidationFailed,
                replay_hash_matched: Some(false),
                rationale: Some("protected-target-not-proposable".to_string()),
            });
        claim.preserve();
        append_proposal_decision_audit(
            &conn,
            ProposalDecisionAudit {
                event_type: coven_threads_core::AuditEventType::ProposalRejected,
                proposal_id,
                familiar_id: &familiar_id,
                weave_hash: &weave_hash,
                approver: decision_approver,
                files_touched: &targets,
                decision: "protected-target-not-proposable",
                approval_rationale: note.as_deref(),
                approval_path_label,
                window_close: window_close.as_ref(),
                channel: pending.channel,
            },
            decision_now,
        )?;
        audit_reservation.finish()?;
        claim.consume()?;
        if decision == "reject" {
            return json_response(
                200,
                &json!({
                    "ok": true,
                    "decision": "rejected",
                    "why": "protected-target-not-proposable",
                    "proposalId": proposal_id,
                    "targets": protected_targets,
                    "terminal": true,
                }),
            );
        }
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "protected-target-not-proposable",
                "proposalId": proposal_id,
                "targets": protected_targets,
                "terminal": true,
            }),
        );
    }
    // An unscheduled authority-lane proposal binds its approval to the stored
    // writer label, and that label is the client-asserted
    // `principalKeyFingerprint` string, not a verified signature. No supported
    // intake stages this lane, so a new approval is refused outright. The
    // proposal stays pending: the owner can still reject it, and retention
    // expiry still applies. Recovery of an apply that already began is not
    // affected.
    if decision == "approve"
        && applying_state.is_none()
        && review_kind == PendingReviewKind::Authority
        && scheduled.is_none()
    {
        claim.restore_pending(&document)?;
        audit_reservation.finish()?;
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "legacy-authority-approval-unsupported",
                "proposalId": proposal_id,
            }),
        );
    }
    let decision_semantics = match proposal_decision_semantics(
        scheduled,
        decision,
        note.as_deref(),
        claimed_at,
        expired,
        replacement_intent.is_some(),
        visibility_interrupted && decision_origin.approver().is_some(),
    ) {
        Ok(semantics) => semantics,
        Err(reason) => {
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                audit_reservation.release_if_unneeded()?;
            }
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": reason,
                    "proposalId": proposal_id,
                }),
            );
        }
    };
    let coherence_evidence = (review_kind == PendingReviewKind::Coherence).then(|| {
        coherence_decision_evidence(document.probes.as_deref(), &workspace, &config, pending)
    });
    let probe_summary = if review_kind == PendingReviewKind::Coherence {
        if let Some(applying) = applying_state.as_ref() {
            let Some(summary) = applying.probe_summary.clone() else {
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": "proposal-recovery-intent-unverifiable",
                        "proposalId": proposal_id,
                    }),
                );
            };
            Some(summary)
        } else {
            coherence_evidence
                .as_ref()
                .map(|evidence| evidence.summary.clone())
        }
    } else {
        None
    };
    if decision == "approve" && applying_state.is_none() {
        if let Some(evidence) = coherence_evidence.as_ref() {
            if evidence.validation != crate::ward_probes::ProbeEvidenceValidation::Valid {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
                let reason = evidence
                    .degraded_reason
                    .unwrap_or("proposal-probes-inconsistent");
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": reason,
                        "proposalId": proposal_id,
                        "reviewKind": review_kind.as_str(),
                        "probeSummary": evidence.summary,
                        "probeEvidenceDegraded": { "reason": reason },
                    }),
                );
            }
        }
    }
    if let Some(terminal) = proposal_terminal_event(&conn, proposal_id)? {
        store::durable_barrier(&conn)?;
        let matches_request = matches!(
            (decision, terminal.event_type.as_str()),
            ("approve", "proposal_approved")
                | ("reject", "proposal_rejected")
                | ("reject", "proposal_vetoed")
        ) && replacement_intent
            .as_ref()
            .is_none_or(|requested| terminal.replacement.as_ref() == Some(requested));
        audit_reservation.finish()?;
        release_terminal_proposal_reservations(&conn, proposal_uuid)?;
        claim.consume()?;
        if !matches_request {
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-already-decided",
                    "eventType": terminal.event_type,
                }),
            );
        }
        return json_response(
            200,
            &json!({
                "ok": true,
                "decision": terminal_decision_label(&terminal),
                "proposalId": proposal_id,
                "filesTouched": terminal.files_touched,
                "idempotent": true,
            }),
        );
    }
    let verified_recovery = if let Some(applying) = applying_state.as_ref() {
        let recorded_intent = match load_proposal_apply_intent(&conn, proposal_id) {
            Ok(Some(intent)) => intent,
            Ok(None) => {
                return quarantine_proposal_recovery_claim(
                    coven_home,
                    &mut claim,
                    audit_reservation,
                    proposal_id,
                    "apply-intent",
                    "proposal-recovery-intent-unverifiable",
                    "interrupted apply is missing its append-only intent",
                );
            }
            Err(error) if invalid_proposal_apply_intent(&error) => {
                return quarantine_proposal_recovery_claim(
                    coven_home,
                    &mut claim,
                    audit_reservation,
                    proposal_id,
                    "apply-intent",
                    "proposal-recovery-intent-unverifiable",
                    "interrupted apply carries malformed append-only intent",
                );
            }
            Err(error) => return Err(error),
        };
        let actor_matches = !verify_apply_intent_actor
            || recorded_intent.approver.as_deref()
                == decision_approver.map(coven_threads_core::WriterId::as_str);
        if !actor_matches {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "decision-actor",
                "proposal-recovery-decision-actor-invalid",
                "interrupted apply decision actor diverges from its durable intent",
            );
        }
        if recorded_intent.state != *applying {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "apply-intent",
                "proposal-recovery-intent-unverifiable",
                "interrupted apply state diverges from its append-only intent",
            );
        }
        let version = proposal_recovery_version(&decision_origin, applying)?;
        let live_baselines =
            proposal_recovery_baselines(&conn, &familiar_id, pending, applying, version)?;
        let recovery_commitment = proposal_recovery_commitment(
            &config,
            &document,
            ProposalRecoveryContext {
                coven_home,
                workspace: &workspace,
                familiar_id: &familiar_id,
                authorization: &authorization,
                baseline_snapshot: &live_baselines,
                identity_context: None,
                require_bound_identity_context: false,
                version,
            },
        )?;
        if applying.recovery_commitment != recovery_commitment {
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-recovery-evidence-diverged",
                    "proposalId": proposal_id,
                }),
            );
        }
        if adjudication.is_blocked() {
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-recovery-revalidation-failed",
                    "proposalId": proposal_id,
                }),
            );
        }
        Some((version, live_baselines))
    } else {
        None
    };
    let coherence_rejection = review_kind == PendingReviewKind::Coherence && decision == "reject";
    let coherence_revalidation_failed =
        review_kind == PendingReviewKind::Coherence
            && decision == "approve"
            && (!adjudication.decisions.iter().any(|decision| {
                matches!(decision.verdict, ward::Verdict::RequiresCoherenceReview)
            }) || adjudication.decisions.iter().any(|decision| {
                matches!(
                    decision.verdict,
                    ward::Verdict::AuthorizedProtectedChange | ward::Verdict::Blocked { .. }
                )
            }));
    if coherence_revalidation_failed {
        let state_result = crate::threads_gate::build_weave_state_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &[],
            false,
            decision_now,
        );
        let weave_hash = revalidation_failure_weave_hash(
            coven_home,
            proposal_id,
            state_result,
            opened_window.as_ref().filter(|_| applying_state.is_none()),
        )?;
        if applying_state.is_none()
            && scheduled.is_some_and(|proposal| proposal.veto_deadline().is_some())
        {
            claim.preserve();
            let window_close = scheduled_rejection_window_close(
                scheduled,
                coven_threads_core::WindowCloseReason::RevalidationFailed,
                Some(false),
                note.as_deref(),
            );
            append_proposal_decision_audit(
                &conn,
                ProposalDecisionAudit {
                    event_type: coven_threads_core::AuditEventType::ProposalRejected,
                    proposal_id,
                    familiar_id: &familiar_id,
                    weave_hash: &weave_hash,
                    approver: decision_approver,
                    files_touched: &targets,
                    decision: coven_threads_core::WindowCloseReason::RevalidationFailed.tag(),
                    approval_rationale: note.as_deref(),
                    approval_path_label: &decision_semantics.approval_path_label,
                    window_close: window_close.as_ref(),
                    channel: pending.channel,
                },
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
        } else {
            append_proposal_refusal_audit(
                &conn,
                proposal_id,
                &familiar_id,
                &weave_hash,
                decision_approver,
                &targets,
                pending.channel,
                decision_now,
            )?;
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                claim.preserve();
                audit_reservation.release_if_unneeded()?;
            }
        }
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "proposal-revalidation-failed",
                "proposalId": proposal_id,
                "reviewKind": review_kind.as_str(),
                "terminal": applying_state.is_none()
                    && scheduled.is_some_and(|proposal| proposal.veto_deadline().is_some()),
            }),
        );
    }
    if scheduled.is_some()
        && applying_state.is_none()
        && adjudication.is_blocked()
        && !coherence_rejection
    {
        let state_result = crate::threads_gate::build_weave_state_for_writer_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &[],
            false,
            decision_now,
            Some(&pending.writer),
        );
        let weave_hash = revalidation_failure_weave_hash(
            coven_home,
            proposal_id,
            state_result,
            opened_window.as_ref(),
        )?;
        claim.preserve();
        let window_close = scheduled_rejection_window_close(
            scheduled,
            coven_threads_core::WindowCloseReason::RevalidationFailed,
            Some(false),
            note.as_deref(),
        );
        append_proposal_decision_audit(
            &conn,
            ProposalDecisionAudit {
                event_type: coven_threads_core::AuditEventType::ProposalRejected,
                proposal_id,
                familiar_id: &familiar_id,
                weave_hash: &weave_hash,
                approver: decision_approver,
                files_touched: &targets,
                decision: window_close
                    .as_ref()
                    .map_or("proposal-live-adjudication-failed", |close| {
                        close.reason.tag()
                    }),
                approval_rationale: note.as_deref(),
                approval_path_label: &decision_semantics.approval_path_label,
                window_close: window_close.as_ref(),
                channel: pending.channel,
            },
            decision_now,
        )?;
        audit_reservation.finish()?;
        claim.consume()?;
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "proposal-live-adjudication-failed",
                "proposalId": proposal_id,
                "terminal": true,
            }),
        );
    }
    if adjudication.is_blocked() && !coherence_rejection {
        let state = crate::threads_gate::build_weave_state_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &[],
            false,
            decision_now,
        )?;
        append_proposal_refusal_audit(
            &conn,
            proposal_id,
            &familiar_id,
            state.weave.weave_hash(),
            decision_approver,
            &targets,
            pending.channel,
            decision_now,
        )?;
        audit_reservation.finish()?;
        claim.restore_pending(&document)?;
        return json_response(
            409,
            &json!({ "blocked": true, "why": "proposal-revalidation-failed" }),
        );
    }
    let gated_targets: Vec<String> = if review_kind == PendingReviewKind::Coherence {
        Vec::new()
    } else {
        adjudication
            .decisions
            .iter()
            .filter(|d| {
                !d.verdict.is_blocked()
                    && matches!(d.tier, ward::Tier::Protected | ward::Tier::Reviewed)
            })
            .map(|d| d.resolved.clone())
            .collect()
    };
    let state_result = if review_kind == PendingReviewKind::Coherence || gated_targets.is_empty() {
        crate::threads_gate::build_weave_state_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &[],
            false,
            decision_now,
        )
    } else if scheduled.is_some() {
        crate::threads_gate::build_weave_state_for_writer_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &gated_targets,
            false,
            decision_now,
            Some(&pending.writer),
        )
    } else {
        crate::threads_gate::build_weave_state_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &gated_targets,
            false,
            decision_now,
        )
    };
    let state = match state_result {
        Ok(state) => state,
        Err(_error)
            if applying_state.is_none()
                && scheduled.is_some_and(|proposal| proposal.veto_deadline().is_some()) =>
        {
            let weave_hash = proposal_window_opened_weave_hash(&conn, proposal_id)?
                .context("opened proposal window is missing its committed weave hash")?;
            let window_close = scheduled_rejection_window_close(
                scheduled,
                coven_threads_core::WindowCloseReason::RevalidationFailed,
                Some(false),
                note.as_deref(),
            );
            claim.preserve();
            append_proposal_decision_audit(
                &conn,
                ProposalDecisionAudit {
                    event_type: coven_threads_core::AuditEventType::ProposalRejected,
                    proposal_id,
                    familiar_id: &familiar_id,
                    weave_hash: &weave_hash,
                    approver: decision_approver,
                    files_touched: &targets,
                    decision: coven_threads_core::WindowCloseReason::RevalidationFailed.tag(),
                    approval_rationale: note.as_deref(),
                    approval_path_label: &decision_semantics.approval_path_label,
                    window_close: window_close.as_ref(),
                    channel: pending.channel,
                },
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-evidence-replay-failed",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        }
        Err(error) => return Err(error),
    };
    let identity_context = crate::ward_identity::candidate_identity_context(
        coven_home,
        &familiar_id,
        &workspace,
        &config,
        &edits,
        &authorization,
        Some(&adjudication.decisions),
    );
    if decision == "approve"
        && review_kind == PendingReviewKind::Authority
        && gated_targets.is_empty()
        && scheduled.is_none()
    {
        append_proposal_refusal_audit(
            &conn,
            proposal_id,
            &familiar_id,
            state.weave.weave_hash(),
            decision_approver,
            &targets,
            pending.channel,
            decision_now,
        )?;
        audit_reservation.finish()?;
        claim.restore_pending(&document)?;
        return json_response(
            409,
            &json!({ "blocked": true, "why": "proposal-revalidation-failed" }),
        );
    }

    if decision == "reject" {
        claim.preserve();
        // The upstream rejection detail schema is reserved for veto-window
        // closure. Keep the terminal row canonical; coherence probe evidence
        // remains available in the decision response (approval details permit
        // additive fields and carry it durably there).
        append_proposal_decision_audit_with_evidence(
            &conn,
            ProposalDecisionAudit {
                event_type: decision_semantics.rejection_event,
                proposal_id,
                familiar_id: &familiar_id,
                weave_hash: state.weave.weave_hash(),
                approver: (!expired).then_some(decision_approver).flatten(),
                files_touched: &targets,
                decision: decision_semantics.rejection_decision,
                approval_rationale: note.as_deref(),
                approval_path_label: &decision_semantics.approval_path_label,
                window_close: decision_semantics.window_close.as_ref(),
                channel: pending.channel,
            },
            None,
            replacement_intent.as_ref(),
            decision_now,
        )?;
        audit_reservation.finish()?;
        maybe_fail_proposal_decision(ProposalDecisionFailpoint::AuditBeforeCleanup, proposal_id)?;
        claim.consume()?;
        let mut response = json!({
            "ok": true,
            "decision": decision_semantics.rejection_decision,
            "proposalId": proposal_id,
            "filesTouched": targets,
            "note": note,
        });
        if expired {
            response
                .as_object_mut()
                .expect("proposal rejection response is an object")
                .insert("expired".to_string(), json!(true));
        }
        if let Some(summary) = probe_summary.as_ref() {
            let object = response
                .as_object_mut()
                .expect("proposal decision response is an object");
            object.insert("reviewKind".to_string(), json!(review_kind.as_str()));
            object.insert("probeSummary".to_string(), json!(summary));
            if let Some(reason) = coherence_evidence
                .as_ref()
                .and_then(|evidence| evidence.degraded_reason)
            {
                object.insert(
                    "probeEvidenceDegraded".to_string(),
                    json!({ "reason": reason }),
                );
            }
        }
        return json_response(200, &response);
    }

    let identity_rejection =
        crate::ward_identity::candidate_rejection(&config, identity_context.as_ref())?;
    let identity_failure = if identity_rejection.is_some() {
        Some((
            "proposal-revalidation-failed",
            coven_threads_core::WindowCloseReason::RevalidationFailed,
        ))
    } else if crate::ward_identity::candidate_binding(&config, identity_context.as_ref())?
        != document.identity_evidence
    {
        Some((
            "proposal-identity-evidence-diverged",
            coven_threads_core::WindowCloseReason::EvidenceDiverged,
        ))
    } else {
        None
    };
    let auto_failure = revalidate_auto_regression(&conn, &config, &document).err();
    if let Some((reason, close_reason)) = identity_failure.or(auto_failure) {
        if visibility_interrupted
            && close_reason != coven_threads_core::WindowCloseReason::EvidenceDiverged
        {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return json_response(
                409,
                &json!({"blocked": true, "why": "proposal-window-visibility-interrupted", "terminal": false}),
            );
        }
        if scheduled.is_some() && applying_state.is_none() {
            let window_close = scheduled_rejection_window_close(
                scheduled,
                close_reason,
                Some(false),
                note.as_deref(),
            );
            claim.preserve();
            append_proposal_decision_audit(
                &conn,
                ProposalDecisionAudit {
                    event_type: coven_threads_core::AuditEventType::ProposalRejected,
                    proposal_id,
                    familiar_id: &familiar_id,
                    weave_hash: state.weave.weave_hash(),
                    approver: decision_approver,
                    files_touched: &targets,
                    decision: window_close
                        .as_ref()
                        .map_or(reason, |close| close.reason.tag()),
                    approval_rationale: note.as_deref(),
                    approval_path_label: &decision_semantics.approval_path_label,
                    window_close: window_close.as_ref(),
                    channel: pending.channel,
                },
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": reason,
                    "proposalId": proposal_id,
                    "terminal": true,
                    "verdict": identity_rejection,
                }),
            );
        }
        append_proposal_refusal_audit(
            &conn,
            proposal_id,
            &familiar_id,
            state.weave.weave_hash(),
            decision_approver,
            &targets,
            pending.channel,
            decision_now,
        )?;
        if applying_state.is_some() {
            claim.preserve();
            audit_reservation.preserve()?;
        } else {
            audit_reservation.finish()?;
            claim.restore_pending(&document)?;
        }
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": reason,
                "proposalId": proposal_id,
                "verdict": identity_rejection,
            }),
        );
    }

    if applying_state.is_none() {
        if let Some(scheduled) = scheduled {
            let live_tier_escalated = adjudication.decisions.iter().any(|decision| {
                ward_tier_number(decision.tier) < scheduled.classification().path_tier_floor
            });
            let rejection = if live_tier_escalated {
                Some("proposal-live-tier-escalated")
            } else if let Err(reason) =
                revalidate_scheduled_materialized_before(&workspace, scheduled)
            {
                Some(reason)
            } else {
                revalidate_scheduled_approval_policy(&config, scheduled).err()
            };
            if let Some(reason) = rejection {
                if visibility_interrupted
                    && matches!(
                        reason,
                        "proposal-evidence-replay-failed" | "proposal-live-approval-policy-invalid"
                    )
                {
                    claim.restore_pending(&document)?;
                    audit_reservation.finish()?;
                    return json_response(
                        409,
                        &json!({"blocked": true, "why": "proposal-window-visibility-interrupted", "terminal": false}),
                    );
                }
                claim.preserve();
                let close_reason = if reason == "proposal-evidence-diverged" {
                    coven_threads_core::WindowCloseReason::EvidenceDiverged
                } else {
                    coven_threads_core::WindowCloseReason::RevalidationFailed
                };
                let window_close = scheduled_rejection_window_close(
                    Some(scheduled),
                    close_reason,
                    Some(false),
                    note.as_deref(),
                );
                append_proposal_decision_audit(
                    &conn,
                    ProposalDecisionAudit {
                        event_type: coven_threads_core::AuditEventType::ProposalRejected,
                        proposal_id,
                        familiar_id: &familiar_id,
                        weave_hash: state.weave.weave_hash(),
                        approver: decision_approver,
                        files_touched: &targets,
                        decision: window_close
                            .as_ref()
                            .map_or(reason, |close| close.reason.tag()),
                        approval_rationale: note.as_deref(),
                        approval_path_label: &decision_semantics.approval_path_label,
                        window_close: window_close.as_ref(),
                        channel: pending.channel,
                    },
                    decision_now,
                )?;
                audit_reservation.finish()?;
                claim.consume()?;
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": reason,
                        "proposalId": proposal_id,
                        "terminal": true,
                    }),
                );
            }
        }
    }

    // Replay can establish a rejection. A matching replay cannot establish
    // continuous visibility during file loss or authorize a recovered write.
    if visibility_interrupted {
        claim.restore_pending(&document)?;
        audit_reservation.finish()?;
        return json_response(
            409,
            &json!({"blocked": true, "why": "proposal-window-visibility-interrupted", "terminal": false}),
        );
    }
    if !ward::supports_atomic_approved_writes() {
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "proposal-atomic-commit-unsupported",
                "proposalId": proposal_id,
            }),
        );
    }
    if let Some(applying) = applying_state {
        let expected_resolved = match verify_recoverable_apply_state(
            &workspace,
            pending,
            &applying,
            &adjudication.decisions,
        ) {
            Ok(expected_resolved) => expected_resolved,
            Err(error) => {
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": "proposal-recovery-surface-diverged",
                        "proposalId": proposal_id,
                        "error": error.to_string(),
                    }),
                )
            }
        };
        let expected_before = proposal_expected_before(&applying)?;
        let (version, expected_baselines) = verified_recovery
            .as_ref()
            .context("applying state lost its verified recovery evidence")?;
        let recovery_authorization = recovery_authorization(proposal_id, &authorization);
        if !ward_config_is_unchanged(&workspace, &config)? {
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-recovery-evidence-diverged",
                    "proposalId": proposal_id,
                }),
            );
        }
        if let Err(error) = pause_threads_final_commit_fixture(coven_home) {
            claim.preserve();
            audit_reservation.preserve()?;
            return Err(error);
        }
        // Old intents and retries must cross the same evidence/file barriers as
        // a fresh approval before recovery can change any protected target.
        claim.preserve();
        audit_reservation.preserve_if_unfinished();
        store::durable_barrier(&conn)?;
        crate::proposal_store::sync_existing(&claim.path)?;
        let (report, apply_cleanup_error) = {
            let mut final_authority_check = || {
                ensure_proposal_final_authority_unchanged(
                    &conn,
                    &config,
                    &document,
                    ProposalRecoveryContext {
                        coven_home,
                        workspace: &workspace,
                        familiar_id: &familiar_id,
                        authorization: &authorization,
                        baseline_snapshot: expected_baselines,
                        identity_context: None,
                        require_bound_identity_context: false,
                        version: *version,
                    },
                    &applying.recovery_commitment,
                )
            };
            match apply_after_review_approval(
                &ward,
                review_kind,
                &edits,
                &recovery_authorization,
                ApprovedApplyContext {
                    scheduled,
                    expected_before: &expected_before,
                    expected_resolved: &expected_resolved,
                },
                ward::ApprovedApplyMode::Recovery,
                Some(&mut final_authority_check),
            ) {
                Ok(report) => (report, None),
                Err(error) => {
                    if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                        return ward_apply_too_large_response(limit);
                    }
                    match ward::approved_apply_failure(&error).cloned() {
                        Some(ward::ApprovedApplyFailure::Applied(report)) => {
                            (report, Some(format!("{error:#}")))
                        }
                        Some(ward::ApprovedApplyFailure::NoWrite)
                            if is_final_authority_drift(&error) =>
                        {
                            claim.preserve();
                            audit_reservation.preserve()?;
                            return json_response(
                                409,
                                &json!({
                                    "blocked": true,
                                    "why": "proposal-recovery-evidence-diverged",
                                    "proposalId": proposal_id,
                                    "terminal": false,
                                }),
                            );
                        }
                        Some(
                            failure @ (ward::ApprovedApplyFailure::RolledBack
                            | ward::ApprovedApplyFailure::RolledBackCleanupFailed {
                                ..
                            }),
                        ) if is_final_authority_drift(&error) => {
                            if let Some(opened) = opened_window.as_ref() {
                                claim.preserve();
                                append_open_window_revalidation_failure(
                                    &conn,
                                    pending,
                                    opened,
                                    &decision_semantics.approval_path_label,
                                    decision_approver,
                                    note.as_deref(),
                                    decision_now,
                                )?;
                                audit_reservation.finish()?;
                                claim.consume()?;
                                return final_authority_drift_response(proposal_id, true, &failure);
                            }
                            claim.restore_pending(&document)?;
                            audit_reservation.finish()?;
                            return final_authority_drift_response(proposal_id, false, &failure);
                        }
                        Some(
                            failure @ (ward::ApprovedApplyFailure::RolledBack
                            | ward::ApprovedApplyFailure::RolledBackCleanupFailed {
                                ..
                            }),
                        ) => {
                            claim.restore_pending(&document)?;
                            audit_reservation.finish()?;
                            return approved_apply_failed_response(
                                proposal_id,
                                &error,
                                &failure,
                                true,
                            );
                        }
                        Some(failure @ ward::ApprovedApplyFailure::NoWrite)
                        | Some(failure @ ward::ApprovedApplyFailure::Ambiguous { .. }) => {
                            claim.preserve();
                            audit_reservation.preserve()?;
                            return approved_apply_failed_response(
                                proposal_id,
                                &error,
                                &failure,
                                true,
                            );
                        }
                        None => return Err(error),
                    }
                }
            }
        };
        if report.is_refused() {
            let rollback_edits = proposal_rollback_edits(&applying)?;
            let expected_after = proposal_expected_after(&edits);
            let rollback = apply_after_review_approval(
                &ward,
                review_kind,
                &rollback_edits,
                &authorization,
                ApprovedApplyContext {
                    scheduled,
                    expected_before: &expected_after,
                    expected_resolved: &expected_resolved,
                },
                ward::ApprovedApplyMode::Recovery,
                None,
            )?;
            if rollback.is_refused() {
                anyhow::bail!(
                    "Ward refused both recovery and restoration for proposal {proposal_id}"
                );
            }
            append_proposal_refusal_audit(
                &conn,
                proposal_id,
                &familiar_id,
                &applying.weave_hash,
                decision_approver,
                &targets,
                pending.channel,
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.restore_pending(&document)?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-recovery-revalidation-failed",
                    "proposalId": proposal_id,
                }),
            );
        }
        let approved_bytes = approved_bytes_by_resolved(&report, &edits)?;
        if let Err(error) = audit_reservation.verify_store_path(&proposal_store_path) {
            audit_reservation.preserve()?;
            return proposal_audit_persist_failed_response(proposal_id, &report, &error);
        }
        if let Err(error) = finalize_approved_proposal(
            &conn,
            ApprovedProposalFinalization {
                proposal_id,
                familiar_id: &familiar_id,
                workspace: &workspace,
                weave_hash: &applying.weave_hash,
                approver: decision_approver,
                apply_report: &report,
                gated_targets: &gated_targets,
                approved_bytes: &approved_bytes,
                files_touched: &targets,
                rationale: applying.rationale.as_deref(),
                approval_path_label: &decision_semantics.approval_path_label,
                window_close: decision_semantics.window_close.as_ref(),
                channel: pending.channel,
                probe_summary: applying.probe_summary.as_ref(),
                decided_at: decision_now,
            },
        ) {
            audit_reservation.preserve()?;
            return proposal_audit_persist_failed_response(proposal_id, &report, &error);
        }
        audit_reservation.finish()?;
        maybe_fail_proposal_decision(ProposalDecisionFailpoint::AuditBeforeCleanup, proposal_id)?;
        claim.consume()?;
        let mut response = json!({
            "ok": true,
            "decision": "approved",
            "proposalId": proposal_id,
            "filesTouched": targets,
            "recovered": true,
        });
        if let Some(summary) = applying.probe_summary {
            let object = response
                .as_object_mut()
                .expect("proposal recovery response is an object");
            object.insert("reviewKind".to_string(), json!(review_kind.as_str()));
            object.insert("probeSummary".to_string(), json!(summary));
        }
        if let Some(error) = apply_cleanup_error {
            return approved_apply_cleanup_failed_response(proposal_id, &report, &error);
        }
        return json_response(200, &response);
    }

    if review_kind == PendingReviewKind::Authority {
        for target in &gated_targets {
            let request = coven_threads_core::MutationRequest {
                surface: coven_threads_core::SurfaceId::new(target.clone()),
                writer: pending.writer.clone(),
                channel: pending.channel,
                identity_context: identity_context.clone(),
            };
            let verdict = coven_threads_core::validate_fail_closed(&state.weave, &request);
            crate::threads_gate::append_audit_row(
                &conn,
                &familiar_id,
                &state.familiar_uuid,
                state.weave.weave_hash(),
                &request,
                &verdict,
                decision_now,
            )?;
            if !verdict.permits_write() {
                if let Some(opened) = opened_window.as_ref() {
                    claim.preserve();
                    append_open_window_revalidation_failure(
                        &conn,
                        pending,
                        opened,
                        &decision_semantics.approval_path_label,
                        decision_approver,
                        note.as_deref(),
                        decision_now,
                    )?;
                    audit_reservation.finish()?;
                    claim.consume()?;
                    return json_response(
                        409,
                        &json!({
                            "blocked": true,
                            "why": "proposal-revalidation-failed",
                            "proposalId": proposal_id,
                            "terminal": true,
                            "verdict": verdict,
                        }),
                    );
                }
                append_proposal_refusal_audit(
                    &conn,
                    proposal_id,
                    &familiar_id,
                    state.weave.weave_hash(),
                    decision_approver,
                    &targets,
                    pending.channel,
                    decision_now,
                )?;
                audit_reservation.finish()?;
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": "proposal-revalidation-failed",
                        "proposalId": proposal_id,
                        "verdict": verdict,
                    }),
                );
            }
        }
    }

    let coherence_reports = if review_kind == PendingReviewKind::Coherence {
        Some(
            coherence_evidence
                .as_ref()
                .and_then(|evidence| evidence.reports.as_deref())
                .context("valid coherence evidence has no current reports")?,
        )
    } else {
        None
    };
    let mut approval_budget = match ward::validate_file_edit_budget(&edits) {
        Ok(budget) => budget,
        Err(error) => {
            let limit = ward::ward_edit_budget_failure(&error)
                .expect("file-edit budget validation returns a typed failure");
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return ward_apply_too_large_response(limit);
        }
    };
    let before_images = match proposal_before_images(
        &workspace,
        &adjudication.decisions,
        scheduled,
        review_kind,
        coherence_reports,
        &mut approval_budget,
    ) {
        Ok(before_images) => before_images,
        Err(error) => {
            if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
                return ward_apply_too_large_response(limit);
            }
            return Err(error);
        }
    };
    if let Some(reports) = coherence_reports {
        if verify_coherence_before_images_match_reports(&before_images, reports).is_err() {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            let summary = crate::ward_probes::ProbeSummary::unscored_targets(targets.len());
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-probes-stale",
                    "proposalId": proposal_id,
                    "reviewKind": review_kind.as_str(),
                    "probeSummary": summary,
                    "probeEvidenceDegraded": { "reason": "proposal-probes-stale" },
                }),
            );
        }
    }
    maybe_mutate_proposal_baseline_before_commitment(&conn, proposal_id)?;
    let recovery_commitment = proposal_recovery_commitment(
        &config,
        &document,
        ProposalRecoveryContext {
            coven_home,
            workspace: &workspace,
            familiar_id: &familiar_id,
            authorization: &authorization,
            baseline_snapshot: &state.baseline_snapshot,
            identity_context: identity_context.as_ref(),
            require_bound_identity_context: true,
            version: ProposalRecoveryVersion::V3,
        },
    )?;
    let applying = ProposalApplyingState {
        decision: "approve".to_string(),
        recovery_commitment,
        baseline_snapshot: Some(state.baseline_snapshot.clone()),
        weave_hash: state.weave.weave_hash().to_vec(),
        before_images,
        rationale: note.clone(),
        probe_summary: probe_summary.clone(),
    };
    let expected_resolved =
        proposal_expected_resolved_surfaces(&applying, &adjudication.decisions)?;
    append_proposal_apply_intent(
        &conn,
        proposal_id,
        &familiar_id,
        decision_approver,
        &targets,
        &applying,
        pending.channel,
        decision_now,
    )?;
    audit_reservation.preserve_if_unfinished();
    if let Err(error) =
        persist_proposal_applying_state(&claim.path, &document, durable_request.as_ref(), &applying)
    {
        if let Some(limit) = crate::proposal_store::quota_failure(&error) {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return proposal_quota_exceeded_response(limit);
        }
        return Err(error);
    }
    claim.preserve();
    maybe_fail_proposal_decision(
        ProposalDecisionFailpoint::ApplyIntentBeforeWrite,
        proposal_id,
    )?;
    match ward_config_is_unchanged(&workspace, &config) {
        Ok(true) => {}
        Ok(false) => {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-recovery-evidence-diverged",
                    "proposalId": proposal_id,
                }),
            );
        }
        Err(error) => {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return Err(error);
        }
    }
    if let Err(error) = pause_threads_final_commit_fixture(coven_home) {
        claim.restore_pending(&document)?;
        audit_reservation.finish()?;
        return Err(error);
    }
    let expected_before = proposal_expected_before(&applying)?;
    let (report, apply_cleanup_error) = {
        let mut final_authority_check = || {
            ensure_proposal_final_authority_unchanged(
                &conn,
                &config,
                &document,
                ProposalRecoveryContext {
                    coven_home,
                    workspace: &workspace,
                    familiar_id: &familiar_id,
                    authorization: &authorization,
                    baseline_snapshot: applying
                        .baseline_snapshot
                        .as_ref()
                        .expect("new applying state carries its validated baseline snapshot"),
                    identity_context: None,
                    require_bound_identity_context: false,
                    version: ProposalRecoveryVersion::V3,
                },
                &applying.recovery_commitment,
            )
        };
        match apply_after_review_approval(
            &ward,
            review_kind,
            &edits,
            &authorization,
            ApprovedApplyContext {
                scheduled,
                expected_before: &expected_before,
                expected_resolved: &expected_resolved,
            },
            ward::ApprovedApplyMode::Initial,
            Some(&mut final_authority_check),
        ) {
            Ok(report) => (report, None),
            Err(error) => {
                if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                    claim.restore_pending(&document)?;
                    audit_reservation.finish()?;
                    return ward_apply_too_large_response(limit);
                }
                match ward::approved_apply_failure(&error).cloned() {
                    Some(ward::ApprovedApplyFailure::Applied(report)) => {
                        (report, Some(format!("{error:#}")))
                    }
                    Some(
                        failure @ (ward::ApprovedApplyFailure::NoWrite
                        | ward::ApprovedApplyFailure::RolledBack
                        | ward::ApprovedApplyFailure::RolledBackCleanupFailed { .. }),
                    ) if is_final_authority_drift(&error) => {
                        if let Some(opened) = opened_window.as_ref() {
                            claim.preserve();
                            append_open_window_revalidation_failure(
                                &conn,
                                pending,
                                opened,
                                &decision_semantics.approval_path_label,
                                decision_approver,
                                note.as_deref(),
                                decision_now,
                            )?;
                            audit_reservation.finish()?;
                            claim.consume()?;
                            return final_authority_drift_response(proposal_id, true, &failure);
                        }
                        append_proposal_refusal_audit(
                            &conn,
                            proposal_id,
                            &familiar_id,
                            state.weave.weave_hash(),
                            decision_approver,
                            &targets,
                            pending.channel,
                            decision_now,
                        )?;
                        claim.restore_pending(&document)?;
                        audit_reservation.finish()?;
                        return final_authority_drift_response(proposal_id, false, &failure);
                    }
                    Some(
                        failure @ (ward::ApprovedApplyFailure::NoWrite
                        | ward::ApprovedApplyFailure::RolledBack
                        | ward::ApprovedApplyFailure::RolledBackCleanupFailed { .. }),
                    ) => {
                        claim.restore_pending(&document)?;
                        audit_reservation.finish()?;
                        return approved_apply_failed_response(
                            proposal_id,
                            &error,
                            &failure,
                            false,
                        );
                    }
                    Some(failure @ ward::ApprovedApplyFailure::Ambiguous { .. }) => {
                        claim.preserve();
                        audit_reservation.preserve()?;
                        return approved_apply_failed_response(
                            proposal_id,
                            &error,
                            &failure,
                            false,
                        );
                    }
                    None => return Err(error),
                }
            }
        }
    };
    if report.is_refused() {
        append_proposal_refusal_audit(
            &conn,
            proposal_id,
            &familiar_id,
            state.weave.weave_hash(),
            decision_approver,
            &targets,
            pending.channel,
            decision_now,
        )?;
        audit_reservation.finish()?;
        claim.restore_pending(&document)?;
        return json_response(
            409,
            &json!({ "blocked": true, "why": "proposal-revalidation-failed" }),
        );
    }
    let approved_bytes = approved_bytes_by_resolved(&report, &edits)?;
    maybe_fail_proposal_decision(ProposalDecisionFailpoint::ApplyBeforeAudit, proposal_id)?;
    if let Err(error) = audit_reservation.verify_store_path(&proposal_store_path) {
        audit_reservation.preserve()?;
        return proposal_audit_persist_failed_response(proposal_id, &report, &error);
    }
    if let Err(error) = finalize_approved_proposal(
        &conn,
        ApprovedProposalFinalization {
            proposal_id,
            familiar_id: &familiar_id,
            workspace: &workspace,
            weave_hash: state.weave.weave_hash(),
            approver: decision_approver,
            apply_report: &report,
            gated_targets: &gated_targets,
            approved_bytes: &approved_bytes,
            files_touched: &targets,
            rationale: note.as_deref(),
            approval_path_label: &decision_semantics.approval_path_label,
            window_close: decision_semantics.window_close.as_ref(),
            channel: pending.channel,
            probe_summary: probe_summary.as_ref(),
            decided_at: decision_now,
        },
    ) {
        audit_reservation.preserve()?;
        return proposal_audit_persist_failed_response(proposal_id, &report, &error);
    }
    audit_reservation.finish()?;
    maybe_fail_proposal_decision(ProposalDecisionFailpoint::AuditBeforeCleanup, proposal_id)?;
    claim.consume()?;
    let mut response = json!({
        "ok": true,
        "decision": "approved",
        "proposalId": proposal_id,
        "filesTouched": targets,
        "note": note,
    });
    if let Some(summary) = probe_summary {
        let object = response
            .as_object_mut()
            .expect("proposal decision response is an object");
        object.insert("reviewKind".to_string(), json!(review_kind.as_str()));
        object.insert("probeSummary".to_string(), json!(summary));
    }
    if let Some(error) = apply_cleanup_error {
        return approved_apply_cleanup_failed_response(proposal_id, &report, &error);
    }
    json_response(200, &response)
}

pub(super) fn find_pending_proposal(
    coven_home: &Path,
    proposal_id: Uuid,
) -> Result<Option<PathBuf>> {
    let pending_dir = coven_home.join("pending");
    let entries = match fs::read_dir(&pending_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("reading {}", pending_dir.display())),
    };
    let needle = proposal_id.to_string();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.contains(&needle) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

pub(super) fn read_pending_proposal_file(path: &Path) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("reading pending proposal metadata {}", path.display()))?;
    anyhow::ensure!(
        metadata.file_type().is_file(),
        "pending proposal is not a regular file"
    );
    let observed_bytes = metadata.len();
    if observed_bytes > crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES {
        return Err(crate::proposal_store::ProposalQuotaExceeded::Bytes {
            current_bytes: observed_bytes,
            incoming_bytes: 0,
            attempted_bytes: observed_bytes,
            max_bytes: crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES,
        }
        .into());
    }
    let raw = read_and_preflight_proposal_file(path)?;
    let observed_bytes = u64::try_from(raw.len()).unwrap_or(u64::MAX);
    if observed_bytes > crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES {
        return Err(crate::proposal_store::ProposalQuotaExceeded::Bytes {
            current_bytes: observed_bytes,
            incoming_bytes: 0,
            attempted_bytes: observed_bytes,
            max_bytes: crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES,
        }
        .into());
    }
    Ok(raw)
}

pub(super) fn quarantine_scheduler_candidate(
    coven_home: &Path,
    path: &Path,
    error: &anyhow::Error,
) {
    let quarantine = crate::proposal_store::quarantine(coven_home, path, "invalid");
    let outcome = match quarantine {
        Ok(Some(destination)) => format!(" quarantined at {}", destination.display()),
        Ok(None) => " disappeared before quarantine".to_string(),
        Err(quarantine_error) => format!(" quarantine failed: {quarantine_error:#}"),
    };
    crate::daemon::append_daemon_recovery_log(
        coven_home,
        &format!(
            "threads scheduler: invalid proposal {}: {error:#};{outcome}",
            path.display()
        ),
    );
}

pub(super) fn quarantine_proposal_recovery_claim(
    coven_home: &Path,
    claim: &mut PendingDecisionClaim,
    audit_reservation: store::WardAuditReservation<'_>,
    proposal_id: &str,
    quarantine_reason: &str,
    why: &str,
    summary: &str,
) -> Result<ApiResponse> {
    claim.preserve();
    audit_reservation.release_if_unneeded()?;
    let quarantine = crate::proposal_store::quarantine(coven_home, &claim.path, quarantine_reason)?
        .context("proposal recovery claim disappeared before quarantine")?;
    crate::daemon::append_daemon_recovery_log(
        coven_home,
        &format!(
            "threads proposal {proposal_id}: {summary}; quarantined at {} for manual recovery",
            quarantine.display()
        ),
    );
    json_response(
        409,
        &json!({
            "blocked": true,
            "why": why,
            "proposalId": proposal_id,
            "terminal": false,
            "manualRecoveryRequired": true,
            "quarantined": true,
            "quarantinePath": quarantine.display().to_string(),
        }),
    )
}

pub(super) fn read_pending_proposal_document(path: &Path) -> Result<ProposalEnvelopeDocument> {
    let raw = read_pending_proposal_file(path)
        .with_context(|| format!("reading scheduled proposal {}", path.display()))?;
    let document = ProposalEnvelopeDocument::parse_preflighted(&raw)
        .with_context(|| format!("parsing scheduled proposal {}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("proposal filename is not UTF-8")?;
    let pending_name = name
        .strip_suffix(".approve.deciding")
        .or_else(|| name.strip_suffix(".reject.deciding"))
        .unwrap_or(name);
    anyhow::ensure!(
        pending_name.ends_with(&format!("{}.json", document.pending().id.0)),
        "proposal filename does not match its internal id"
    );
    Ok(document)
}

pub(super) fn parse_scheduler_authority_document(
    path: &Path,
    mut document: ProposalEnvelopeDocument,
) -> Result<(
    Uuid,
    time::OffsetDateTime,
    Option<crate::proposal_scheduler::ScheduledProposal>,
    Option<ProposalDecisionRequest>,
)> {
    let request = document.decision_request.take();
    match document.authority {
        ProposalAuthority::Scheduled(proposal) => Ok((
            proposal.pending().id.0,
            proposal.pending().staged_at,
            Some(*proposal),
            request,
        )),
        ProposalAuthority::Legacy(proposal) => {
            let _ = path;
            Ok((proposal.id.0, proposal.staged_at, None, request))
        }
    }
}

pub(super) fn pending_document_protected_targets(
    coven_home: &Path,
    document: &ProposalEnvelopeDocument,
) -> Result<Vec<String>> {
    let pending = document.pending();
    let familiar_id = human_familiar_id_for_weave(coven_home, pending.familiar_id)?
        .context("proposal familiar is unavailable for protected-target classification")?;
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
    let config = ward::WardConfig::load(&workspace)?
        .context("proposal Ward is unavailable for protected-target classification")?;
    let edits = staged_edits_to_ward_edits(pending)?;
    let ward = ward::Ward::new(&workspace, config)?;
    let adjudication = ward.evaluate(&ward::Proposal {
        targets: edits.into_iter().map(|edit| edit.target).collect(),
        authorization: authorization_from_writer(&pending.writer),
    });
    protected_proposal_targets(&adjudication, &ward)
}

/// Process one deterministic round-robin batch. The persistent filename cursor
/// prevents a prefix of human-only proposals from starving later due work.
pub(crate) fn process_due_threads_proposals(coven_home: &Path) -> Result<usize> {
    use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
    checkpoint(Phase::SchedulerPassLockWait);
    #[cfg(feature = "threads-test-clock")]
    if crate::threads_clock::fixture_mode_enabled(coven_home)? {
        crate::daemon::append_daemon_recovery_log(
            coven_home,
            "threads_scheduler_checkpoint phase=pass-lock-wait",
        );
    }
    let _pass_guard = threads_scheduler_pass_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("threads proposal scheduler lock is poisoned"))?;
    checkpoint(Phase::SchedulerPassLockAcquired);
    let (deferred, mut completed) = {
        checkpoint(Phase::SchedulerAuditLockWait);
        let _audit_guard = ward_write_audit_lock()
            .lock()
            .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
        checkpoint(Phase::SchedulerAuditLockAcquired);
        let deferred = reconcile_scheduled_submission_reservations(coven_home)?;
        let conn = store::open_store(&store_path(coven_home))?;
        if let Err(error) = window_recovery::restore_for_review(coven_home, &conn, None) {
            if !crate::ward_audit_census::artifact_inventory_limit_failure(&error) {
                return Err(error);
            }
            log::warn!("damaged-window recovery held by incomplete artifact inventory: {error}");
        }
        let orphaned = match window_recovery::settle_due_orphans(coven_home, &conn) {
            Ok(completed) => completed,
            Err(error) if crate::ward_audit_census::artifact_inventory_limit_failure(&error) => {
                log::warn!("orphan settlement held by incomplete artifact inventory: {error}");
                0
            }
            Err(error) => return Err(error),
        };
        (
            deferred,
            orphaned + window_recovery::settle_due_quarantined(coven_home, &conn),
        )
    };
    checkpoint(Phase::SchedulerReconcileReady);
    let candidates = scheduler_candidate_batch(coven_home)?;
    checkpoint(Phase::SchedulerCandidatesReady);
    let last_cursor = candidates.last().map(|(name, _)| name.clone());
    let now = crate::threads_clock::now(coven_home)?;
    for (name, path) in candidates {
        if deferred.paths.contains(&path) {
            continue;
        }
        if name.ends_with(".deciding") {
            let document = match read_pending_proposal_document(&path) {
                Ok(document) => document,
                Err(error) => {
                    quarantine_scheduler_candidate(coven_home, &path, &error);
                    continue;
                }
            };
            if deferred.proposal_ids.contains(&document.pending().id.0) {
                continue;
            }
            match recover_proposal_claim_document(coven_home, &path, document) {
                Ok(true) => completed += 1,
                Ok(false) => {}
                Err(error) => crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: claim recovery failed for {}: {error:#}",
                        path.display()
                    ),
                ),
            }
            continue;
        }

        checkpoint(Phase::SchedulerAuditLockWait);
        let mut proposal_guard = Some(
            ward_write_audit_lock()
                .lock()
                .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?,
        );
        checkpoint(Phase::SchedulerAuditLockAcquired);
        let document = match read_pending_proposal_document(&path) {
            Ok(document) => document,
            Err(error) => {
                quarantine_scheduler_candidate(coven_home, &path, &error);
                continue;
            }
        };
        if deferred.proposal_ids.contains(&document.pending().id.0) {
            continue;
        }
        checkpoint(Phase::SchedulerDocumentReady);
        let conn = store::open_store(&store_path(coven_home))?;
        checkpoint(Phase::SchedulerStoreReady);
        if window_recovery::publication_unconfirmed(&conn, &document.pending().id.to_string())? {
            continue;
        }
        if window_recovery::visibility_interrupted(&conn, &document.pending().id.to_string())?
            && window_recovery::deadline_replay_matches(coven_home, &conn, &document, now)?
                != Some(false)
        {
            continue;
        }
        let mut rejection_only = false;
        if document.scheduled().is_some()
            || PendingReviewKind::from_stored_value(document.review_kind.as_deref()).is_some()
        {
            match validate_proposal_submission_document(coven_home, &conn, &document) {
                Ok(ScheduledSubmissionValidation::Verified) => {}
                Ok(ScheduledSubmissionValidation::Reject(_)) => {
                    rejection_only = true;
                }
                Err(error)
                    if error
                        .downcast_ref::<HistoricalDecisionReviewRequired>()
                        .is_some()
                        && proposal_retention_expired(coven_home, &conn, &document, now)? =>
                {
                    // This admits only proven-unapplied expiry, not approval.
                    // Its server-owned claim must still validate the full receipt.
                }
                Err(error) if invalid_scheduled_submission_authority(&error) => {
                    drop(conn);
                    quarantine_scheduler_candidate(coven_home, &path, &error);
                    continue;
                }
                Err(error) => {
                    drop(conn);
                    crate::daemon::append_daemon_recovery_log(
                        coven_home,
                        &format!(
                            "threads scheduler: submission receipt unavailable for {}: \
                             {error:#}; retained for retry",
                            path.display()
                        ),
                    );
                    continue;
                }
            }
        }
        checkpoint(Phase::SchedulerValidationReady);
        let mut opened_window =
            proposal_window_opened(&conn, &document.pending().id.0.to_string())?;
        let retention_expired =
            !rejection_only && proposal_retention_expired(coven_home, &conn, &document, now)?;
        checkpoint(Phase::SchedulerStoreCloseBegin);
        drop(conn);
        checkpoint(Phase::SchedulerStoreCloseReady);
        if document
            .scheduled()
            .is_some_and(|proposal| proposal.veto_deadline().is_some())
            && !opened_window
        {
            if let Err(error) = ensure_proposal_window_opened_audit(
                coven_home,
                document
                    .scheduled()
                    .expect("guard established scheduled proposal"),
                document.identity_evidence,
                document.auto_regression_evidence,
                now,
            ) {
                if invalid_scheduled_submission_authority(&error) {
                    quarantine_scheduler_candidate(coven_home, &path, &error);
                } else {
                    crate::daemon::append_daemon_recovery_log(
                        coven_home,
                        &format!(
                            "threads scheduler: proposal window audit failed for {}: \
                             {error:#}; retained for retry",
                            path.display()
                        ),
                    );
                }
                continue;
            }
            opened_window = true;
        }
        let mut revalidation_required = rejection_only
            || (opened_window
                && document
                    .scheduled()
                    .is_none_or(|proposal| proposal.veto_deadline().is_none()));
        if revalidation_required {
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads scheduler: proposal {} requires non-authorizing recovery \
                     through the terminal decision boundary",
                    path.display()
                ),
            );
        }
        let protected_targets = match pending_document_protected_targets(coven_home, &document) {
            Ok(targets) => targets,
            Err(error) if opened_window => {
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: live classification failed for opened proposal {}: \
                         {error:#}; recovering through the terminal decision boundary",
                        path.display()
                    ),
                );
                revalidation_required = true;
                Vec::new()
            }
            Err(error) => {
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: protected-target classification failed for {}: \
                         {error:#}; retained for retry",
                        path.display()
                    ),
                );
                continue;
            }
        };
        if !protected_targets.is_empty() || revalidation_required {
            if let Some(proposal) = document.scheduled().filter(|_| !rejection_only) {
                if let Err(error) = ensure_proposal_window_opened_audit(
                    coven_home,
                    proposal,
                    document.identity_evidence,
                    document.auto_regression_evidence,
                    now,
                ) {
                    crate::daemon::append_daemon_recovery_log(
                        coven_home,
                        &format!(
                            "threads scheduler: protected proposal window audit failed for {}: \
                             {error:#}; retained for retry",
                            path.display()
                        ),
                    );
                    continue;
                }
            }
            let proposal_id = document.pending().id.0.to_string();
            // Resume the durable verb so claim recovery reaches live reclassification
            // instead of conflicting with an interrupted approval request.
            let request = document.decision_request.as_ref();
            let decision = request.map_or("reject", |request| request.decision.as_str());
            let body = request
                .and_then(|request| request.rationale.as_ref())
                .map(|note| json!({ "note": note }).to_string());
            drop(proposal_guard.take());
            match decide_threads_proposal_automatic(
                coven_home,
                &proposal_id,
                decision,
                body.as_deref(),
            ) {
                Ok(response) if scheduler_response_completed(&response, &path) => completed += 1,
                Ok(response) => crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: proposal refusal failed for {}: \
                         HTTP {} {}; retained for retry",
                        path.display(),
                        response.status,
                        response.body
                    ),
                ),
                Err(error) => crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: proposal refusal failed for {}: \
                         {error:#}; retained for retry",
                        path.display()
                    ),
                ),
            }
            continue;
        }
        let scheduled_identity_evidence = document.identity_evidence;
        let scheduled_auto_regression_evidence = document.auto_regression_evidence;
        let (proposal_id, _staged_at, proposal, request) =
            match parse_scheduler_authority_document(&path, document) {
                Ok(parsed) => parsed,
                Err(error) => {
                    quarantine_scheduler_candidate(coven_home, &path, &error);
                    continue;
                }
            };
        let result = (|| -> Result<bool> {
            if let Some(request) = request {
                let body = request
                    .rationale
                    .map(|note| json!({ "note": note }).to_string());
                drop(proposal_guard.take());
                let response = decide_threads_proposal_automatic(
                    coven_home,
                    &proposal_id.to_string(),
                    &request.decision,
                    body.as_deref(),
                )?;
                return Ok(scheduler_response_completed(&response, &path));
            }
            if retention_expired {
                drop(proposal_guard.take());
                let response = expire_threads_proposal(coven_home, &proposal_id.to_string())?;
                if scheduler_response_completed(&response, &path) {
                    return Ok(true);
                }
                let reason = anyhow::anyhow!(
                    "expired proposal could not be terminally rejected: HTTP {} {}",
                    response.status,
                    response.body
                );
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: expiry failure for {}: {reason:#}; retained for retry",
                        path.display()
                    ),
                );
                return Ok(false);
            }
            let Some(proposal) = proposal else {
                return Ok(false);
            };
            ensure_proposal_window_opened_audit(
                coven_home,
                &proposal,
                scheduled_identity_evidence,
                scheduled_auto_regression_evidence,
                now,
            )?;
            let due = match &proposal.classification().approval_path {
                coven_threads_core::ApprovalPath::AutoRegression { veto: None } => true,
                coven_threads_core::ApprovalPath::AutoRegression { veto: Some(_) }
                | coven_threads_core::ApprovalPath::FamiliarCoherence { .. } => proposal
                    .veto_deadline()
                    .is_some_and(|deadline| now >= deadline),
                coven_threads_core::ApprovalPath::HumanApproval
                | coven_threads_core::ApprovalPath::HumanApprovalWithRationale => false,
            };
            if !due {
                return Ok(false);
            }
            drop(proposal_guard.take());
            let response = decide_threads_proposal_automatic(
                coven_home,
                &proposal_id.to_string(),
                "approve",
                None,
            )?;
            if scheduler_response_completed(&response, &path) {
                return Ok(true);
            }
            let reason = serde_json::from_str::<Value>(&response.body)
                .ok()
                .and_then(|body| body.get("why").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "unknown".to_string());
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads scheduler: due proposal {} did not terminalize: HTTP {} {reason}; \
                     retained for retry",
                    path.display(),
                    response.status
                ),
            );
            Ok(false)
        })();
        match result {
            Ok(true) => completed += 1,
            Ok(false) => {}
            Err(error) => crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads scheduler: scheduled proposal failed for {}: {error:#}",
                    path.display()
                ),
            ),
        }
    }
    if let Some(cursor) = last_cursor {
        checkpoint(Phase::SchedulerCursorBegin);
        write_scheduler_cursor(coven_home, &cursor)?;
        checkpoint(Phase::SchedulerCursorReady);
    }
    checkpoint(Phase::SchedulerPassReady);
    Ok(completed)
}

#[derive(Debug, Default)]
pub(super) struct DeferredScheduledSubmissions {
    pub(super) proposal_ids: BTreeSet<Uuid>,
    pub(super) paths: BTreeSet<PathBuf>,
}

pub(super) fn defer_scheduled_submission(
    deferred: &mut DeferredScheduledSubmissions,
    coven_home: &Path,
    proposal_id: Uuid,
    path: &Path,
    only_proposal: Option<Uuid>,
    error: anyhow::Error,
) -> Result<()> {
    if only_proposal.is_some() {
        return Err(error);
    }
    crate::daemon::append_daemon_recovery_log(
        coven_home,
        &format!("threads scheduler: {error:#}; retained for retry"),
    );
    deferred.proposal_ids.insert(proposal_id);
    deferred.paths.insert(path.to_path_buf());
    Ok(())
}

pub(super) fn recoverable_submission_append_failure(error: &anyhow::Error) -> bool {
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<rusqlite::Error>())
    {
        Some(rusqlite::Error::SqliteFailure(code, message)) => {
            code.code == rusqlite::ErrorCode::ConstraintViolation
                && code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
                && message.as_deref() == Some("Ward audit reservation is exhausted")
        }
        Some(_) => false,
        // This append helper's non-SQL errors are receipt validation/serialization.
        None => true,
    }
}

pub(super) fn reconcile_scheduled_submission_reservations(
    coven_home: &Path,
) -> Result<DeferredScheduledSubmissions> {
    let store_path = store_path(coven_home);
    let conn = store::open_store(&store_path)?;
    reconcile_scheduled_submission_reservations_with_conn(coven_home, &store_path, &conn, None)
}

pub(super) fn reconcile_scheduled_submission_reservations_with_conn(
    coven_home: &Path,
    store_path: &Path,
    conn: &rusqlite::Connection,
    only_proposal: Option<Uuid>,
) -> Result<DeferredScheduledSubmissions> {
    let prefix = format!(
        "{}%",
        crate::threads_gate::SCHEDULED_SUBMISSION_RECOVERY_PREFIX
    );
    let reservations = {
        let mut statement = conn.prepare(
            "SELECT token, purpose, reserved_bytes
             FROM coven_ward_audit_reservations
             WHERE purpose LIKE ?1",
        )?;
        let rows = statement
            .query_map([prefix], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let mut deferred = DeferredScheduledSubmissions::default();
    for (token, purpose, reserved_bytes) in reservations {
        let recovery = match crate::threads_gate::parse_scheduled_submission_recovery(&purpose) {
            Ok(Some(recovery)) => recovery,
            Ok(None) => continue,
            Err(error) => {
                conn.execute(
                    "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                    [&token],
                )
                .context("releasing malformed scheduled submission reservation")?;
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: discarded malformed scheduled submission \
                         reservation {token}: {error:#}"
                    ),
                );
                continue;
            }
        };
        let proposal_id = match Uuid::parse_str(recovery.proposal_id()) {
            Ok(proposal_id) => proposal_id,
            Err(error) => {
                conn.execute(
                    "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                    [&token],
                )
                .context("releasing invalid scheduled submission reservation")?;
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: discarded scheduled submission reservation \
                         {token} with invalid proposal id: {error}"
                    ),
                );
                continue;
            }
        };
        if only_proposal.is_some_and(|expected| expected != proposal_id) {
            continue;
        }
        let Some(path) = find_pending_proposal(coven_home, proposal_id)? else {
            conn.execute(
                "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                [&token],
            )
            .context("releasing orphaned scheduled submission reservation")?;
            continue;
        };
        let raw = match read_pending_proposal_file(&path) {
            Ok(raw) => raw,
            Err(error) => {
                defer_scheduled_submission(
                    &mut deferred,
                    coven_home,
                    proposal_id,
                    &path,
                    only_proposal,
                    error.context(format!(
                        "submission recovery read failed for {} (reservation {token})",
                        path.display()
                    )),
                )?;
                continue;
            }
        };
        if !recovery.matches_body(&raw) {
            conn.execute(
                "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                [&token],
            )
            .context("releasing divergent scheduled submission reservation")?;
            continue;
        }
        let document = match ProposalEnvelopeDocument::parse_preflighted(&raw) {
            Ok(document) => document,
            Err(error) => {
                defer_scheduled_submission(
                    &mut deferred,
                    coven_home,
                    proposal_id,
                    &path,
                    only_proposal,
                    error.context(format!(
                        "submission recovery parse failed for {} (reservation {token})",
                        path.display()
                    )),
                )?;
                continue;
            }
        };
        let Some(scheduled) = document.scheduled() else {
            conn.execute(
                "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                [&token],
            )
            .context("releasing non-scheduled submission reservation")?;
            continue;
        };
        if scheduled.pending().id.0 != proposal_id {
            defer_scheduled_submission(
                &mut deferred,
                coven_home,
                proposal_id,
                &path,
                only_proposal,
                anyhow::anyhow!(
                    "submission recovery id diverged for {} (reservation {token})",
                    path.display()
                ),
            )?;
            continue;
        }
        let receipt_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ward_audit
             WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
            [proposal_id.to_string()],
            |row| row.get(0),
        )?;
        if receipt_count == 0 {
            let required_bytes = match u64::try_from(reserved_bytes) {
                Ok(bytes) if bytes > 0 => bytes,
                _ => {
                    defer_scheduled_submission(
                        &mut deferred, coven_home, proposal_id, &path, only_proposal,
                        anyhow::anyhow!("submission recovery reservation {token} has invalid capacity {reserved_bytes} for {}", path.display()),
                    )?;
                    continue;
                }
            };
            let reservation = match store::WardAuditReservation::acquire(
                conn,
                store_path,
                &token,
                &purpose,
                required_bytes,
            ) {
                Ok(reservation) => reservation,
                Err(error) if store::ward_audit_capacity_failure(&error).is_some() => {
                    defer_scheduled_submission(
                        &mut deferred, coven_home, proposal_id, &path, only_proposal,
                        error.context(format!("submission recovery capacity admission failed for {} (reservation {token})", path.display())),
                    )?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Err(error) = crate::threads_gate::append_scheduled_submission_audit(
                reservation.connection(),
                scheduled,
                document.identity_evidence,
                document.auto_regression_evidence,
                recovery.familiar_id(),
                recovery.weave_hash(),
                recovery.window_replay_body(&raw),
            ) {
                reservation.release_if_unneeded()?;
                if !recoverable_submission_append_failure(&error) {
                    return Err(error);
                }
                defer_scheduled_submission(
                    &mut deferred,
                    coven_home,
                    proposal_id,
                    &path,
                    only_proposal,
                    error.context(format!(
                        "submission recovery append failed for {} (reservation {token})",
                        path.display()
                    )),
                )?;
                continue;
            }
            reservation.finish()?;
        } else {
            conn.execute(
                "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                [&token],
            )
            .context("releasing completed scheduled submission reservation")?;
        }
    }
    Ok(deferred)
}

#[cfg(test)]
pub(super) fn recover_proposal_claim(coven_home: &Path, claim_path: &Path) -> Result<bool> {
    let document = read_pending_proposal_document(claim_path)
        .with_context(|| format!("reading proposal claim {}", claim_path.display()))?;
    recover_proposal_claim_document(coven_home, claim_path, document)
}

pub(super) fn recover_proposal_claim_document(
    coven_home: &Path,
    claim_path: &Path,
    document: ProposalEnvelopeDocument,
) -> Result<bool> {
    let name = claim_path
        .file_name()
        .and_then(|name| name.to_str())
        .context("proposal claim filename is not UTF-8")?;
    let (_, suffix) = name
        .rsplit_once(".json.")
        .context("proposal claim filename lacks decision suffix")?;
    let decision = suffix
        .strip_suffix(".deciding")
        .filter(|decision| matches!(*decision, "approve" | "reject"))
        .context("proposal claim has unknown decision")?;
    let proposal_id = document.pending().id.0;
    let applying = document.decision_state;
    let request = document.decision_request;
    let body = request
        .and_then(|request| request.rationale)
        .or_else(|| applying.and_then(|state| state.rationale))
        .map(|note| json!({ "note": note }).to_string());
    let response = decide_threads_proposal_automatic(
        coven_home,
        &proposal_id.to_string(),
        decision,
        body.as_deref(),
    )?;
    Ok(scheduler_response_completed(&response, claim_path))
}

pub(super) fn ensure_proposal_window_opened_audit(
    coven_home: &Path,
    proposal: &crate::proposal_scheduler::ScheduledProposal,
    identity_evidence: Option<[u8; 32]>,
    auto_regression_evidence: Option<[u8; 32]>,
    now: time::OffsetDateTime,
) -> Result<()> {
    let conn = store::open_store(&store_path(coven_home))?;
    ensure_proposal_window_opened_audit_with_conn(
        coven_home,
        &conn,
        proposal,
        identity_evidence,
        auto_regression_evidence,
        now,
    )
}

pub(super) fn committed_opening_detail(
    classification: &coven_threads_core::ProposalClassification,
    deadline: time::OffsetDateTime,
    earliest_close: time::OffsetDateTime,
) -> coven_threads_core::ProposalWindowAuditDetail {
    coven_threads_core::ProposalWindowAuditDetail {
        approval_path_label: classification.approval_path.display_label().to_string(),
        deadline,
        earliest_close,
        evidence_replay_hash_hex: classification
            .evidence_replay_hash
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        affected_regions: classification
            .affected_regions
            .iter()
            .map(|region| region.as_str().to_string())
            .collect(),
    }
}

pub(super) fn ensure_proposal_window_opened_audit_with_conn(
    _coven_home: &Path,
    conn: &rusqlite::Connection,
    proposal: &crate::proposal_scheduler::ScheduledProposal,
    identity_evidence: Option<[u8; 32]>,
    auto_regression_evidence: Option<[u8; 32]>,
    now: time::OffsetDateTime,
) -> Result<()> {
    let (Some(deadline), Some(earliest_close)) =
        (proposal.veto_deadline(), proposal.earliest_close())
    else {
        return Ok(());
    };
    let pending = proposal.pending();
    if proposal_window_opened(conn, &pending.id.0.to_string())? {
        return Ok(());
    }
    let (familiar_id, weave_hash) = scheduled_submission_authority(
        conn,
        proposal,
        identity_evidence,
        auto_regression_evidence,
    )?;
    let targets: Vec<String> = pending
        .edits
        .iter()
        .map(|edit| edit.surface.as_str().to_string())
        .collect();
    let detail = committed_opening_detail(proposal.classification(), deadline, earliest_close);
    let detail = serde_json::to_string(&detail)?;
    let files_touched = serde_json::to_string(&targets)?;
    let submitted_at = pending
        .staged_at
        .format(&time::format_description::well_known::Rfc3339)?;
    let decided_at = now.format(&time::format_description::well_known::Rfc3339)?;
    conn.execute(
        "INSERT INTO ward_audit (
            event_type, proposal_id, familiar_id, ward_hash, decision, approver,
            detail, files_touched, channel, submitted_at, decided_at
         )
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11
         WHERE NOT EXISTS (
            SELECT 1 FROM ward_audit WHERE proposal_id = ?2 AND event_type = ?1
         )",
        rusqlite::params![
            coven_threads_core::AuditEventType::ProposalWindowOpened.tag(),
            pending.id.0.to_string(),
            familiar_id,
            weave_hash,
            "window-opened",
            Option::<String>::None,
            detail,
            files_touched,
            format!("{:?}", pending.channel).to_lowercase(),
            submitted_at,
            decided_at,
        ],
    )
    .context("appending proposal_window_opened audit")?;
    Ok(())
}

#[derive(Debug)]
pub(super) struct InvalidScheduledSubmissionAuthority(String);

impl std::fmt::Display for InvalidScheduledSubmissionAuthority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for InvalidScheduledSubmissionAuthority {}

pub(super) fn invalid_submission_authority(message: impl Into<String>) -> anyhow::Error {
    InvalidScheduledSubmissionAuthority(message.into()).into()
}

pub(super) fn invalid_scheduled_submission_authority(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<InvalidScheduledSubmissionAuthority>()
        .is_some()
}

pub(super) fn legacy_submission_authority(
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<()> {
    let (decision, tier) =
        match PendingReviewKind::from_stored_value(document.review_kind.as_deref()) {
            Some(PendingReviewKind::Coherence) => (
                "staged:coherence",
                Some(u8::from(ward::Tier::Reviewed).to_string()),
            ),
            Some(PendingReviewKind::Authority) => ("staged:authority", None),
            None => {
                return Err(invalid_submission_authority(
                    "legacy proposal review lane is invalid",
                ))
            }
        };
    if document.auto_regression_evidence.is_some() {
        return Err(invalid_submission_authority(
            "legacy proposals cannot carry AUTO submission authority",
        ));
    }
    let pending = document.pending();
    let targets = serde_json::to_string(
        &pending
            .edits
            .iter()
            .map(|edit| edit.surface.as_str())
            .collect::<Vec<_>>(),
    )?;
    let staged_at = pending
        .staged_at
        .format(&time::format_description::well_known::Rfc3339)?;
    let (count, familiar, matching): (i64, Option<String>, i64) = conn
        .query_row(
            "SELECT COUNT(*), MAX(familiar_id), COALESCE(SUM(
                 decision = ?2 AND approver IS NULL AND thread_id = ?3
                 AND submitted_at = ?4 AND decided_at = ?4 AND channel = ?5
                 AND files_touched = ?6 AND CAST(tier AS TEXT) IS ?7
                 AND typeof(ward_hash) = 'blob' AND length(ward_hash) = 32
                 AND detail IS NULL
             ), 0)
             FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
            rusqlite::params![
                pending.id.to_string(),
                decision,
                pending.thread_id.0.to_string(),
                staged_at,
                format!("{:?}", pending.channel).to_lowercase(),
                targets,
                tier,
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(submission_evidence_column_error)?;
    if count != 1
        || matching != 1
        || familiar
            .as_deref()
            .is_none_or(|id| crate::threads_gate::familiar_weave_id(id) != pending.familiar_id)
    {
        return Err(invalid_submission_authority(
            "legacy proposal requires exactly one matching original submission receipt",
        ));
    }
    Ok(())
}

pub(super) fn validate_legacy_submission_document(
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<()> {
    match legacy_submission_authority(conn, document) {
        Err(error)
            if invalid_scheduled_submission_authority(&error)
                && (document.decision_state.is_some()
                    || conn.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM ward_audit WHERE proposal_id = ?1
                             AND decision = 'proposal-apply-intent'
                         )",
                        [document.pending().id.to_string()],
                        |row| row.get::<_, bool>(0),
                    )?) =>
        {
            Err(HistoricalDecisionReviewRequired(
                "legacy submission receipt is invalid; existing apply evidence requires review",
            )
            .into())
        }
        result => result,
    }
}

pub(super) fn legacy_submission_preflight_response(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    path: &Path,
    document: &ProposalEnvelopeDocument,
) -> Result<Option<ApiResponse>> {
    match validate_legacy_submission_document(conn, document) {
        Ok(()) => Ok(None),
        Err(error) if error.is::<HistoricalDecisionReviewRequired>() => json_response(
            409,
            &json!({
                "blocked": true,
                "why": "proposal-decision-review-required",
                "proposalId": document.pending().id.to_string(),
                "terminal": false,
                "error": error.to_string(),
            }),
        )
        .map(Some),
        Err(error) if invalid_scheduled_submission_authority(&error) => {
            let quarantine =
                crate::proposal_store::quarantine(coven_home, path, "submission-receipt")?;
            json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-submission-receipt-invalid",
                    "proposalId": document.pending().id.to_string(),
                    "quarantined": true,
                    "quarantinePath": quarantine.map(|path| path.display().to_string()),
                    "error": error.to_string(),
                }),
            )
            .map(Some)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn scheduled_submission_authority(
    conn: &rusqlite::Connection,
    proposal: &crate::proposal_scheduler::ScheduledProposal,
    identity_evidence: Option<[u8; 32]>,
    auto_regression_evidence: Option<[u8; 32]>,
) -> Result<(String, Vec<u8>)> {
    scheduled_submission_authority_inner(
        conn,
        proposal,
        identity_evidence,
        auto_regression_evidence,
        None,
    )
}

pub(super) fn scheduled_submission_authority_for_document(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<(String, Vec<u8>)> {
    scheduled_submission_authority_inner(
        conn,
        document
            .scheduled()
            .context("submission receipt requires a scheduled proposal")?,
        document.identity_evidence,
        document.auto_regression_evidence,
        Some((coven_home, document)),
    )
}

pub(super) enum ScheduledSubmissionValidation {
    Verified,
    Reject(ScheduledSubmissionRejection),
}

pub(super) enum ScheduledSubmissionRejection {
    OpenedWindow(OpenedWindowRejectionProof),
    AutoRegression(AutoRegressionRejectionProof),
}

pub(super) struct AutoRegressionRejectionProof {
    pub(super) familiar_id: String,
    pub(super) weave_hash: Vec<u8>,
    pub(super) why: &'static str,
    pub(super) close_reason: coven_threads_core::WindowCloseReason,
}

pub(super) struct OpenedWindowRejectionProof {
    pub(super) opened: ProposalWindowContext,
    pub(super) approval_path_label: String,
}

pub(super) struct RecordedOpenedWindow {
    pub(super) familiar_id: String,
    pub(super) weave_hash: Vec<u8>,
    pub(super) detail: String,
    pub(super) files_touched: String,
    pub(super) channel: String,
    pub(super) submitted_at: String,
    pub(super) decided_at: String,
    pub(super) decision: String,
    pub(super) approver: Option<String>,
    pub(super) thread_id: Option<String>,
}

pub(super) fn validate_proposal_submission_document(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<ScheduledSubmissionValidation> {
    if document.scheduled().is_none() {
        validate_legacy_submission_document(conn, document)?;
        return Ok(ScheduledSubmissionValidation::Verified);
    }
    match scheduled_submission_authority_for_document(coven_home, conn, document) {
        Ok(_) => Ok(ScheduledSubmissionValidation::Verified),
        Err(error) if invalid_scheduled_submission_authority(&error) => {
            rejection_only_submission_proof(coven_home, conn, document)?
                .map(ScheduledSubmissionValidation::Reject)
                .ok_or(error)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn rejection_only_submission_proof(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<Option<ScheduledSubmissionRejection>> {
    if let Some(proof) = opened_window_rejection_proof(conn, document)? {
        return Ok(Some(ScheduledSubmissionRejection::OpenedWindow(proof)));
    }
    Ok(auto_regression_rejection_proof(coven_home, conn, document)?
        .map(ScheduledSubmissionRejection::AutoRegression))
}

pub(super) fn submission_evidence_column_error(error: rusqlite::Error) -> anyhow::Error {
    match error {
        error @ (rusqlite::Error::InvalidColumnType(..)
        | rusqlite::Error::FromSqlConversionFailure(..)
        | rusqlite::Error::IntegralValueOutOfRange(..)
        | rusqlite::Error::QueryReturnedNoRows) => invalid_submission_authority(format!(
            "original submission evidence is invalid: {error}"
        )),
        error => anyhow::Error::new(error).context("loading original submission evidence"),
    }
}

pub(super) fn original_submission_detail(
    conn: &rusqlite::Connection,
    pending: &coven_threads_core::PendingProposal,
) -> Result<Value> {
    let id = pending.id.to_string();
    let (detail, receipt_thread, receipt_decision, receipt_approver, receipt_decided_at): (
        String,
        Option<String>,
        String,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT detail, thread_id, decision, approver, decided_at FROM ward_audit
         WHERE proposal_id = ?1 AND event_type = 'proposal_submitted' LIMIT 1",
            [&id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .map_err(submission_evidence_column_error)?;
    let staged_at = pending
        .staged_at
        .format(&time::format_description::well_known::Rfc3339)?;
    let thread_id = pending.thread_id.0.to_string();
    if receipt_thread.as_deref() != Some(thread_id.as_str())
        || receipt_decision != "staged:scheduled"
        || receipt_approver.is_some()
        || receipt_decided_at != staged_at
    {
        return Err(invalid_submission_authority(
            "original submission provenance does not match the scheduled proposal",
        ));
    }
    serde_json::from_str(&detail).map_err(|error| {
        invalid_submission_authority(format!("original submission detail is invalid: {error}"))
    })
}

pub(super) fn opened_window_rejection_proof(
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<Option<OpenedWindowRejectionProof>> {
    let Some(scheduled) = document.scheduled() else {
        return Ok(None);
    };
    if document.review_kind.is_some()
        || document.decision_state.is_some()
        || scheduled.veto_deadline().is_some()
        || !matches!(
            scheduled.classification().approval_path,
            coven_threads_core::ApprovalPath::HumanApproval
                | coven_threads_core::ApprovalPath::HumanApprovalWithRationale
        )
    {
        return Ok(None);
    }
    let id = document.pending().id.to_string();
    let (openings, has_intent): (i64, bool) = conn.query_row(
        "SELECT COUNT(*), EXISTS (
             SELECT 1 FROM ward_audit WHERE proposal_id = ?1
             AND decision = 'proposal-apply-intent'
         ) FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_window_opened'",
        [&id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if openings != 1 || has_intent {
        return Ok(None);
    }
    let receipt = original_submission_detail(conn, document.pending())?;
    let classification = receipt.get("classification").ok_or_else(|| {
        invalid_submission_authority("original submission classification is missing")
    })?;
    let classification: coven_threads_core::ProposalClassification =
        serde_json::from_value(classification.clone()).map_err(|error| {
            invalid_submission_authority(format!("original classification is invalid: {error}"))
        })?;
    // Reconstruct only to prove the original receipt. This value never enters
    // execution or replaces the contradictory on-disk proposal.
    let original = crate::proposal_scheduler::ScheduledProposal::try_new(
        scheduled.pending().clone(),
        classification,
        scheduled.materialized_diff().clone(),
    )
    .map_err(|error| {
        invalid_submission_authority(format!(
            "original scheduled authority is invalid: {error:#}"
        ))
    })?;
    if original.veto_deadline().is_none() || original.earliest_close().is_none() {
        return Ok(None);
    }
    let mut without_path_change = scheduled.classification().clone();
    without_path_change.approval_path = original.classification().approval_path.clone();
    if serde_json::to_value(&without_path_change)?
        != serde_json::to_value(original.classification())?
    {
        return Ok(None);
    }
    let (familiar_id, weave_hash) = match scheduled_submission_authority(
        conn,
        &original,
        document.identity_evidence,
        document.auto_regression_evidence,
    ) {
        Ok(authority) => authority,
        Err(error)
            if error
                .downcast_ref::<HistoricalDecisionReviewRequired>()
                .is_some() =>
        {
            return Err(invalid_submission_authority(
                "original opened-window receipt lacks a bound current identity record",
            ));
        }
        Err(error) => return Err(error),
    };
    original_opened_window_proof(conn, &original, familiar_id, weave_hash).map(Some)
}

pub(super) fn original_opened_window_proof(
    conn: &rusqlite::Connection,
    original: &crate::proposal_scheduler::ScheduledProposal,
    familiar_id: String,
    weave_hash: Vec<u8>,
) -> Result<OpenedWindowRejectionProof> {
    let id = original.pending().id.to_string();
    let staged_at = original
        .pending()
        .staged_at
        .format(&time::format_description::well_known::Rfc3339)?;
    let (Some(deadline), Some(earliest_close)) =
        (original.veto_deadline(), original.earliest_close())
    else {
        return Err(invalid_submission_authority(
            "original window has no scheduled deadlines",
        ));
    };
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",
        [&id], |row| row.get(0),
    )?;
    if count != 1 {
        return Err(invalid_submission_authority(
            "original window requires exactly one opening",
        ));
    }
    let opened = conn
        .query_row(
            "SELECT familiar_id, ward_hash, detail, files_touched, channel, submitted_at,
                    decided_at, decision, approver, thread_id
             FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_window_opened'",
            [&id],
            |row| {
                Ok(RecordedOpenedWindow {
                    familiar_id: row.get(0)?,
                    weave_hash: row.get(1)?,
                    detail: row.get(2)?,
                    files_touched: row.get(3)?,
                    channel: row.get(4)?,
                    submitted_at: row.get(5)?,
                    decided_at: row.get(6)?,
                    decision: row.get(7)?,
                    approver: row.get(8)?,
                    thread_id: row.get(9)?,
                })
            },
        )
        .map_err(submission_evidence_column_error)?;
    let targets: Vec<String> = serde_json::from_str(&opened.files_touched).map_err(|error| {
        invalid_submission_authority(format!("original window targets are invalid: {error}"))
    })?;
    let expected_targets: Vec<&str> = original
        .pending()
        .edits
        .iter()
        .map(|edit| edit.surface.as_str())
        .collect();
    let format = time::format_description::well_known::Rfc3339;
    let opened_at = time::OffsetDateTime::parse(&opened.decided_at, &format).map_err(|error| {
        invalid_submission_authority(format!("original window time is invalid: {error}"))
    })?;
    let label = original.classification().approval_path.display_label();
    let expected_detail =
        committed_opening_detail(original.classification(), deadline, earliest_close);
    let detail: Value = serde_json::from_str(&opened.detail).map_err(|error| {
        invalid_submission_authority(format!("original window detail is invalid: {error}"))
    })?;
    if opened.familiar_id != familiar_id
        || opened.weave_hash != weave_hash
        || targets != expected_targets
        || opened.channel != format!("{:?}", original.pending().channel).to_lowercase()
        || opened.submitted_at != staged_at
        || opened_at < original.pending().staged_at
        || opened.decision != "window-opened"
        || opened.approver.is_some()
        || opened.thread_id.is_some()
        || detail != serde_json::to_value(expected_detail)?
    {
        return Err(invalid_submission_authority(
            "original opened window does not match its complete submission authority",
        ));
    }
    Ok(OpenedWindowRejectionProof {
        opened: ProposalWindowContext {
            familiar_id,
            weave_hash,
        },
        approval_path_label: label.to_string(),
    })
}

pub(super) fn auto_regression_rejection_proof(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<Option<AutoRegressionRejectionProof>> {
    let Some(scheduled) = document.scheduled().filter(|proposal| {
        matches!(
            proposal.classification().approval_path,
            coven_threads_core::ApprovalPath::AutoRegression { .. }
        )
    }) else {
        return Ok(None);
    };
    if document.review_kind.is_some() || document.decision_state.is_some() {
        return Ok(None);
    }
    let has_intent: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM ward_audit WHERE proposal_id=?1 AND decision='proposal-apply-intent')",
        [document.pending().id.to_string()], |row| row.get(0),
    )?;
    if has_intent {
        return Ok(None);
    }
    let receipt = original_submission_detail(conn, document.pending())?;
    let Some(original) = receipt.get("autoRegressionEvidence") else {
        return Ok(None);
    };
    let original: [u8; 32] = serde_json::from_value(original.clone()).map_err(|error| {
        invalid_submission_authority(format!(
            "original AUTO receipt evidence is invalid: {error}"
        ))
    })?;
    if document.auto_regression_evidence == Some(original) {
        return Ok(None);
    }
    let (familiar_id, weave_hash) = scheduled_submission_authority(
        conn,
        scheduled,
        document.identity_evidence,
        Some(original),
    )?;
    if scheduled.veto_deadline().is_some() {
        original_opened_window_proof(conn, scheduled, familiar_id.clone(), weave_hash.clone())?;
    } else if proposal_window_opened(conn, &document.pending().id.to_string())? {
        return Err(invalid_submission_authority(
            "no-window AUTO receipt has contradictory opening history",
        ));
    }
    let authority_error = |error: anyhow::Error| {
        if proposal_authority_read_failure(&error) {
            error
        } else {
            invalid_submission_authority(format!(
                "original AUTO authority cannot be proven: {error:#}"
            ))
        }
    };
    if human_familiar_id_for_weave(coven_home, document.pending().familiar_id)
        .map_err(authority_error)?
        .as_deref()
        != Some(&familiar_id)
    {
        return Err(invalid_submission_authority(
            "contradictory AUTO evidence has no matching live familiar authority",
        ));
    }
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
    let Some(config) = ward::WardConfig::load(&workspace).map_err(authority_error)? else {
        return Err(invalid_submission_authority(
            "contradictory AUTO evidence has no live Ward authority",
        ));
    };
    // A changed copy can justify rejection only when the original, fully bound
    // receipt still replays. Neither the receipt nor the executable envelope is rewritten.
    if let Err((reason, _)) = revalidate_auto_regression_evidence(&config, document, original) {
        return Err(invalid_submission_authority(format!(
            "original AUTO commitment cannot replay contradictory evidence: {reason}"
        )));
    }
    let (why, close_reason) = if document.auto_regression_evidence.is_none() {
        (
            "proposal-auto-regression-unavailable",
            coven_threads_core::WindowCloseReason::RevalidationFailed,
        )
    } else {
        (
            "proposal-auto-regression-evidence-diverged",
            coven_threads_core::WindowCloseReason::EvidenceDiverged,
        )
    };
    Ok(Some(AutoRegressionRejectionProof {
        familiar_id,
        weave_hash,
        why,
        close_reason,
    }))
}

pub(super) fn historical_submission_identity_is_bound(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<bool> {
    let request = document.decision_request.as_ref();
    let applying = document.decision_state.as_ref();
    let Some(decision) = request
        .map(|request| proposal_reservation_decision(&request.decision, request.expired))
        .or_else(|| applying.map(|applying| applying.decision.clone()))
    else {
        return Ok(false);
    };
    let proposal_id = document.pending().id.to_string();
    let origin =
        match trusted_decision_approver(conn, &proposal_id, &decision, request, applying.is_some())
        {
            Ok(origin) => origin,
            Err(error)
                if invalid_proposal_decision_origin(&error)
                    || error
                        .downcast_ref::<HistoricalDecisionReviewRequired>()
                        .is_some() =>
            {
                return Ok(false)
            }
            Err(error) => return Err(error),
        };
    if origin == TrustedProposalDecisionOrigin::Expiry {
        return Ok(true);
    }
    if !matches!(
        origin,
        TrustedProposalDecisionOrigin::Legacy | TrustedProposalDecisionOrigin::HistoricalRequest
    ) {
        return Ok(false);
    }
    let Some(applying) = applying.filter(|applying| applying.baseline_snapshot.is_some()) else {
        return Ok(false);
    };
    let Some(intent) = load_proposal_apply_intent(conn, &proposal_id)? else {
        return Ok(false);
    };
    if intent.state != *applying {
        return Ok(false);
    }
    let familiar_id = human_familiar_id_for_weave(coven_home, document.pending().familiar_id)?
        .context("historical submission familiar is unavailable")?;
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
    let config =
        ward::WardConfig::load(&workspace)?.context("historical submission Ward is unavailable")?;
    let baselines = proposal_recovery_baselines(
        conn,
        &familiar_id,
        document.pending(),
        applying,
        ProposalRecoveryVersion::V3,
    )?;
    let commitment = proposal_recovery_commitment(
        &config,
        document,
        ProposalRecoveryContext {
            coven_home,
            workspace: &workspace,
            familiar_id: &familiar_id,
            authorization: &authorization_from_writer(&document.pending().writer),
            baseline_snapshot: &baselines,
            identity_context: None,
            require_bound_identity_context: false,
            version: ProposalRecoveryVersion::V3,
        },
    )?;
    Ok(commitment == applying.recovery_commitment)
}

pub(super) fn scheduled_submission_authority_inner(
    conn: &rusqlite::Connection,
    proposal: &crate::proposal_scheduler::ScheduledProposal,
    identity_evidence: Option<[u8; 32]>,
    auto_regression_evidence: Option<[u8; 32]>,
    recovery: Option<(&Path, &ProposalEnvelopeDocument)>,
) -> Result<(String, Vec<u8>)> {
    let pending = proposal.pending();
    let targets: Vec<String> = pending
        .edits
        .iter()
        .map(|edit| edit.surface.as_str().to_string())
        .collect();
    let submission_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit
         WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
        [pending.id.0.to_string()],
        |row| row.get(0),
    )?;
    if submission_count != 1 {
        return Err(invalid_submission_authority(
            "scheduled proposal must have exactly one submission receipt",
        ));
    }
    let (familiar_id, weave_hash, detail, files_touched, channel, submitted_at): (
        String,
        Vec<u8>,
        String,
        String,
        String,
        String,
    ) = match conn.query_row(
        "SELECT familiar_id, ward_hash, detail, files_touched, channel, submitted_at
             FROM ward_audit
             WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'
             LIMIT 1",
        [pending.id.0.to_string()],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    ) {
        Ok(receipt) => receipt,
        Err(
            error @ (rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::IntegralValueOutOfRange(..)
            | rusqlite::Error::QueryReturnedNoRows),
        ) => {
            return Err(invalid_submission_authority(format!(
                "scheduled proposal submission receipt is invalid: {error}"
            )));
        }
        Err(error) => {
            return Err(error).context("loading scheduled proposal submission receipt");
        }
    };
    if crate::threads_gate::familiar_weave_id(&familiar_id) != pending.familiar_id {
        return Err(invalid_submission_authority(
            "scheduled proposal submission familiar does not match its pending envelope",
        ));
    }
    if weave_hash.len() != 32 {
        return Err(invalid_submission_authority(
            "scheduled proposal submission weave hash is not a SHA-256 digest",
        ));
    }
    let expected_detail = crate::threads_gate::scheduled_submission_detail(
        proposal,
        identity_evidence,
        auto_regression_evidence,
    );
    let mut recorded_detail: Value = serde_json::from_str(&detail).map_err(|error| {
        invalid_submission_authority(format!(
            "scheduled proposal submission detail is invalid: {error}"
        ))
    })?;
    if let Some(binding) = recorded_detail
        .as_object_mut()
        .and_then(|d| d.remove("windowReplayV1"))
    {
        if !binding
            .as_str()
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            || proposal.veto_deadline().is_none()
        {
            return Err(invalid_submission_authority(
                "invalid window replay binding",
            ));
        }
        let retained: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM coven_window_replay r JOIN ward_audit a ON a.id=r.submission_id
              WHERE r.proposal_id=?1 AND a.proposal_id=r.proposal_id AND a.event_type='proposal_submitted')",
            [pending.id.to_string()],
            |row| row.get(0),
        )?;
        if !retained {
            return Err(invalid_submission_authority(
                "missing bound window replay record",
            ));
        }
    }
    if auto_regression_evidence.is_none()
        && !matches!(
            proposal.classification().approval_path,
            coven_threads_core::ApprovalPath::AutoRegression { .. }
        )
        && recorded_detail.get("autoRegressionEvidence") == Some(&Value::Null)
    {
        recorded_detail
            .as_object_mut()
            .expect("field requires object")
            .remove("autoRegressionEvidence");
    }
    if recorded_detail != expected_detail {
        let mut historical_detail = expected_detail.clone();
        historical_detail
            .as_object_mut()
            .expect("submission detail is an object")
            .remove("identity_evidence");
        if recorded_detail != historical_detail {
            return Err(invalid_submission_authority(
                "scheduled proposal authority diverges from its submission receipt",
            ));
        }
        let identity_bound = match recovery {
            Some((home, document)) => {
                historical_submission_identity_is_bound(home, conn, document)?
            }
            None => false,
        };
        if !identity_bound {
            return Err(HistoricalDecisionReviewRequired(
                "older submission receipt requires a bound v3 apply intent or a new proposal",
            )
            .into());
        }
    }
    let recorded_targets: Vec<String> = serde_json::from_str(&files_touched).map_err(|error| {
        invalid_submission_authority(format!(
            "scheduled proposal submission targets are invalid: {error}"
        ))
    })?;
    if recorded_targets != targets {
        return Err(invalid_submission_authority(
            "scheduled proposal targets diverge from its submission receipt",
        ));
    }
    if channel != format!("{:?}", pending.channel).to_lowercase() {
        return Err(invalid_submission_authority(
            "scheduled proposal channel diverges from its submission receipt",
        ));
    }
    let expected_submitted_at = pending
        .staged_at
        .format(&time::format_description::well_known::Rfc3339)?;
    if submitted_at != expected_submitted_at {
        return Err(invalid_submission_authority(
            "scheduled proposal staged time diverges from its submission receipt",
        ));
    }
    Ok((familiar_id, weave_hash))
}

pub(super) struct PendingDecisionClaim {
    pub(super) path: PathBuf,
    pub(super) original_path: PathBuf,
    pub(super) preserve: bool,
    pub(super) recovery: bool,
    pub(super) request_preexisting: bool,
}

pub(super) struct PendingDecisionClaimRequest<'a> {
    pub(super) audit_conn: &'a rusqlite::Connection,
    pub(super) decision: &'a str,
    pub(super) expired: bool,
    pub(super) new_request: Option<&'a ProposalDecisionRequest>,
    pub(super) expiry_recovery_prevalidated: bool,
    pub(super) now: time::OffsetDateTime,
}

#[derive(Debug)]
pub(super) struct ProposalRevisionMismatch;

impl std::fmt::Display for ProposalRevisionMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("proposal revision does not match inspected revision")
    }
}

impl std::error::Error for ProposalRevisionMismatch {}

#[derive(Debug)]
pub(super) struct ProposalExpiredBeforeClaim;

impl std::fmt::Display for ProposalExpiredBeforeClaim {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("proposal expired before the decision claim was committed")
    }
}

impl std::error::Error for ProposalExpiredBeforeClaim {}

#[derive(Debug)]
pub(super) struct ProposalDecisionRequestPossiblyPersisted;

impl std::fmt::Display for ProposalDecisionRequestPossiblyPersisted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("proposal decision request may already be durable")
    }
}

impl std::error::Error for ProposalDecisionRequestPossiblyPersisted {}

pub(super) fn inspect_proposal_decision_document(
    coven_home: &Path,
    proposal_id: Uuid,
) -> (bool, Option<PathBuf>, Option<ProposalEnvelopeDocument>) {
    let claim = find_any_pending_decision_claim(coven_home, &proposal_id.to_string());
    let (is_claim, path) = match claim {
        Some((path, _)) => (true, Some(path)),
        None => (
            false,
            find_pending_proposal(coven_home, proposal_id)
                .ok()
                .flatten(),
        ),
    };
    let document = path
        .as_ref()
        .and_then(|path| read_pending_proposal_file(path).ok())
        .and_then(|raw| ProposalEnvelopeDocument::parse_preflighted(&raw).ok());
    (is_claim, path, document)
}

pub(super) fn release_superseded_proposal_reservations(
    conn: &rusqlite::Connection,
    proposal_id: Uuid,
) -> Result<()> {
    for decision in ["approve", "reject"] {
        conn.execute(
            "DELETE FROM coven_ward_audit_reservations
             WHERE token = ?1
               AND NOT EXISTS (
                   SELECT 1
                   FROM temp.coven_active_ward_audit_reservation
                   WHERE token = ?1
               )",
            [format!("proposal:{proposal_id}:{decision}")],
        )
        .context("releasing superseded proposal audit reservation")?;
    }
    Ok(())
}

pub(super) fn proposal_expiry_request(
    document: &ProposalEnvelopeDocument,
) -> Result<ProposalDecisionRequest> {
    Ok(ProposalDecisionRequest {
        decision: "reject".to_string(),
        rationale: None,
        claimed_at: document
            .pending()
            .staged_at
            .checked_add(time::Duration::days(
                crate::proposal_store::PENDING_PROPOSAL_RETENTION_DAYS,
            ))
            .context("proposal retention deadline overflowed")?,
        expected_revision: None,
        revision_required: false,
        expired: true,
        replacement_proposal_id: None,
        replacement_proposal_revision: None,
        decision_actor: None,
    })
}

pub(super) fn bound_proposal_expiry_transition(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<Option<ProposalDecisionRequest>> {
    use rusqlite::OptionalExtension;

    let proposal_id = document.pending().id.to_string();
    let expiry_request = proposal_expiry_request(document)?;
    let expiry_purpose = bound_proposal_decision_purpose("proposal-expiry", &expiry_request)?;
    if document.decision_request.as_ref() == Some(&expiry_request)
        && document.decision_state.is_none()
    {
        let bound: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM coven_ward_audit_reservations
             WHERE token = ?1 AND purpose = ?2)",
            rusqlite::params![format!("proposal:{proposal_id}:expiry"), expiry_purpose],
            |row| row.get(0),
        )?;
        return Ok(bound.then_some(expiry_request));
    }
    let request = document.decision_request.as_ref();
    if request.is_some_and(|request| request.expired) {
        return Ok(None);
    }
    let Some(decision) = request
        .map(|request| request.decision.as_str())
        .or_else(|| {
            document
                .decision_state
                .as_ref()
                .map(|state| state.decision.as_str())
        })
    else {
        return Ok(None);
    };
    let marker = format!("|superseded-by:{expiry_purpose}");
    let purpose: Option<String> = conn
        .query_row(
            "SELECT purpose FROM coven_ward_audit_reservations WHERE token = ?1",
            [format!("proposal:{proposal_id}:{decision}")],
            |row| row.get(0),
        )
        .optional()
        .context("loading superseded proposal authority")?;
    let Some(original_purpose) = purpose
        .as_deref()
        .and_then(|purpose| purpose.strip_suffix(&marker))
    else {
        return Ok(None);
    };
    let origin = match trusted_decision_approver_for_purpose(
        conn,
        &proposal_id,
        decision,
        request,
        document.decision_state.is_some(),
        original_purpose,
    ) {
        Ok(origin) => origin,
        Err(error) if invalid_proposal_decision_origin(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    // The marker transfers terminal authority, never permission to resume the
    // old write. Recheck the bound intent and before-images before consuming it.
    Ok(
        proposal_recovery_is_proven_unapplied_with_origin(coven_home, conn, document, Some(origin))
            .then_some(expiry_request),
    )
}

pub(super) fn mark_proposal_reservations_superseded_by_expiry(
    conn: &rusqlite::Connection,
    proposal_id: &str,
    expiry_purpose: &str,
) -> Result<()> {
    let marker = format!("|superseded-by:{expiry_purpose}");
    conn.execute(
        "UPDATE coven_ward_audit_reservations
         SET reserved_bytes = 0,
             purpose = CASE
                 WHEN purpose LIKE '%' || ?3 THEN purpose
                 ELSE purpose || ?3
             END
         WHERE token IN (?1, ?2)",
        rusqlite::params![
            format!("proposal:{proposal_id}:approve"),
            format!("proposal:{proposal_id}:reject"),
            marker,
        ],
    )
    .context("marking superseded proposal reservation capacity for expiry")?;
    Ok(())
}

pub(super) fn release_terminal_proposal_reservations(
    conn: &rusqlite::Connection,
    proposal_id: Uuid,
) -> Result<()> {
    for decision in ["approve", "reject", "expiry"] {
        conn.execute(
            "DELETE FROM coven_ward_audit_reservations
             WHERE token = ?1
               AND NOT EXISTS (
                   SELECT 1
                   FROM temp.coven_active_ward_audit_reservation
                   WHERE token = ?1
               )",
            [format!("proposal:{proposal_id}:{decision}")],
        )
        .context("releasing terminal proposal audit reservation")?;
    }
    Ok(())
}

pub(super) fn proposal_reservation_decision(decision: &str, expired: bool) -> String {
    if expired {
        return "expiry".to_string();
    }
    decision.to_string()
}

impl PendingDecisionClaim {
    pub(super) fn acquire(
        coven_home: &Path,
        proposal_id: Uuid,
        request: PendingDecisionClaimRequest<'_>,
    ) -> Result<Option<Self>> {
        let PendingDecisionClaimRequest {
            audit_conn,
            decision,
            expired,
            new_request,
            expiry_recovery_prevalidated,
            now,
        } = request;
        if let Some((path, claimed_decision)) =
            find_any_pending_decision_claim(coven_home, &proposal_id.to_string())
        {
            let suffix = format!(".{claimed_decision}.deciding");
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .context("proposal decision claim has a non-utf8 filename")?;
            let original_name = file_name
                .strip_suffix(&suffix)
                .context("proposal decision claim has an invalid suffix")?;
            let original_path = path.with_file_name(original_name);
            let raw = read_pending_proposal_file(&path)
                .with_context(|| format!("reading pending proposal claim {}", path.display()))?;
            let mut document = ProposalEnvelopeDocument::parse_preflighted(&raw)
                .context("parsing pending proposal claim before decision recovery")?;
            drop(raw);
            if !expired && proposal_retention_expired(coven_home, audit_conn, &document, now)? {
                return Err(ProposalExpiredBeforeClaim.into());
            }
            if expired {
                let request_preexisting = document
                    .decision_request
                    .as_ref()
                    .is_some_and(|request| request.expired);
                anyhow::ensure!(
                    expiry_recovery_prevalidated,
                    "proposal expiry recovery was not validated before authority supersession"
                );
                document.decision_state = None;
                document.decision_request = Some(
                    new_request
                        .cloned()
                        .or_else(|| {
                            document
                                .decision_request
                                .clone()
                                .filter(|request| request.expired)
                        })
                        .context("terminal expiry lacks a server-owned decision request")?,
                );
                let body = document.serialize_with_decision(
                    document.decision_request.as_ref(),
                    document.decision_state.as_ref(),
                )?;
                crate::proposal_store::replace_existing_for_terminal_decision(&path, &body)
                    .context(ProposalDecisionRequestPossiblyPersisted)?;
                let expiry_path =
                    original_path.with_file_name(format!("{original_name}.reject.deciding"));
                if path != expiry_path {
                    crate::proposal_store::rename_existing(&path, &expiry_path)
                        .with_context(|| {
                            format!(
                                "reclaiming pending proposal {} for terminal expiry",
                                path.display()
                            )
                        })
                        .context(ProposalDecisionRequestPossiblyPersisted)?;
                }
                return Ok(Some(Self {
                    path: expiry_path,
                    original_path,
                    preserve: false,
                    recovery: true,
                    request_preexisting,
                }));
            }
            if claimed_decision != decision {
                anyhow::bail!("proposal is already claimed for {claimed_decision}, not {decision}");
            }
            return Ok(Some(Self {
                original_path,
                path,
                preserve: false,
                recovery: true,
                request_preexisting: document.decision_request.is_some(),
            }));
        }

        let Some(original_path) = find_pending_proposal(coven_home, proposal_id)? else {
            return Ok(None);
        };
        let file_name = original_path
            .file_name()
            .and_then(|name| name.to_str())
            .context("pending proposal has a non-utf8 filename")?;
        let path = original_path.with_file_name(format!("{file_name}.{decision}.deciding"));
        let raw = read_pending_proposal_file(&original_path)
            .with_context(|| format!("reading pending proposal {}", original_path.display()))?;
        let mut document = ProposalEnvelopeDocument::parse_preflighted(&raw)
            .context("parsing pending proposal before decision claim")?;
        drop(raw);
        let request_preexisting = document
            .decision_request
            .as_ref()
            .is_some_and(|request| !expired || request.expired);
        if !expired && proposal_retention_expired(coven_home, audit_conn, &document, now)? {
            return Err(ProposalExpiredBeforeClaim.into());
        }
        if expired {
            anyhow::ensure!(
                expiry_recovery_prevalidated,
                "proposal expiry recovery was not validated before authority supersession"
            );
            document.decision_state = None;
            document.decision_request = Some(
                new_request
                    .cloned()
                    .or_else(|| {
                        document
                            .decision_request
                            .clone()
                            .filter(|request| request.expired)
                    })
                    .context("terminal expiry lacks a server-owned decision request")?,
            );
        } else if document.decision_request.is_none() {
            let new_request =
                new_request.context("new proposal decision lacks its planned request")?;
            if let Some(expected_revision) = new_request.expected_revision.as_deref() {
                if document.revision()? != expected_revision {
                    return Err(ProposalRevisionMismatch.into());
                }
            }
            document.decision_request = Some(new_request.clone());
        }
        let body = document.serialize_with_decision(
            document.decision_request.as_ref(),
            document.decision_state.as_ref(),
        )?;
        if decision == "reject" {
            crate::proposal_store::replace_existing_for_terminal_decision(&original_path, &body)
                .context(ProposalDecisionRequestPossiblyPersisted)?;
        } else {
            crate::proposal_store::replace_existing(&original_path, &body)
                .context(ProposalDecisionRequestPossiblyPersisted)?;
        }
        crate::proposal_store::rename_existing(&original_path, &path)
            .with_context(|| {
                format!(
                    "claiming pending proposal {} as {}",
                    original_path.display(),
                    path.display()
                )
            })
            .context(ProposalDecisionRequestPossiblyPersisted)?;
        Ok(Some(Self {
            path,
            original_path,
            preserve: false,
            recovery: false,
            request_preexisting,
        }))
    }

    pub(super) fn preserve(&mut self) {
        self.preserve = true;
    }

    fn consume(&mut self) -> Result<()> {
        crate::proposal_store::remove_existing(&self.path)
            .with_context(|| format!("removing proposal decision claim {}", self.path.display()))?;
        self.preserve = true;
        Ok(())
    }

    fn restore_pending(&mut self, document: &ProposalEnvelopeDocument) -> Result<()> {
        let body = document.serialize_with_decision(None, None)?;
        crate::proposal_store::replace_existing(&self.path, &body)?;
        crate::proposal_store::rename_existing(&self.path, &self.original_path).with_context(
            || {
                format!(
                    "restoring proposal decision claim {} to {}",
                    self.path.display(),
                    self.original_path.display()
                )
            },
        )?;
        self.preserve = true;
        Ok(())
    }
}

impl Drop for PendingDecisionClaim {
    fn drop(&mut self) {
        if !self.preserve && self.path.exists() {
            let _ = crate::proposal_store::rename_existing(&self.path, &self.original_path);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ProposalDecisionRequest {
    pub(super) decision: String,
    pub(super) rationale: Option<String>,
    pub(super) claimed_at: time::OffsetDateTime,
    #[serde(default)]
    pub(super) expected_revision: Option<String>,
    #[serde(default)]
    pub(super) revision_required: bool,
    #[serde(default, skip_serializing_if = "bool_is_false")]
    pub(super) expired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) replacement_proposal_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) replacement_proposal_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) decision_actor: Option<String>,
}

#[derive(Debug)]
pub(super) struct HistoricalDecisionReviewRequired(pub(super) &'static str);

impl std::fmt::Display for HistoricalDecisionReviewRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "historical decision requires renewed review: {}",
            self.0
        )
    }
}

impl std::error::Error for HistoricalDecisionReviewRequired {}

pub(super) fn bool_is_false(value: &bool) -> bool {
    !*value
}

impl ProposalDecisionRequest {
    pub(super) fn validate_replacement_intent(&self) -> Result<()> {
        match (
            self.replacement_proposal_id,
            self.replacement_proposal_revision.as_deref(),
        ) {
            (None, None) => Ok(()),
            (Some(_), Some(revision)) => {
                anyhow::ensure!(
                    self.decision == "reject"
                        && !self.expired
                        && revision.len() == 64
                        && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
                    "invalid persisted replacement intent"
                );
                Ok(())
            }
            _ => anyhow::bail!("incomplete persisted replacement intent"),
        }
    }

    fn replacement_intent(&self) -> Option<ProposalReplacementIntent> {
        match (
            self.replacement_proposal_id,
            self.replacement_proposal_revision.as_ref(),
        ) {
            (Some(proposal_id), Some(proposal_revision)) => Some(ProposalReplacementIntent {
                proposal_id,
                proposal_revision: proposal_revision.clone(),
            }),
            _ => None,
        }
    }
}

#[cfg(feature = "threads-test-clock")]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct DeterministicThreadsClockRequest {
    pub(super) capability: String,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) now: time::OffsetDateTime,
}

#[cfg(feature = "threads-test-clock")]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct DeterministicThreadsTickRequest {
    pub(super) capability: String,
    #[serde(default)]
    pub(super) workers: Option<u8>,
}
