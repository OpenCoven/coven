//! Owner-local single-use decision artifacts for distinct protected profiles.
use super::*;
use crate::timestamp::UtcTime;
use coven_threads_core::automation_authority::{validate_proposal, verify_dispatch};

fn sign(
    conn: &Connection,
    home: &Path,
    role: AuthorityKeyRole,
    domain: Domain,
    body: &Value,
) -> Result<Value> {
    let key =
        authority_keys::existing_signing_key(conn, home, role)?.context("missing authority key")?;
    Ok(sign_artifact(body, domain, &RoleSigner(&key))?)
}

pub(crate) fn proposal(conn: &Connection, home: &Path, d: &ThreadsDecision) -> Result<Value> {
    anyhow::ensure!(
        d.outcome == "degrade_to_proposal",
        "not a proposal decision"
    );
    let proposal = sign(
        conn,
        home,
        AuthorityKeyRole::ThreadsDecision,
        Domain::Proposal,
        &json!({
        "schema_version":"opencoven.automation-proposal/v1",
        "proposal_id":format!("proposal:{}",d.decision_digest),
        "request_digest":d.request_digest,"action_digest":d.request["action"]["digest"],
        "intended_target": d.request["automation"]["id"],"status":"not_executed","protected_effects_performed":false,
        "result_claim":"proposal_only","requires_new_adoption":true,"content_digest":d.decision_digest,
        "created_at":d.decision["issued_at"],"privacy":"internal"}),
    )?;
    check_proposal(conn, d, &proposal)?;
    Ok(proposal)
}

pub(crate) fn check_proposal(
    conn: &Connection,
    d: &ThreadsDecision,
    proposal: &Value,
) -> Result<()> {
    anyhow::ensure!(
        d.outcome == "degrade_to_proposal"
            && proposal["request_digest"] == d.request_digest
            && proposal["content_digest"] == d.decision_digest
            && proposal["action_digest"] == d.request["action"]["digest"]
            && proposal["intended_target"] == d.request["automation"]["id"],
        "proposal differs from its signed decision"
    );
    let ring = keyring_at(
        conn,
        d.request["principal"]["id"]
            .as_str()
            .context("missing principal")?,
        d.decided_at,
    )?;
    validate_proposal(proposal, &ring, &Ed25519)?;
    Ok(())
}

fn event(
    conn: &Connection,
    home: &Path,
    d: &ThreadsDecision,
    at: &str,
    approval_id: &str,
    transition: Option<(&Value, &Value)>,
) -> Result<Value> {
    let mut body = json!({"schema_version":"opencoven.automation-approval-event/v1","approval_id":approval_id,
        "request_digest": d.request_digest,"decision_digest":d.decision_digest,"approval_digest":null,
        "sequence":1,"previous_event_digest":null,"from_state":"required","to_state":"requested","event":"request",
        "occurred_at":at,"actor":"threads_authority","execution_phase":"not_applicable","dispatch_disposition":"not_applicable",
        "consumption":null,"occurrence_disposition":null});
    if let Some((previous, approval)) = transition {
        body["sequence"] = json!(2);
        body["previous_event_digest"] = json!(prefixed_digest(previous, Domain::ApprovalEvent)?);
        body["approval_digest"] = json!(prefixed_digest(approval, Domain::Approval)?);
        body["from_state"] = json!("requested");
        body["to_state"] = json!("approved");
        body["event"] = json!("approve");
    }
    body["event_id"] = json!(format!("event:{approval_id}:{}", body["sequence"]));
    sign(
        conn,
        home,
        AuthorityKeyRole::ThreadsDecision,
        Domain::ApprovalEvent,
        &body,
    )
}

pub(crate) fn request_event(
    conn: &Connection,
    home: &Path,
    d: &ThreadsDecision,
    id: &str,
) -> Result<Value> {
    anyhow::ensure!(
        d.outcome == "requires_approval",
        "requires an approval decision"
    );
    event(conn, home, d, &timestamp(d.decided_at), id, None)
}

pub(crate) fn consent(
    conn: &Connection,
    home: &Path,
    d: &ThreadsDecision,
    requested: &Value,
    now: UtcTime,
) -> Result<Value> {
    anyhow::ensure!(
        d.request["versions"]["manifest"] != super::artifact::PROFILE
            && d.request["versions"]["manifest"] != FINITE_PROFILE,
        "separate profile-specific confirmation required"
    );
    consent_for(
        conn,
        home,
        d,
        requested,
        now,
        "Record the owner-confirmed fixture marker.",
    )
}

pub(super) fn artifact_consent(
    conn: &Connection,
    home: &Path,
    d: &ThreadsDecision,
    requested: &Value,
    now: UtcTime,
) -> Result<Value> {
    anyhow::ensure!(
        d.request["versions"]["manifest"] == super::artifact::PROFILE,
        "wrong artifact profile"
    );
    consent_for(
        conn,
        home,
        d,
        requested,
        now,
        "Apply the owner-confirmed disposable rehearsal state revision.",
    )
}

pub(crate) const FINITE_PROFILE: &str = "coven.psyche.finite-registration.v1";

pub(crate) fn finite_consent(
    conn: &Connection,
    home: &Path,
    d: &ThreadsDecision,
    requested: &Value,
    now: UtcTime,
) -> Result<Value> {
    anyhow::ensure!(
        d.request["versions"]["manifest"] == FINITE_PROFILE,
        "wrong registration profile"
    );
    consent_for(
        conn,
        home,
        d,
        requested,
        now,
        "Register the exact owner-confirmed finite agreement revision.",
    )
}

fn consent_for(
    conn: &Connection,
    home: &Path,
    d: &ThreadsDecision,
    requested: &Value,
    now: UtcTime,
    reason: &str,
) -> Result<Value> {
    let r = &d.request;
    let owner = r["principal"]["id"].as_str().context("missing owner")?;
    let key = authority_keys::existing_signing_key(conn, home, AuthorityKeyRole::OwnerPrincipal)?
        .context("missing principal key")?;
    let at = timestamp(now);
    let id = requested["approval_id"]
        .as_str()
        .context("missing requested approval")?;
    let runtime = &r["context"]["runtime"];
    let approval = sign_artifact(
        &json!({"schema_version":"opencoven.automation-approval/v1","approval_id":id,
            "approving_principal":{"id":owner,"key_ref":key.record().key_id},
            "request_digest":d.request_digest,"decision_digest":d.decision_digest,"familiar_id":r["familiar"]["id"],
            "familiar_embodiment_digest":r["familiar"]["embodiment_digest"],"automation":r["automation"],"authorized_principal_id":owner,
            "occurrence_id":r["execution"]["occurrence_id"],"run_id":r["execution"]["run_id"],"attempt":r["execution"]["attempt"],
            "fence_generation":r["execution"]["fence_generation"],"action_digest":r["action"]["digest"],"capabilities":r["requested_capabilities"],
            "scopes":r["scopes"],"project_id":r["context"]["project_id"],"workspace_id":r["context"]["workspace_id"],
            "runtime_id":runtime["id"],"runtime_descriptor_digest":runtime["descriptor_digest"],"runtime_capabilities":runtime["capabilities"],
            "versions":r["versions"],"use":{"kind":"single_use"},"issued_at":at,"expires_at":r["replay"]["expires_at"],
            "nonce":format!("approve:{}",uuid::Uuid::new_v4()),"rationale":{"text":reason,"privacy":"internal"}
        }),
        Domain::Approval,
        &RoleSigner(&key),
    )?;
    let approved = event(conn, home, d, &at, id, Some((requested, &approval)))?;
    let mut consumption = consumption_snapshot_in(conn, home, d, now)?;
    consumption
        .as_object_mut()
        .context("invalid snapshot")?
        .remove("integrity");
    consumption["approval_heads"] = json!([{"approval_id":id,"head_event_digest":prefixed_digest(&approved,Domain::ApprovalEvent)?,"usage_count":0}]);
    let consumption = sign(
        conn,
        home,
        AuthorityKeyRole::ThreadsDecision,
        Domain::ConsumptionSnapshot,
        &consumption,
    )?;
    let snapshot = json!({"now":at,"principal_id":owner,"familiar_id":r["familiar"]["id"],"familiar_embodiment_digest":r["familiar"]["embodiment_digest"],
        "automation_id":r["automation"]["id"],"definition_revision":r["automation"]["definition_revision"],"definition_digest":r["automation"]["definition_digest"],
        "occurrence_id":r["execution"]["occurrence_id"],"run_id":r["execution"]["run_id"],"attempt":r["execution"]["attempt"],"fence_generation":r["execution"]["fence_generation"],
        "action_digest":r["action"]["digest"],"runtime_id":runtime["id"],"runtime_descriptor_digest":runtime["descriptor_digest"],
        "runtime_capabilities":runtime["capabilities"],"project_id":r["context"]["project_id"],"workspace_id":r["context"]["workspace_id"],
        "policy":d.policy["policy"],"policy_digest":d.policy["policy_digest"],"manifest":d.policy["manifest"],"manifest_digest":d.policy["manifest_digest"],
        "consumption_revision":consumption["store_revision"],"policy_snapshot":d.policy,"approval_authorization_policy_snapshot":null});
    let bundle = json!({"request":r,"decision":d.decision,"approval":approval,"approval_authorization_request":null,"approval_authorization_decision":null,
        "lifecycle_events":[requested,approved],"consumption_snapshot":consumption,"snapshot":snapshot});
    check_bundle(conn, d, requested, &bundle, &at)?;
    anyhow::ensure!(
        consume_in(conn, d, now)?.is_ok(),
        "replayed protected decision"
    );
    Ok(bundle)
}

fn check_bundle(
    conn: &Connection,
    d: &ThreadsDecision,
    requested: &Value,
    bundle: &Value,
    at: &str,
) -> Result<()> {
    let now = profile_instant(at).context("invalid signed approval time")?;
    anyhow::ensure!(
        bundle["request"] == d.request
            && bundle["decision"] == d.decision
            && bundle["snapshot"]["policy_snapshot"] == d.policy
            && bundle["snapshot"]["now"] == at
            && bundle["approval"]["issued_at"] == at
            && bundle["consumption_snapshot"]["recorded_at"] == at
            && bundle["lifecycle_events"][0] == *requested
            && bundle["lifecycle_events"]
                .as_array()
                .is_some_and(|v| v.len() == 2),
        "approval differs from original decision or lifecycle"
    );
    let owner = d.request["principal"]["id"]
        .as_str()
        .context("missing owner")?;
    let required =
        verify_dispatch(bundle, &keyring_at(conn, owner, now)?, &Ed25519)?.required_consumption;
    anyhow::ensure!(
        required.decision_digest == d.decision_digest
            && required.approval_id.as_deref() == requested["approval_id"].as_str()
            && required.approval_usage_before == Some(0),
        "different approval consumption required"
    );
    Ok(())
}

pub(crate) fn check_consumed_bundle(
    conn: &Connection,
    d: &ThreadsDecision,
    requested: &Value,
    bundle: &Value,
    at: &str,
) -> Result<()> {
    check_bundle(conn, d, requested, bundle, at)?;
    let (event_time, predecessor):(String,i64)=conn.query_row(
        "SELECT recorded_at, (SELECT COALESCE(MAX(previous.revision),0) FROM automation_threads_store_events previous WHERE previous.revision<event.revision)
         FROM automation_threads_store_events event WHERE kind='consumption' AND decision_id=?1",
        [d.decision["decision_id"].as_str().context("missing decision id")?],|r|Ok((r.get(0)?,r.get(1)?)))?;
    anyhow::ensure!(
        event_time == at && bundle["consumption_snapshot"]["store_revision"] == predecessor,
        "consumption differs from retained decision"
    );
    Ok(())
}
