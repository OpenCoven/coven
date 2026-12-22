use super::*;

pub(super) fn update_familiar_icon(
    coven_home: &Path,
    familiar_id: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    if familiar_id.is_empty() || familiar_id.contains('/') {
        return api_error(
            400,
            "invalid_request",
            "Familiar id is required and must not contain '/'.",
            None,
        );
    }
    if crate::familiar_identity::resolve(coven_home, familiar_id)?.is_none() {
        return api_error(
            404,
            "familiar_not_found",
            "No familiar with that id is declared in familiars.toml.",
            Some(json!({ "id": familiar_id })),
        );
    }
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    // Accept `{ "icon": "ph:cat-fill" }`, `{ "icon": "🐈" }`, `{ "icon": null }`,
    // or an empty body `{}` (treated as null → clear). Reject any non-string,
    // non-null `icon` value so a typo doesn't silently write `[1,2,3]`.
    let icon: Option<String> = match payload.get("icon") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return api_error(
                400,
                "invalid_request",
                "Field `icon` must be a string or null.",
                None,
            );
        }
    };
    let outcome =
        crate::cockpit_sources::write_familiar_icon(coven_home, familiar_id, icon.as_deref())?;
    use crate::cockpit_sources::WriteFamiliarIconOutcome;
    match outcome {
        WriteFamiliarIconOutcome::Updated => json_response(
            200,
            &json!({ "ok": true, "action": "updated", "id": familiar_id }),
        ),
        WriteFamiliarIconOutcome::Cleared => json_response(
            200,
            &json!({ "ok": true, "action": "cleared", "id": familiar_id }),
        ),
        WriteFamiliarIconOutcome::NotFound => api_error(
            404,
            "familiar_not_found",
            "No familiar with that id is declared in familiars.toml.",
            Some(json!({ "id": familiar_id })),
        ),
    }
}

/// Convert a typed Ward edit-budget failure into the stable API error shape.
pub(super) fn ward_apply_too_large_response(
    limit: &crate::ward::WardEditBudgetFailure,
) -> Result<ApiResponse> {
    use crate::ward::WardEditBudgetFailure;

    let (message, details) = match limit {
        WardEditBudgetFailure::BatchEditCount {
            attempted_edits,
            max_edits,
        } => (
            "The Ward apply contains too many edits. Split it into smaller \
             batches before retrying."
                .to_owned(),
            json!({
                "limit": "directBatchEdits",
                "attemptedEdits": attempted_edits,
                "maxEdits": max_edits,
                "writeApplied": false,
            }),
        ),
        WardEditBudgetFailure::ProposalEnvelopeBytes {
            attempted_bytes,
            max_bytes,
        } => (
            "The stored Ward proposal envelope is too large to inspect safely.".to_owned(),
            json!({
                "limit": "proposalEnvelopeBytes",
                "attemptedBytes": attempted_bytes,
                "maxBytes": max_bytes,
                "writeApplied": false,
            }),
        ),
        WardEditBudgetFailure::ExistingBeforeImage {
            target,
            observed_bytes,
            max_bytes,
        } => (
            format!(
                "Existing target `{target}` is too large for a Ward apply. \
                 Shrink or archive it before retrying."
            ),
            json!({
                "limit": "existingBeforeImageBytes",
                "target": target,
                "observedBytes": observed_bytes,
                "maxBytes": max_bytes,
                "writeApplied": false,
            }),
        ),
        WardEditBudgetFailure::BatchRetainedMemory {
            attempted_bytes,
            max_bytes,
        } => (
            "The Ward apply would retain too much proposed or existing file \
             content. Split it into smaller batches before retrying."
                .to_owned(),
            json!({
                "limit": "directBatchRetainedBytes",
                "attemptedBytes": attempted_bytes,
                "maxBytes": max_bytes,
                "writeApplied": false,
            }),
        ),
    };
    api_error(413, "ward_apply_too_large", &message, Some(details))
}

pub(super) fn proposal_quota_exceeded_response(
    limit: &crate::proposal_store::ProposalQuotaExceeded,
) -> Result<ApiResponse> {
    let details = match limit {
        crate::proposal_store::ProposalQuotaExceeded::Count {
            current_count,
            attempted_count,
            max_count,
        } => json!({
            "limit": "pendingProposalCount",
            "currentCount": current_count,
            "attemptedCount": attempted_count,
            "maxCount": max_count,
            "writeApplied": false,
            "retrySafe": true,
        }),
        crate::proposal_store::ProposalQuotaExceeded::Bytes {
            current_bytes,
            incoming_bytes,
            attempted_bytes,
            max_bytes,
        } => json!({
            "limit": "pendingProposalBytes",
            "currentBytes": current_bytes,
            "incomingBytes": incoming_bytes,
            "attemptedBytes": attempted_bytes,
            "maxBytes": max_bytes,
            "writeApplied": false,
            "retrySafe": true,
        }),
    };
    api_error(
        413,
        "proposal_quota_exceeded",
        "The global pending Ward proposal quota is full. Decide, expire, or remove an existing \
         proposal before retrying.",
        Some(details),
    )
}

pub(super) fn ward_audit_capacity_exceeded_response(
    limit: &store::WardAuditCapacityExceeded,
    write_applied: Option<bool>,
) -> Result<ApiResponse> {
    api_error(
        507,
        "ward_audit_capacity_exceeded",
        "The append-only Ward audit ledger has no durable capacity for this operation. \
         Export and archive the store, then increase the operator-controlled capacity \
         before retrying.",
        Some(json!({
            "resource": limit.resource.as_str(),
            "limitBytes": limit.limit_bytes,
            "usedBytes": limit.used_bytes,
            "requiredBytes": limit.required_bytes,
            "availableBytes": limit.available_bytes(),
            "writeApplied": write_applied,
            "retrySafe": write_applied == Some(false),
        })),
    )
}

pub(super) fn proposal_audit_persist_failed_response(
    proposal_id: &str,
    report: &ward::ApplyReport,
    error: &anyhow::Error,
) -> Result<ApiResponse> {
    let changes: Vec<Value> = report.changes.iter().map(ward_change_json).collect();
    json_response(
        500,
        &json!({
            "error": {
                "code": "audit_persist_failed",
                "message": format!(
                    "The approved proposal write was applied but the audit ledger \
                     could not be finalized: {error:#}"
                ),
                "details": {
                    "proposalId": proposal_id,
                    "writeApplied": true,
                    "retrySafe": false,
                },
            },
            "changes": changes,
        }),
    )
}

pub(super) fn approved_apply_failed_response(
    proposal_id: &str,
    error: &anyhow::Error,
    failure: &ward::ApprovedApplyFailure,
    recovery: bool,
) -> Result<ApiResponse> {
    match failure {
        ward::ApprovedApplyFailure::NoWrite if recovery => api_error(
            500,
            "ward_apply_ambiguous",
            &format!(
                "The Ward could not resume the approved proposal and the prior write state \
                 remains unknown: {error:#}"
            ),
            Some(json!({
                "proposalId": proposal_id,
                "writeApplied": Value::Null,
                "retrySafe": false,
                "targets": [],
            })),
        ),
        ward::ApprovedApplyFailure::NoWrite | ward::ApprovedApplyFailure::RolledBack => api_error(
            500,
            "ward_apply_failed",
            &format!("The Ward could not apply the approved proposal; no write remains: {error:#}"),
            Some(json!({
                "proposalId": proposal_id,
                "writeApplied": false,
                "retrySafe": true,
            })),
        ),
        ward::ApprovedApplyFailure::RolledBackCleanupFailed { targets } => api_error(
            500,
            "ward_apply_rollback_cleanup_failed",
            &format!(
                "The Ward rolled back the approved proposal but could not remove every \
                 temporary staging or backup artifact: {error:#}"
            ),
            Some(json!({
                "proposalId": proposal_id,
                "writeApplied": false,
                "retrySafe": false,
                "targets": targets,
            })),
        ),
        ward::ApprovedApplyFailure::Ambiguous { targets } => api_error(
            500,
            "ward_apply_ambiguous",
            &format!(
                "The Ward could not prove that the approved proposal was fully rolled back: \
                 {error:#}"
            ),
            Some(json!({
                "proposalId": proposal_id,
                "writeApplied": Value::Null,
                "retrySafe": false,
                "targets": targets,
            })),
        ),
        ward::ApprovedApplyFailure::Applied(_) => {
            anyhow::bail!("applied Ward failure must continue through proposal audit finalization")
        }
    }
}

pub(super) fn approved_apply_cleanup_failed_response(
    proposal_id: &str,
    report: &ward::ApplyReport,
    error: &str,
) -> Result<ApiResponse> {
    let changes: Vec<Value> = report.changes.iter().map(ward_change_json).collect();
    json_response(
        500,
        &json!({
            "error": {
                "code": "ward_apply_cleanup_failed",
                "message": format!(
                    "The approved proposal write was applied and audited, but temporary backup \
                     cleanup failed: {error}"
                ),
                "details": {
                    "proposalId": proposal_id,
                    "writeApplied": true,
                    "retrySafe": false,
                },
            },
            "changes": changes,
        }),
    )
}

pub(super) fn direct_audit_persist_failed_response(
    changes: &[Value],
    error: &anyhow::Error,
) -> Result<ApiResponse> {
    json_response(
        500,
        &json!({
            "error": {
                "code": "audit_persist_failed",
                "message": format!(
                    "The file write was applied but the audit ledger \
                     could not be updated: {error:#}"
                ),
                "details": {
                    "writeApplied": true,
                    "retrySafe": false,
                },
            },
            "changes": changes,
        }),
    )
}

pub(super) fn direct_ward_audit_reservation_bytes(
    conn: &rusqlite::Connection,
    body_bytes: usize,
    edit_count: usize,
) -> Result<u64> {
    let row_count = edit_count
        .checked_mul(2)
        .and_then(|count| count.checked_add(1))
        .context("Ward audit row reservation overflowed")?;
    store::ward_audit_reservation_bytes(
        conn,
        row_count,
        u64::try_from(body_bytes).context("Ward request body length overflowed")?,
    )
}

pub(super) fn proposal_decision_audit_reservation_bytes(
    conn: &rusqlite::Connection,
    decision: &str,
) -> Result<u64> {
    if decision == "reject" {
        return store::ward_audit_reservation_bytes(conn, 2, PROPOSAL_ENVELOPE_SYNTAX_MAX_BYTES);
    }
    let row_count = ward::WARD_EDIT_MAX_COUNT
        .checked_mul(2)
        .and_then(|count| count.checked_add(3))
        .context("proposal decision audit row reservation overflowed")?;
    let variable_payload = ward::WARD_RETAINED_CONTENT_MAX_BYTES
        .checked_mul(3)
        .and_then(|bytes| bytes.checked_add(PROPOSAL_ENVELOPE_SYNTAX_MAX_BYTES))
        .context("proposal decision audit byte reservation overflowed")?;
    store::ward_audit_reservation_bytes(conn, row_count, variable_payload)
}

pub(super) fn proposal_decision_reservation_purpose(
    decision: &str,
    expired: bool,
    decision_actor: Option<&str>,
) -> &'static str {
    if expired {
        "proposal-expiry"
    } else {
        match (decision, decision_actor) {
            ("approve", Some(OWNER_LOCAL_DECISION_ACTOR)) => "proposal-approval-owner-local",
            ("reject", Some(OWNER_LOCAL_DECISION_ACTOR)) => "proposal-rejection-owner-local",
            ("approve", _) => "proposal-approval-automatic",
            ("reject", _) => "proposal-rejection-automatic",
            _ => "proposal-decision-invalid",
        }
    }
}

pub(super) fn protected_proposal_targets(
    adjudication: &ward::Outcome,
    ward: &ward::Ward,
) -> Result<Vec<String>> {
    let control_key = ward::portable_surface_key(ward::WARD_CONFIG_FILE);
    let materialized_control_key = match ward.materialize(ward::WARD_CONFIG_FILE) {
        Ok(target) => Some(ward::portable_surface_key(&target)),
        // An external config cannot be a materialized in-home write target;
        // Gate 2 still blocks attempts through its declared symlink.
        Err(ward::BlockReason::SymlinkEscape) => None,
        Err(reason) => anyhow::bail!("cannot materialize the active Ward control file: {reason}"),
    };
    Ok(adjudication
        .decisions
        .iter()
        .filter(|decision| {
            if matches!(
                decision.verdict,
                ward::Verdict::Blocked {
                    reason: ward::BlockReason::TraversalEscape
                        | ward::BlockReason::SymlinkEscape
                        | ward::BlockReason::Unresolvable { .. }
                }
            ) {
                return false;
            }
            let protected_surface = decision.tier == ward::Tier::Protected
                || ward.declares_protected_target(&decision.target);
            let resolved_key = ward::portable_surface_key(&decision.resolved);
            let declared_control =
                ward::lexical_join(Path::new(""), &decision.target).is_some_and(|target| {
                    ward::portable_surface_key(&target.to_string_lossy()) == control_key
                });
            let ward_control_surface = declared_control
                || resolved_key == control_key
                || materialized_control_key.as_ref() == Some(&resolved_key);
            protected_surface || ward_control_surface
        })
        .map(|decision| decision.resolved.clone())
        .collect())
}

/// `POST /familiars/{id}/edits` — the Ward-enforced write path into a familiar
/// home.
///
/// The transport bounds initial JSON parsing (1 MiB over TCP, 4 MiB over the
/// local socket/pipe). Immediately after body extraction, this handler checks
/// the borrowed edit count and proposed byte total before allocating
/// `FileEdit`s, cloning content, running Ward/Gate 2, opening the gate store, or
/// staging a proposal.
///
/// Request body:
///
/// ```json
/// {
///   "edits": [{ "target": "notes/today.md", "contents": "..." }],
///   "principalKeyFingerprint": "optional-signing-key-fingerprint"
/// }
/// ```
///
/// `principalKeyFingerprint` is retained for wire compatibility but never
/// upgrades this proposal endpoint into Tier-0 write authority.
///
/// Responses: `200` applied (with Gate 4 audit records), `202` held for
/// Gate 3 coherence review (nothing written), `403` refused (nothing
/// written), `409` no ward.toml, `413` over the shared Ward edit budget.
pub(super) fn apply_familiar_edits(
    coven_home: &Path,
    familiar_id: &str,
    body: Option<&str>,
    authority: RequestAuthority,
) -> Result<ApiResponse> {
    use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
    use crate::ward;

    checkpoint(Phase::Intake);
    if familiar_id.is_empty() || familiar_id.contains('/') {
        return api_error(
            400,
            "invalid_request",
            "Familiar id is required and must not contain '/'.",
            None,
        );
    }
    if crate::familiar_identity::resolve(coven_home, familiar_id)?.is_none() {
        return api_error(
            404,
            "familiar_not_found",
            "No familiar with that id is declared in familiars.toml.",
            Some(json!({ "id": familiar_id })),
        );
    }
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };

    let Some(raw_edits) = payload.get("edits").and_then(Value::as_array) else {
        return api_error(
            400,
            "invalid_request",
            "Field `edits` must be an array of { target, contents } objects.",
            None,
        );
    };
    if raw_edits.is_empty() {
        return api_error(
            400,
            "invalid_request",
            "Field `edits` must not be empty.",
            None,
        );
    }
    // The transport has already bounded the raw JSON body to at most 4 MiB
    // (1 MiB over TCP). From this point onward, reject attacker-controlled
    // fan-out before any Ward evaluation, capacity derived from edit count,
    // content clone, gate-store access, or proposal staging can amplify that
    // bounded parse.
    let mut edit_budget = match ward::WardEditBudget::for_edit_count(raw_edits.len()) {
        Ok(budget) => budget,
        Err(error) => {
            let limit = ward::ward_edit_budget_failure(&error)
                .expect("WardEditBudget::for_edit_count returns a typed budget failure");
            return ward_apply_too_large_response(limit);
        }
    };
    for (index, edit) in raw_edits.iter().enumerate() {
        let (Some(_target), Some(contents)) = (
            edit.get("target").and_then(Value::as_str),
            edit.get("contents").and_then(Value::as_str),
        ) else {
            return api_error(
                400,
                "invalid_request",
                "Each edit must carry string `target` and `contents` fields.",
                Some(json!({ "index": index })),
            );
        };
        if let Err(error) = edit_budget.reserve_proposed_content(contents.as_bytes()) {
            let limit = ward::ward_edit_budget_failure(&error)
                .expect("reserving Ward proposed content returns a typed budget failure");
            return ward_apply_too_large_response(limit);
        }
    }
    let mut edits = Vec::with_capacity(raw_edits.len());
    for edit in raw_edits {
        let target = edit
            .get("target")
            .and_then(Value::as_str)
            .expect("raw Ward edit shape was validated before allocation");
        let contents = edit
            .get("contents")
            .and_then(Value::as_str)
            .expect("raw Ward edit shape was validated before allocation");
        edits.push(ward::FileEdit::new(target, contents.to_owned()));
    }

    let authorization = match payload.get("principalKeyFingerprint") {
        None | Some(Value::Null) => ward::Authorization::unsigned(),
        Some(Value::String(fingerprint)) => ward::Authorization::signed_by(fingerprint.clone()),
        Some(_) => {
            return api_error(
                400,
                "invalid_request",
                "Field `principalKeyFingerprint` must be a string or null.",
                None,
            );
        }
    };

    maybe_probe_direct_apply_lock(coven_home, familiar_id);
    checkpoint(Phase::LockWait);
    let _direct_apply_guard = ward_write_audit_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
    checkpoint(Phase::LockAcquired);
    let fresh_id = if let Some(reference) = payload.get("freshIntakeFor") {
        if !authority.allows_ward_proposal_access() {
            return api_error(
                403,
                "transport_forbidden",
                "Fresh proposal intake requires owner-local IPC.",
                None,
            );
        }
        match window_recovery::fresh_intake(
            coven_home,
            familiar_id,
            reference,
            &edits,
            &authorization,
        )? {
            window_recovery::FreshIntake::Stage(id) => Some(id),
            window_recovery::FreshIntake::Respond(response) => return Ok(response),
        }
    } else {
        None
    };
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, familiar_id);
    let config = match ward::WardConfig::load(&workspace) {
        Ok(Some(config)) => config,
        Ok(None) => {
            return api_error(
                409,
                "ward_not_configured",
                "This familiar has no ward.toml; the daemon refuses unwarded writes \
                 into a familiar home. Declare the familiar's surface in ward.toml first.",
                Some(json!({
                    "id": familiar_id,
                    "workspace": workspace.display().to_string(),
                })),
            );
        }
        Err(error) => {
            return api_error(500, "ward_config_invalid", &format!("{error:#}"), None);
        }
    };
    let ward = match ward::Ward::new(&workspace, config.clone()) {
        Ok(ward) => ward,
        Err(error) => {
            return api_error(500, "ward_config_invalid", &format!("{error:#}"), None);
        }
    };

    // Resolve and classify every target before opening the store or publishing
    // a proposal. Tier-0 writes require a distinct daemon-owned authority
    // operation; client-supplied fingerprint text is not such authority.
    let proposal = ward::Proposal {
        targets: edits.iter().map(|e| e.target.clone()).collect(),
        authorization: authorization.clone(),
    };
    let admission = match ward.admit_direct(&proposal) {
        Ok(admission) => admission,
        Err(error) => {
            // Classify only the refusal; a failed admission is never retried
            // or converted into permission to stage or apply.
            let refused = ward.evaluate(&proposal);
            let reason = match crate::output_format_auto::intercepts(
                &workspace,
                &config,
                &refused.decisions,
            ) {
                Ok(false) => return Err(error),
                Ok(true) => format!("{error:#}"),
                Err(routing_error) => format!("{routing_error:#}"),
            };
            return api_error(
                409,
                "scheduled_publication_invalid",
                "Output-format routing could not establish a supported target.",
                Some(json!({ "reason": reason })),
            );
        }
    };
    let adjudication = &admission.outcome;
    let protected_targets = protected_proposal_targets(adjudication, &ward)?;
    if !protected_targets.is_empty() {
        let store_path = store_path(coven_home);
        let conn = store::open_store(&store_path)?;
        let refusal_now = crate::threads_clock::now(coven_home)?;
        let state = crate::threads_gate::build_weave_state_at(
            &conn,
            familiar_id,
            &workspace,
            &config,
            &protected_targets,
            false,
            refusal_now,
        )?;
        let proposal_id = Uuid::new_v4().to_string();
        let payload_bytes = serde_json::to_vec(&protected_targets)?
            .len()
            .checked_add(familiar_id.len())
            .context("protected refusal audit payload overflowed")?;
        let required_bytes = store::ward_audit_reservation_bytes(
            &conn,
            1,
            u64::try_from(payload_bytes).context("protected refusal audit payload overflowed")?,
        )?;
        let reservation = match store::WardAuditReservation::acquire(
            &conn,
            &store_path,
            format!("protected-refusal:{proposal_id}"),
            "protected-proposal-refusal",
            required_bytes,
        ) {
            Ok(reservation) => reservation,
            Err(error) if store::ward_audit_capacity_failure(&error).is_some() => {
                let limit = store::ward_audit_capacity_failure(&error)
                    .expect("guard established a typed Ward audit capacity failure");
                return ward_audit_capacity_exceeded_response(limit, Some(false));
            }
            Err(error) => return Err(error),
        };
        append_proposal_decision_audit(
            &conn,
            ProposalDecisionAudit {
                event_type: coven_threads_core::AuditEventType::ProposalRejected,
                proposal_id: &proposal_id,
                familiar_id,
                weave_hash: state.weave.weave_hash(),
                approver: None,
                files_touched: &protected_targets,
                decision: "protected-target-not-proposable",
                approval_rationale: None,
                approval_path_label: "human_review",
                window_close: None,
                channel: coven_threads_core::Channel::Mutation,
            },
            refusal_now,
        )?;
        reservation.finish()?;
        return api_error(
            403,
            "protected_proposal_forbidden",
            "Tier-0 protected surfaces and Ward control files cannot be changed through the proposal endpoint.",
            Some(json!({ "targets": protected_targets })),
        );
    }
    // A proposal with any Blocked target (traversal/symlink escape or case
    // collision) is refused as a unit before any staging or write.
    if adjudication.is_blocked() {
        let report = ward.apply_admitted(&edits, &authorization, &admission, None)?;
        let changes: Vec<Value> = report.changes.iter().map(ward_change_json).collect();
        return api_error(
            403,
            "ward_refused",
            "The Ward refused the proposal; nothing was written.",
            Some(json!({ "changes": changes })),
        );
    }
    // Count and proposed-content budgets have already bounded this allocation;
    // now reject aliases that converge on the same Gate-2 surface.
    let mut resolved_targets = HashSet::with_capacity(adjudication.decisions.len());
    if let Some(duplicate) = adjudication
        .decisions
        .iter()
        .find(|decision| !resolved_targets.insert(ward::portable_surface_key(&decision.resolved)))
    {
        return api_error(
            400,
            "invalid_request",
            "Each edit must resolve to a unique familiar surface.",
            Some(json!({
                "resolved": duplicate.resolved.as_str(),
                "target": duplicate.target.as_str(),
            })),
        );
    }
    let store_path = store_path(coven_home);
    checkpoint(Phase::StoreOpen);
    let conn = store::open_store(&store_path)?;
    checkpoint(Phase::StoreReady);
    checkpoint(Phase::ReservationBegin);
    let reservation_bytes = direct_ward_audit_reservation_bytes(
        &conn,
        body.map(str::len).unwrap_or_default(),
        edits.len(),
    )?;
    let mut audit_reservation = match store::WardAuditReservation::acquire(
        &conn,
        &store_path,
        format!("direct:{}", Uuid::new_v4()),
        "direct-ward-apply",
        reservation_bytes,
    ) {
        Ok(reservation) => reservation,
        Err(error) if store::ward_audit_capacity_failure(&error).is_some() => {
            let limit = store::ward_audit_capacity_failure(&error)
                .expect("guard established a typed Ward audit capacity failure");
            return ward_audit_capacity_exceeded_response(limit, Some(false));
        }
        Err(error) => return Err(error),
    };
    checkpoint(Phase::ReservationReady);
    let gate_report = match crate::threads_gate::gate_protected_edits(
        audit_reservation.connection(),
        &crate::threads_gate::GateRequest {
            coven_home,
            familiar_id,
            workspace: &workspace,
            config: &config,
            edits: &edits,
            gated_targets: &[],
            authorization: &authorization,
        },
    ) {
        Ok(report) => report,
        Err(error) if crate::proposal_store::quota_failure(&error).is_some() => {
            let limit = crate::proposal_store::quota_failure(&error)
                .expect("guard established a typed pending proposal quota failure");
            audit_reservation.finish()?;
            return proposal_quota_exceeded_response(limit);
        }
        Err(error) => {
            // Fail closed: a gate that cannot run is a refusal, never a
            // pass-through (RFC-0001 §5.4 Gate 4).
            return api_error(
                500,
                "threads_gate_unavailable",
                &format!("The authority gate could not adjudicate the proposal: {error:#}"),
                None,
            );
        }
    };
    checkpoint(Phase::GateReady);
    match &gate_report.outcome {
        crate::threads_gate::GateOutcome::Rejected => {
            audit_reservation.finish()?;
            return api_error(
                403,
                "ward_refused",
                "The authority gate rejected the proposal; nothing was written.",
                Some(json!({ "threadsGate": gate_report.to_json() })),
            );
        }
        crate::threads_gate::GateOutcome::Staged { .. } => {
            // §5 DegradeToProposal: staged at ~/.coven/pending/, principal
            // notified via the pending file + audit ledger; no write happens.
            audit_reservation.finish()?;
            return json_response(
                202,
                &json!({
                    "ok": true,
                    "disposition": "staged",
                    "threadsGate": gate_report.to_json(),
                }),
            );
        }
        crate::threads_gate::GateOutcome::Permitted => {}
    }

    let intercept_output_format =
        match crate::output_format_auto::intercepts(&workspace, &config, &adjudication.decisions) {
            Ok(intercepted) => intercepted,
            Err(error) => {
                audit_reservation.finish()?;
                return api_error(
                    409,
                    "scheduled_publication_invalid",
                    "Output-format routing could not establish a supported target.",
                    Some(json!({"reason": format!("{error:#}")})),
                );
            }
        };
    if intercept_output_format {
        if edits.len() != 1 {
            audit_reservation.finish()?;
            return api_error(
                409,
                "scheduled_publication_invalid",
                "Configured output-format proposals require exactly one replacement.",
                None,
            );
        }
        let staged_edits: Vec<_> = adjudication
            .decisions
            .iter()
            .zip(&edits)
            .map(|(decision, edit)| {
                ward::FileEdit::new(&decision.resolved, edit.new_contents.clone())
            })
            .collect();
        let staged = match crate::threads_gate::stage_coherence_proposal(
            &mut audit_reservation,
            coven_home,
            &staged_edits,
            crate::threads_gate::StagingProbeContext {
                familiar_id,
                workspace: &workspace,
                config: &config,
                authorization: &authorization,
            },
            fresh_id,
        ) {
            Ok(staged) => staged,
            Err(error) if crate::proposal_store::quota_failure(&error).is_some() => {
                audit_reservation.finish()?;
                return proposal_quota_exceeded_response(
                    crate::proposal_store::quota_failure(&error).expect("typed quota failure"),
                );
            }
            Err(error) if crate::threads_gate::scheduled_publication_failure(&error).is_some() => {
                audit_reservation.finish()?;
                return api_error(
                    409,
                    "scheduled_publication_invalid",
                    "Output-format did not meet its bounded scheduled-publication contract.",
                    Some(
                        crate::threads_gate::scheduled_publication_failure(&error)
                            .expect("typed publication failure")
                            .details(),
                    ),
                );
            }
            Err(error) => return Err(error),
        };
        checkpoint(Phase::FinalizeBegin);
        audit_reservation.finish()?;
        checkpoint(Phase::FinalizeReady);
        return json_response(
            202,
            &json!({
                "ok": true, "disposition": "staged", "proposalId": staged.proposal_id,
                "pendingPath": staged.pending_path.display().to_string(),
                "scheduledProposal": staged.scheduled,
                "threadsGate": gate_report.to_json(),
            }),
        );
    }

    #[cfg(test)]
    tests::output_auto_cases::run_ordinary_admission_hook();
    let apply_now = crate::threads_clock::now(coven_home)?;
    let admitted_config = serde_json::to_vec(&config)?;
    let mut final_routing_check = || {
        anyhow::ensure!(
            fresh_id.is_none(),
            "fresh intake requires a scheduled veto window"
        );
        pause_threads_final_commit_fixture(coven_home)?;
        let current_config = ward::WardConfig::load(&workspace)?
            .context("ordinary apply Ward configuration is unavailable")?;
        anyhow::ensure!(
            serde_json::to_vec(&current_config)? == admitted_config,
            "ordinary apply Ward authority changed after intake"
        );
        let current_identity = crate::ward_identity::candidate_identity_context(
            coven_home,
            familiar_id,
            &workspace,
            &current_config,
            &edits,
            &authorization,
            Some(&adjudication.decisions),
        );
        anyhow::ensure!(
            crate::ward_identity::candidate_rejection(&current_config, current_identity.as_ref())?
                .is_none(),
            "ordinary apply identity predicates no longer hold"
        );
        anyhow::ensure!(
            crate::ward_identity::candidate_binding(&current_config, current_identity.as_ref())?
                == gate_report.identity_evidence,
            "ordinary apply identity evidence changed after intake"
        );
        anyhow::ensure!(
            !crate::output_format_auto::intercepts(&workspace, &config, &adjudication.decisions)?,
            "ordinary apply admission changed to configured output-format routing"
        );
        Ok(())
    };
    let (report, apply_cleanup_error) = match ward.apply_admitted(
        &edits,
        &authorization,
        &admission,
        Some(&mut final_routing_check),
    ) {
        Ok(report) => (report, None),
        Err(error) => {
            if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                audit_reservation.release_if_unneeded()?;
                return ward_apply_too_large_response(limit);
            }
            match ward::direct_apply_failure(&error).cloned() {
                Some(ward::DirectApplyFailure::RolledBack) => {
                    audit_reservation.finish()?;
                    return api_error(
                        500,
                        "ward_apply_failed",
                        &format!(
                            "The Ward could not apply the batch; all writes were rolled back: \
                             {error:#}"
                        ),
                        Some(json!({ "writeApplied": false })),
                    );
                }
                Some(ward::DirectApplyFailure::RolledBackCleanupFailed { targets }) => {
                    audit_reservation.finish()?;
                    return api_error(
                        500,
                        "ward_apply_rollback_cleanup_failed",
                        &format!(
                            "The Ward rolled back the file writes but could not remove every \
                             temporary staging or backup artifact: {error:#}"
                        ),
                        Some(json!({
                            "writeApplied": false,
                            "targets": targets,
                            "retrySafe": false,
                        })),
                    );
                }
                Some(ward::DirectApplyFailure::Applied(report)) => {
                    audit_reservation.preserve_if_unfinished();
                    (report, Some(format!("{error:#}")))
                }
                Some(ward::DirectApplyFailure::Ambiguous { targets }) => {
                    audit_reservation.preserve()?;
                    return api_error(
                        500,
                        "ward_apply_ambiguous",
                        &format!(
                            "The Ward could not prove that the failed batch was fully rolled back: \
                             {error:#}"
                        ),
                        Some(json!({
                            "writeApplied": Value::Null,
                            "targets": targets,
                            "retrySafe": false,
                        })),
                    );
                }
                None => return Err(error),
            }
        }
    };
    let changes: Vec<Value> = report.changes.iter().map(ward_change_json).collect();
    let threads_gate_json = gate_report.to_json();
    if report.is_refused() {
        audit_reservation.finish()?;
        return api_error(
            403,
            "ward_refused",
            "The Ward refused the proposal; nothing was written.",
            Some(json!({ "changes": changes, "threadsGate": threads_gate_json })),
        );
    }
    if report.is_held() {
        // Gate 3 (docs/design/ward-gate3-coherence.md G3.1): a proposal held
        // *solely* for Tier-1 coherence review is staged for the principal
        // instead of dead-ending. Tier-0 targets have already been rejected,
        // and future hold verdicts fail closed rather than being staged.
        let coherence_only = report.changes.iter().all(|change| {
            matches!(
                change.decision.verdict,
                ward::Verdict::Allow
                    | ward::Verdict::AllowWithLog
                    | ward::Verdict::RequiresCoherenceReview
            )
        });
        if coherence_only {
            let staged_edits: Vec<ward::FileEdit> = report
                .changes
                .iter()
                .zip(edits.iter())
                .map(|(change, edit)| {
                    ward::FileEdit::new(change.decision.resolved.clone(), edit.new_contents.clone())
                })
                .collect();
            let staged = crate::threads_gate::stage_coherence_proposal(
                &mut audit_reservation,
                coven_home,
                &staged_edits,
                crate::threads_gate::StagingProbeContext {
                    familiar_id,
                    workspace: &workspace,
                    config: &config,
                    authorization: &authorization,
                },
                fresh_id,
            );
            let staged = match staged {
                Ok(staged) => staged,
                Err(error) if crate::proposal_store::quota_failure(&error).is_some() => {
                    let limit = crate::proposal_store::quota_failure(&error)
                        .expect("guard established a typed pending proposal quota failure");
                    audit_reservation.finish()?;
                    return proposal_quota_exceeded_response(limit);
                }
                Err(error) if ward::ward_edit_budget_failure(&error).is_some() => {
                    let limit = ward::ward_edit_budget_failure(&error)
                        .expect("guard established a typed Ward budget failure");
                    audit_reservation.release_if_unneeded()?;
                    return ward_apply_too_large_response(limit);
                }
                Err(error)
                    if crate::threads_gate::scheduled_publication_failure(&error).is_some() =>
                {
                    let failure = crate::threads_gate::scheduled_publication_failure(&error)
                        .expect("guard established a typed scheduled publication failure");
                    audit_reservation.finish()?;
                    return api_error(
                        409,
                        "scheduled_publication_invalid",
                        "Ward approval metadata could not produce authoritative scheduled-publication evidence for this request.",
                        Some(failure.details()),
                    );
                }
                Err(error) => return Err(error),
            };
            audit_reservation.finish()?;
            let mut body = json!({
                "ok": true,
                "disposition": "staged",
                "proposalId": staged.proposal_id,
                "pendingPath": staged.pending_path.display().to_string(),
                "changes": changes,
                "threadsGate": threads_gate_json,
            });
            let object = body
                .as_object_mut()
                .expect("staged proposal response is an object");
            if let Some(scheduled) = staged.scheduled.as_ref() {
                object.insert("scheduledProposal".to_string(), json!(scheduled));
            } else {
                object.insert("reviewKind".to_string(), json!("coherence"));
            }
            return json_response(202, &body);
        }
        audit_reservation.finish()?;
        return json_response(
            202,
            &json!({
                "ok": true,
                "disposition": "held",
                "changes": changes,
                "threadsGate": threads_gate_json,
            }),
        );
    }
    audit_reservation.preserve_if_unfinished();
    maybe_pause_direct_apply_before_audit(coven_home, familiar_id);
    // Gate 4 persistence (#414): the audit records returned to the client
    // also land in the append-only ward_audit ledger, so applied writes stay
    // observable across daemon restarts. The audit rows and any protected
    // baseline advances commit as one durable transaction before the 200
    // (#1640), so neither DB effect can survive without the other.
    // On persistence failure, return a structured 500 that includes the applied
    // changes so clients can distinguish "write applied, audit failed" from a
    // full failure and avoid blind retries that would produce duplicate writes.
    if let Err(error) = maybe_fail_direct_audit_store_verification(&store_path)
        .and_then(|()| audit_reservation.verify_store_path(&store_path))
    {
        audit_reservation.preserve()?;
        return direct_audit_persist_failed_response(&changes, &error);
    }
    if let Err(failure) = persist_direct_apply_evidence(
        audit_reservation.connection(),
        familiar_id,
        &workspace,
        &config,
        &report,
        apply_now,
    ) {
        audit_reservation.preserve()?;
        return match failure {
            DirectEvidenceFailure::Audit(error) | DirectEvidenceFailure::Durability(error) => {
                direct_audit_persist_failed_response(&changes, &error)
            }
            DirectEvidenceFailure::Baseline(error) => json_response(
                500,
                &json!({
                    "error": {
                        "code": "ward_baseline_advance_failed",
                        "message": format!(
                            "The file write was applied, but protected-surface baseline \
                             advancement failed, so neither its audit evidence nor the \
                             baseline advance was recorded: {error:#}"
                        ),
                        "details": {
                            "writeApplied": true,
                            "retrySafe": false,
                        },
                    },
                    "changes": changes,
                }),
            ),
        };
    }
    if let Err(error) = audit_reservation.finish() {
        return json_response(
            500,
            &json!({
                "error": {
                    "code": "audit_reservation_release_failed",
                    "message": format!(
                        "The file write was applied and audited, but its durable audit \
                         reservation could not be released: {error:#}"
                    ),
                    "details": {
                        "writeApplied": true,
                        "retrySafe": false,
                    },
                },
                "changes": changes,
            }),
        );
    }
    if let Some(error) = apply_cleanup_error {
        return json_response(
            500,
            &json!({
                "error": {
                    "code": "ward_apply_cleanup_failed",
                    "message": format!(
                        "The file write was applied and audited, but temporary backup cleanup \
                         failed: {error}"
                    ),
                    "details": {
                        "writeApplied": true,
                        "retrySafe": false,
                    },
                },
                "changes": changes,
            }),
        );
    }
    json_response(
        200,
        &json!({
            "ok": true,
            "disposition": "applied",
            "changes": changes,
            "threadsGate": threads_gate_json,
        }),
    )
}

/// Which part of a direct write's DB evidence failed. The audit rows and the
/// baseline advances share one durable transaction, so an `Audit` or
/// `Baseline` failure rolls back both. A `Durability` failure covers the
/// mode switch, COMMIT, SQLite sync and the post-COMMIT directory barrier;
/// after a failed barrier the evidence may already be committed.
#[derive(Debug)]
pub(super) enum DirectEvidenceFailure {
    Audit(anyhow::Error),
    Baseline(anyhow::Error),
    Durability(anyhow::Error),
}

#[derive(Clone, Copy)]
pub(super) enum DirectEvidenceStage {
    Audit,
    Baseline,
}

/// Persist a direct write's Gate-4 audit rows and applicable protected
/// baseline advances in one durable transaction (#1640). The direct API
/// refuses Tier-0 edits, so the baseline branch is reached only by callers
/// that already hold an applied protected change; this boundary adds no
/// protected-write route.
pub(super) fn persist_direct_apply_evidence(
    conn: &rusqlite::Connection,
    familiar_id: &str,
    workspace: &Path,
    config: &ward::WardConfig,
    report: &ward::ApplyReport,
    now: time::OffsetDateTime,
) -> std::result::Result<(), DirectEvidenceFailure> {
    let failed = std::cell::Cell::new(None);
    let result = store::durable_transaction(conn, || {
        crate::threads_gate::persist_apply_audit_records_on_connection(
            conn,
            familiar_id,
            workspace,
            config,
            report,
            now,
        )
        .inspect_err(|_| failed.set(Some(DirectEvidenceStage::Audit)))?;
        advance_applied_protected_baselines_on_connection(
            conn,
            familiar_id,
            workspace,
            &report.changes,
        )
        .inspect_err(|_| failed.set(Some(DirectEvidenceStage::Baseline)))
    });
    result.map_err(|error| match failed.get() {
        Some(DirectEvidenceStage::Audit) => DirectEvidenceFailure::Audit(error),
        Some(DirectEvidenceStage::Baseline) => DirectEvidenceFailure::Baseline(error),
        None => DirectEvidenceFailure::Durability(error),
    })
}

pub(super) fn advance_applied_protected_baselines_on_connection(
    conn: &rusqlite::Connection,
    familiar_id: &str,
    workspace: &Path,
    changes: &[ward::AppliedChange],
) -> Result<()> {
    let protected: Vec<String> = changes
        .iter()
        .filter(|change| {
            change.disposition == ward::Disposition::Applied
                && change.decision.tier == ward::Tier::Protected
        })
        .map(|change| change.decision.resolved.clone())
        .collect();
    if protected.is_empty() {
        return Ok(());
    }
    for surface in protected {
        crate::threads_gate::advance_surface_baseline(conn, familiar_id, workspace, &surface)?;
    }
    Ok(())
}

/// `GET /familiars/{id}/ward` — the declared Ward surface for one familiar.
///
/// Read-only observability twin of [`apply_familiar_edits`]: it loads the same
/// `ward.toml` the write path enforces and reports the tiers as adjudicated —
/// no separate source of truth. Fail-closed shapes mirror the write path: an
/// unknown familiar and a missing `ward.toml` are structured 404s, an invalid
/// config is a 500 (`ward_config_invalid`), never a silent default.
pub(super) fn familiar_ward_response(coven_home: &Path, familiar_id: &str) -> Result<ApiResponse> {
    if familiar_id.is_empty() || familiar_id.contains('/') {
        return api_error(
            400,
            "invalid_request",
            "Familiar id is required and must not contain '/'.",
            None,
        );
    }
    let known = crate::cockpit_sources::read_familiars(coven_home)?
        .into_iter()
        .any(|familiar| familiar.id == familiar_id);
    if !known {
        return api_error(
            404,
            "familiar_not_found",
            "No familiar with that id is declared in familiars.toml.",
            Some(json!({ "id": familiar_id })),
        );
    }
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, familiar_id);
    let config = match ward::WardConfig::load(&workspace) {
        Ok(Some(config)) => config,
        Ok(None) => {
            return api_error(
                404,
                "ward_not_configured",
                "This familiar has no ward.toml; the Ward-enforced write path is unavailable.",
                Some(json!({
                    "id": familiar_id,
                    "workspace": workspace.to_string_lossy(),
                })),
            );
        }
        Err(error) => {
            return api_error(500, "ward_config_invalid", &format!("{error:#}"), None);
        }
    };
    json_response(
        200,
        &json!({
            "ok": true,
            "familiarId": familiar_id,
            "workspace": workspace.to_string_lossy(),
            "ward": {
                "principalKeyFingerprint": config.principal_key_fingerprint,
                "defaultTier": config.default_tier,
                "surface": config.surface,
                "protectedSurface": config.protected_surface,
                "editable": config.editable,
                "approvalTiers": config.approval_tiers,
                "probes": config.probe,
            },
        }),
    )
}

pub(super) const DEGRADED_WARD_CONFIG_UNPARSEABLE: &str = "ward-config-unparseable";

pub(super) fn normalize_ward_audit_tier(tier: Option<String>) -> Option<String> {
    tier.map(|value| {
        value
            .parse::<u8>()
            .map(|number| format!("tier_{number}"))
            .unwrap_or(value)
    })
}

/// `GET /familiars/{id}/audit` — the append-only `ward_audit` ledger for one
/// familiar, newest first (#414; RFC-0001 §5.6).
///
/// Read-side twin of the `/edits` write path's Gate 4 persistence: rows come
/// straight from the store the write path appends to — no separate source of
/// truth. Unlike `/ward` this endpoint does not require a live `ward.toml`:
/// the ledger is append-only history and stays observable even after a
/// familiar's Ward config is removed. Unknown familiars are structured 404s.
///
/// Query parameters: `limit` (rows, default 100, max 1000) and `event`
/// (exact `event_type` filter, e.g. `apply_audit`).
pub(super) fn familiar_audit_response(
    coven_home: &Path,
    familiar_id: &str,
    query: Option<&str>,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    if familiar_id.is_empty() || familiar_id.contains('/') {
        return api_error(
            400,
            "invalid_request",
            "Familiar id is required and must not contain '/'.",
            None,
        );
    }
    if crate::familiar_identity::resolve(coven_home, familiar_id)?.is_none() {
        return api_error(
            404,
            "familiar_not_found",
            "No familiar with that id is declared in familiars.toml.",
            Some(json!({ "id": familiar_id })),
        );
    }
    let limit = match query.and_then(|q| query_param(q, "limit")) {
        None => 100_i64,
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if (1..=1000).contains(&n) => n,
            _ => {
                return api_error(
                    400,
                    "invalid_request",
                    "Query parameter `limit` must be an integer between 1 and 1000.",
                    Some(json!({ "limit": raw })),
                );
            }
        },
    };
    let event = match query.and_then(|q| query_param(q, "event")) {
        Some(event) => {
            if let Err(message) = validate_ward_audit_event_tag(event) {
                let message = message.to_string();
                return api_error(
                    400,
                    "invalid_request",
                    &message,
                    Some(json!({ "event": event })),
                );
            }
            Some(event)
        }
        None => None,
    };

    let records: Vec<Value> = with_read_store(pool, coven_home, |conn| {
        let mut sql = String::from(
            "SELECT id, event_type, proposal_id, ward_version, ward_hash,
                    CAST(tier AS TEXT),
                    decision, approver, diff_hash, detail, files_touched, channel,
                    thread_id, submitted_at, decided_at, recorded_at
             FROM ward_audit WHERE familiar_id = ?1",
        );
        if event.is_some() {
            sql.push_str(" AND event_type = ?3");
        }
        sql.push_str(" ORDER BY id DESC LIMIT ?2");
        let mut statement = conn.prepare_cached(&sql)?;
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Value> {
            let ward_hash: Vec<u8> = row.get(4)?;
            let tier = normalize_ward_audit_tier(row.get(5)?);
            let diff_hash: Option<Vec<u8>> = row.get(8)?;
            let detail: Option<String> = row.get(9)?;
            let files_touched: String = row.get(10)?;
            let files_touched = serde_json::from_str::<Value>(&files_touched)
                .ok()
                .filter(Value::is_array)
                .unwrap_or_else(|| json!([]));
            let (detail, detail_raw) = match detail {
                Some(raw) => match serde_json::from_str::<Value>(&raw) {
                    Ok(parsed) => (parsed, None),
                    Err(_) => (Value::Null, Some(raw)),
                },
                None => (Value::Null, None),
            };
            let mut record = serde_json::Map::from_iter([
                ("id".to_string(), json!(row.get::<_, i64>(0)?)),
                ("eventType".to_string(), json!(row.get::<_, String>(1)?)),
                (
                    "proposalId".to_string(),
                    json!(row.get::<_, Option<String>>(2)?),
                ),
                (
                    "wardVersion".to_string(),
                    json!(row.get::<_, Option<String>>(3)?),
                ),
                ("wardHash".to_string(), json!(hex_string(&ward_hash))),
                ("tier".to_string(), json!(tier)),
                ("decision".to_string(), json!(row.get::<_, String>(6)?)),
                (
                    "approver".to_string(),
                    json!(row.get::<_, Option<String>>(7)?),
                ),
                (
                    "diffSha256".to_string(),
                    json!(diff_hash.as_deref().map(hex_string)),
                ),
                ("detail".to_string(), detail),
                ("filesTouched".to_string(), files_touched),
                (
                    "channel".to_string(),
                    json!(row.get::<_, Option<String>>(11)?),
                ),
                (
                    "threadId".to_string(),
                    json!(row.get::<_, Option<String>>(12)?),
                ),
                ("submittedAt".to_string(), json!(row.get::<_, String>(13)?)),
                ("decidedAt".to_string(), json!(row.get::<_, String>(14)?)),
                ("recordedAt".to_string(), json!(row.get::<_, String>(15)?)),
            ]);
            if let Some(raw) = detail_raw {
                record.insert("detailRaw".to_string(), Value::String(raw));
            }
            Ok(Value::Object(record))
        };
        let rows = match event {
            Some(event) => statement
                .query_map(rusqlite::params![familiar_id, limit, event], map_row)?
                .collect::<rusqlite::Result<_>>()?,
            None => statement
                .query_map(rusqlite::params![familiar_id, limit], map_row)?
                .collect::<rusqlite::Result<_>>()?,
        };
        Ok(rows)
    })?;
    json_response(
        200,
        &json!({
            "ok": true,
            "familiarId": familiar_id,
            "records": records,
        }),
    )
}

// `proposal_outcome_unresolved` is accepted too, in
// `validate_ward_audit_event_tag`: its name comes from coven-threads-core,
// whose `tag()` is not a const fn, so it cannot be listed here.
pub(crate) const WARD_AUDIT_EVENT_TAGS: &[&str] = &[
    "proposal_submitted",
    "proposal_window_opened",
    "proposal_approved",
    "proposal_rejected",
    "proposal_vetoed",
    "ward_updated",
    "memory_entry_admitted",
    "principal_authorized_write",
    "validation_verdict",
    "compaction_ledger",
    "apply_audit",
];

pub(crate) fn validate_ward_audit_event_tag(event: &str) -> Result<()> {
    anyhow::ensure!(
        !event.is_empty()
            && event
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
        "Query parameter `event` must be a lowercase ASCII event tag containing only lowercase letters, digits, and `_`."
    );
    anyhow::ensure!(
        WARD_AUDIT_EVENT_TAGS.contains(&event)
            || event == coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag(),
        "Query parameter `event` must be a known ward_audit event tag."
    );
    Ok(())
}

#[cfg(test)]
mod audit_capacity_tests {
    use super::*;

    fn seed_warded_familiar(home: &Path) -> Result<PathBuf> {
        super::tests::seed_warded_familiar(home)
    }

    fn post_edits(home: &Path, body: &str) -> Result<ApiResponse> {
        super::tests::post_edits(home, body)
    }

    fn saturate_ward_audit_capacity(home: &Path) -> Result<i64> {
        super::tests::saturate_ward_audit_capacity(home)
    }

    fn direct_ward_audit_reservation_bytes(
        home: &Path,
        body_bytes: usize,
        edit_count: usize,
    ) -> Result<i64> {
        super::tests::direct_ward_audit_reservation_bytes(home, body_bytes, edit_count)
    }

    fn grow_test_wal_past(
        conn: &rusqlite::Connection,
        store_path: &Path,
        minimum_bytes: u64,
    ) -> Result<u64> {
        conn.execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE IF NOT EXISTS ward_audit_wal_fill (
                 id INTEGER PRIMARY KEY,
                 payload BLOB NOT NULL
             );",
        )?;
        let wal_path = PathBuf::from(format!("{}-wal", store_path.display()));
        for _ in 0..64 {
            conn.execute(
                "INSERT INTO ward_audit_wal_fill(payload) VALUES(zeroblob(65536))",
                [],
            )?;
            let wal_bytes = std::fs::metadata(&wal_path)
                .map(|metadata| metadata.len())
                .unwrap_or_default();
            if wal_bytes > minimum_bytes {
                return Ok(wal_bytes);
            }
        }
        anyhow::bail!("test WAL did not grow beyond {minimum_bytes} bytes")
    }

    #[test]
    fn ward_audit_capacity_rejects_stage_before_proposal_publication() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_warded_familiar(home)?;
        let target = workspace.join("reviewed/skill.md");
        std::fs::create_dir_all(target.parent().context("reviewed parent")?)?;
        std::fs::write(&target, "before")?;
        let before = std::fs::read(&target)?;
        saturate_ward_audit_capacity(home)?;

        let response = post_edits(
            home,
            r#"{"edits":[{"target":"reviewed/skill.md","contents":"must not stage"}]}"#,
        )
        .expect("capacity exhaustion must be a stable API response");

        assert_eq!(response.status, 507, "got {}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "ward_audit_capacity_exceeded");
        assert_eq!(body["error"]["details"]["resource"], "ledger");
        assert_eq!(body["error"]["details"]["writeApplied"], false);
        assert_eq!(std::fs::read(&target)?, before);
        assert!(
            std::fs::read_dir(home.join("pending"))
                .map(
                    |entries| entries.filter_map(std::result::Result::ok).all(|entry| {
                        !crate::proposal_store::is_active_proposal_file(
                            &entry.file_name().to_string_lossy(),
                        )
                    })
                )
                .unwrap_or(true),
            "capacity refusal must not publish a proposal"
        );
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row.get(0))?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[test]
    fn ward_audit_capacity_rejects_direct_tier2_before_write() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_warded_familiar(home)?;
        std::fs::create_dir_all(workspace.join("notes"))?;
        let target = workspace.join("notes/today.md");
        std::fs::write(&target, "before")?;
        saturate_ward_audit_capacity(home)?;

        let response = post_edits(
            home,
            r#"{"edits":[{"target":"notes/today.md","contents":"after"}]}"#,
        )
        .expect("capacity exhaustion must be a stable API response");

        assert_eq!(response.status, 507, "got {}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "ward_audit_capacity_exceeded");
        assert_eq!(body["error"]["details"]["resource"], "ledger");
        assert_eq!(body["error"]["details"]["writeApplied"], false);
        assert_eq!(std::fs::read_to_string(target)?, "before");
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row.get(0))?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[test]
    fn ward_audit_capacity_rejects_decisions_before_claim_or_target_write() -> Result<()> {
        for decision in ["approve", "reject"] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let workspace = seed_warded_familiar(home)?;
            std::fs::create_dir_all(workspace.join("reviewed"))?;
            std::fs::write(workspace.join("reviewed/skill.md"), "before")?;
            let staged = post_edits(
                home,
                r#"{"edits":[{"target":"reviewed/skill.md","contents":"after"}]}"#,
            )?;
            let staged_body: Value = serde_json::from_str(&staged.body)?;
            let proposal_id = staged_body["proposalId"].as_str().context("proposal id")?;
            let pending = PathBuf::from(
                staged_body["pendingPath"]
                    .as_str()
                    .context("pending path")?,
            );
            let pending_before = std::fs::read(&pending)?;
            let conn = store::open_store(&home.join("coven.sqlite3"))?;
            let audit_before: i64 =
                conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row.get(0))?;
            drop(conn);
            saturate_ward_audit_capacity(home)?;

            let response = handle_request_with_body(
                "POST",
                &format!("/api/v1/threads/proposals/{proposal_id}/{decision}"),
                home,
                None,
                Some("{}"),
            )
            .expect("capacity exhaustion must be a stable API response");

            assert_eq!(response.status, 507, "{decision}: {}", response.body);
            let body: Value = serde_json::from_str(&response.body)?;
            assert_eq!(body["error"]["code"], "ward_audit_capacity_exceeded");
            assert_eq!(body["error"]["details"]["resource"], "ledger");
            assert_eq!(body["error"]["details"]["writeApplied"], false);
            assert_eq!(std::fs::read(&pending)?, pending_before);
            assert_eq!(
                std::fs::read_to_string(workspace.join("reviewed/skill.md"))?,
                "before"
            );
            assert!(
                find_any_pending_decision_claim(home, proposal_id).is_none(),
                "capacity refusal must not leave a decision claim"
            );
            let conn = store::open_store(&home.join("coven.sqlite3"))?;
            let audit_after: i64 =
                conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row.get(0))?;
            assert_eq!(audit_after, audit_before);
            let reservations: i64 = conn.query_row(
                "SELECT COUNT(*) FROM coven_ward_audit_reservations",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(reservations, 0);
        }
        Ok(())
    }

    #[test]
    fn stage_reject_cycles_stop_at_durable_audit_capacity() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_warded_familiar(home)?;
        std::fs::create_dir_all(workspace.join("reviewed"))?;
        std::fs::write(workspace.join("reviewed/skill.md"), "before")?;

        let staged = post_edits(
            home,
            r#"{"edits":[{"target":"reviewed/skill.md","contents":"first"}]}"#,
        )?;
        let staged: Value = serde_json::from_str(&staged.body)?;
        let proposal_id = staged["proposalId"].as_str().context("proposal id")?;
        let rejected = handle_request_with_body(
            "POST",
            &format!("/api/v1/threads/proposals/{proposal_id}/reject"),
            home,
            None,
            Some("{}"),
        )?;
        assert_eq!(rejected.status, 200, "got {}", rejected.body);

        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let (used, rows): (i64, i64) = conn.query_row(
            "SELECT capacity.used_bytes, COUNT(audit.id)
             FROM coven_ward_audit_capacity AS capacity
             LEFT JOIN ward_audit AS audit ON TRUE
             WHERE capacity.singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(rows, 2);
        conn.execute(
            "UPDATE coven_ward_audit_capacity
             SET limit_bytes = ?1
             WHERE singleton = 1",
            [used],
        )?;
        drop(conn);

        let blocked = post_edits(
            home,
            r#"{"edits":[{"target":"reviewed/skill.md","contents":"second"}]}"#,
        )?;

        assert_eq!(blocked.status, 507, "got {}", blocked.body);
        assert_eq!(
            std::fs::read_to_string(workspace.join("reviewed/skill.md"))?,
            "before"
        );
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row
                .get::<_, i64>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn ward_audit_capacity_serializes_concurrent_direct_writes_before_mutation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_warded_familiar(home)?;
        std::fs::create_dir_all(workspace.join("notes"))?;
        std::fs::write(workspace.join("notes/a.md"), "before")?;
        std::fs::write(workspace.join("notes/b.md"), "before")?;
        let bodies = [
            r#"{"edits":[{"target":"notes/a.md","contents":"after-a"}]}"#.to_string(),
            r#"{"edits":[{"target":"notes/b.md","contents":"after-b"}]}"#.to_string(),
        ];
        let reservation = bodies
            .iter()
            .map(|body| direct_ward_audit_reservation_bytes(home, body.len(), 1))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max()
            .context("reservation fixture")?;
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        conn.execute(
            "UPDATE coven_ward_audit_capacity
         SET limit_bytes = ?1, used_bytes = 0
         WHERE singleton = 1",
            [reservation],
        )?;
        drop(conn);

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let writers = bodies
            .into_iter()
            .map(|body| {
                let home = home.to_path_buf();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || -> Result<ApiResponse> {
                    barrier.wait();
                    post_edits(&home, &body)
                })
            })
            .collect::<Vec<_>>();
        let responses = writers
            .into_iter()
            .map(|writer| writer.join().expect("Ward writer did not panic"))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            responses
                .iter()
                .filter(|response| response.status == 200)
                .count(),
            1,
            "{responses:?}"
        );
        assert_eq!(
            responses
                .iter()
                .filter(|response| {
                    response.status == 507
                        && serde_json::from_str::<Value>(&response.body).is_ok_and(|body| {
                            body["error"]["code"] == "ward_audit_capacity_exceeded"
                                && body["error"]["details"]["writeApplied"] == false
                        })
                })
                .count(),
            1,
            "{responses:?}"
        );
        let changed = [
            std::fs::read_to_string(workspace.join("notes/a.md"))? == "after-a",
            std::fs::read_to_string(workspace.join("notes/b.md"))? == "after-b",
        ];
        assert_eq!(changed.into_iter().filter(|changed| *changed).count(), 1);
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let audits: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(audits, 1);
        let reservations: i64 = conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(reservations, 0);
        Ok(())
    }

    #[test]
    fn ward_audit_wal_checkpoint_reclaims_idle_wal_but_rejects_pinned_wal() -> Result<()> {
        let body = r#"{"edits":[{"target":"notes/today.md","contents":"after"}]}"#;

        let idle = tempfile::tempdir()?;
        let idle_home = idle.path();
        let idle_workspace = seed_warded_familiar(idle_home)?;
        std::fs::create_dir_all(idle_workspace.join("notes"))?;
        std::fs::write(idle_workspace.join("notes/today.md"), "before")?;
        let idle_store_path = idle_home.join("coven.sqlite3");
        let idle_reservation = u64::try_from(direct_ward_audit_reservation_bytes(
            idle_home,
            body.len(),
            1,
        )?)?;
        let idle_wal_limit = idle_reservation + 64 * 1024;
        let idle_writer = store::open_store(&idle_store_path)?;
        idle_writer.execute(
            "UPDATE coven_ward_audit_capacity
         SET wal_limit_bytes = ?1
         WHERE singleton = 1",
            [i64::try_from(idle_wal_limit)?],
        )?;
        let idle_wal_before = grow_test_wal_past(&idle_writer, &idle_store_path, idle_wal_limit)?;

        let admitted = post_edits(idle_home, body)?;

        assert_eq!(
            admitted.status, 200,
            "an idle WAL should be checkpointed before admission: {}",
            admitted.body
        );
        assert_eq!(
            std::fs::read_to_string(idle_workspace.join("notes/today.md"))?,
            "after"
        );
        let idle_wal_after = std::fs::metadata(format!("{}-wal", idle_store_path.display()))
            .map(|metadata| metadata.len())
            .unwrap_or_default();
        assert!(
            idle_wal_after < idle_wal_before,
            "checkpoint did not reduce the idle WAL ({idle_wal_before} -> {idle_wal_after})"
        );

        let pinned = tempfile::tempdir()?;
        let pinned_home = pinned.path();
        let pinned_workspace = seed_warded_familiar(pinned_home)?;
        std::fs::create_dir_all(pinned_workspace.join("notes"))?;
        std::fs::write(pinned_workspace.join("notes/today.md"), "before")?;
        let pinned_store_path = pinned_home.join("coven.sqlite3");
        let pinned_reservation = u64::try_from(direct_ward_audit_reservation_bytes(
            pinned_home,
            body.len(),
            1,
        )?)?;
        let pinned_wal_limit = pinned_reservation + 64 * 1024;
        let pinned_reader = rusqlite::Connection::open(&pinned_store_path)?;
        pinned_reader.execute_batch("BEGIN; SELECT COUNT(*) FROM ward_audit;")?;
        let pinned_writer = store::open_initialized_store(&pinned_store_path)?;
        pinned_writer.execute(
            "UPDATE coven_ward_audit_capacity
         SET wal_limit_bytes = ?1
         WHERE singleton = 1",
            [i64::try_from(pinned_wal_limit)?],
        )?;
        grow_test_wal_past(&pinned_writer, &pinned_store_path, pinned_wal_limit)?;

        let blocked = post_edits(pinned_home, body)?;

        assert_eq!(blocked.status, 507, "got {}", blocked.body);
        let blocked: Value = serde_json::from_str(&blocked.body)?;
        assert_eq!(blocked["error"]["code"], "ward_audit_capacity_exceeded");
        assert_eq!(blocked["error"]["details"]["resource"], "wal");
        assert_eq!(blocked["error"]["details"]["writeApplied"], false);
        assert_eq!(
            std::fs::read_to_string(pinned_workspace.join("notes/today.md"))?,
            "before"
        );
        Ok(())
    }
}
