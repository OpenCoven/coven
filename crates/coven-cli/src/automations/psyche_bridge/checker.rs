//! Historical correlation for the registered v2 digest check.
//!
//! The original activation, attempt, binding and invocation were recorded before
//! worker entry. A terminal receipt authenticates a result and its binding, but
//! cannot authenticate a replacement invocation. Verify both original signatures
//! at decision time without consulting the latest definition or issuing a permit.
use super::*;
use crate::automations::ed25519_trust::{
    authenticate_authority_extension, authenticate_authority_object,
};

pub(super) fn verify(conn: &Connection, key: &str, packet: &Value) -> Result<()> {
    verified_report(conn, key, packet).map(drop)
}

/// Literal checks have no report. Both paths authenticate the original registration.
pub(super) fn verified_report(
    conn: &Connection,
    key: &str,
    packet: &Value,
) -> Result<Option<Value>> {
    authenticate(conn, key, packet).map_err(|_| {
        refused(
            ErrorCode::AuthorityRequired,
            "Original checker evidence is unavailable.",
        )
    })
}

fn authenticate(conn: &Connection, key: &str, packet: &Value) -> Result<Option<Value>> {
    let invocation = &packet["invocation"];
    let request = &packet["request"];
    // The run pins the original definition independently of both the packet
    // and attempt. An incomplete restore cannot opt out by downgrading all
    // packet tags and the attempt descriptor together.
    let (raw, stored): (String, String) = conn.query_row(
        "SELECT a.authority_extension_json,r.definition_json
         FROM automation_attempts a JOIN automation_runs r ON r.id=a.run_id
         WHERE a.adoption_key=?1",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let extension: AutomationAuthorityExtension = serde_json::from_str(&raw)?;
    extension.validate_structure(AuthorityValidationPhase::PreDispatch)?;
    let original = &extension.execution_binding;
    let definition: RoutineDefinition = serde_json::from_str(&stored)?;
    if profile_request(&definition, OUTCOME_PAIR_PROFILE).is_err()
        && original.runtime.descriptor_version.as_str() != OUTCOME_PAIR_VERSION
        && invocation["profile"] != OUTCOME_PAIR_PROFILE
        && request["profile"] != OUTCOME_PAIR_PROFILE
    {
        return Ok(None);
    }
    // A restore cannot turn a projected check into a literal one by removing
    // the opt-in from a run whose observation happened to match the target.
    ensure!(
        packet["executionBinding"]["base"]["definitionDigest"]["value"]
            == super::super::contract::migration::definition_digest(&stored)?,
        "checker definition differs from its original binding"
    );
    let accepted = profile_request(&definition, OUTCOME_PAIR_PROFILE)?;
    if !report::enabled(&definition) {
        ensure!(
            serde_json::to_value(accepted)? == *request,
            "checker request differs from its run"
        );
    }
    let binding = &packet["executionBinding"];
    let base = &binding["base"];
    let typed: PsycheRequest = serde_json::from_value(request.clone())?;
    let workers = Workers::parse(&invocation["workerEnrollment"])?;
    ensure!(
        typed.dispatch_profile() == Some(OUTCOME_PAIR_PROFILE)
            && binding["runtime"]["descriptorVersion"] == OUTCOME_PAIR_VERSION
            && binding["runtime"]["descriptorDigest"]["value"]
                == workers.descriptor_digest(OUTCOME_PAIR_PROFILE)
            && binding["capabilities"]["granted"] == json!(PAIR_CAPABILITIES),
        "checker enrollment differs from the original read grant"
    );
    ensure!(
        packet.as_object().is_some_and(|p| p.len() == 3)
            && invocation["profile"] == OUTCOME_PAIR_PROFILE
            && request["profile"] == OUTCOME_PAIR_PROFILE
            && invocation["audience"] == "psyche.automation.v1"
            && invocation["producerInstance"] == binding["producer"]["instanceId"]
            && invocation["invocationKey"] == key
            && base["adoptionKey"] == key
            && invocation["requestDigest"] == digest(request)?
            && invocation["bindingDigest"]
                == format!(
                    "sha256:{}",
                    binding["integrity"]["value"]
                        .as_str()
                        .context("missing binding digest")?
                )
            && [
                "automationId",
                "automationRevision",
                "definitionDigest",
                "occurrenceId",
                "occurrenceFenceGeneration",
                "runId",
                "attemptId",
                "attemptNumber"
            ]
            .iter()
            .all(|&name| invocation[name] == base[name]),
        "checker invocation differs from its binding"
    );

    // Read the original grant, even after pause or supersession. Do not create
    // missing tables, consult an observation for the principal or reissue authority.
    let (owner, grant): (String, String) = conn.query_row(
        "SELECT g.principal_id, g.request_digest
         FROM automation_psyche_invocations_v1 i
         JOIN automation_attempts a ON a.id=i.attempt_id AND a.adoption_key=i.adoption_key
         JOIN automation_runs r ON r.id=a.run_id AND r.occurrence_id=a.occurrence_id
         JOIN automation_owner_grants g ON g.automation_id=r.automation_id
         JOIN automation_command_adoptions c ON c.adoption_key=g.adoption_key
            AND c.command=g.command AND c.outcome='committed' AND c.revision=g.revision
            AND c.automation_id=g.automation_id AND c.request_digest=g.request_digest
         WHERE i.adoption_key=?1 AND a.id=?2 AND r.id=?3 AND r.automation_id=?4
           AND g.revision=?5 AND g.authority='owner_local' AND a.occurrence_id=?6
           AND a.occurrence_fence_generation=?7 AND a.attempt_number=?8
           AND r.automation_revision=?5 AND r.definition_digest=?9",
        params![
            key,
            base["attemptId"].as_str(),
            base["runId"].as_str(),
            base["automationId"].as_str(),
            base["automationRevision"].as_i64(),
            base["occurrenceId"].as_str(),
            base["occurrenceFenceGeneration"].as_i64(),
            base["attemptNumber"].as_i64(),
            base["definitionDigest"]["value"].as_str()
        ],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    ensure!(
        &serde_json::to_value(original)? == binding
            && binding["principal"]["principalId"] == owner
            && binding["principal"]["authorizationProofRef"] == format!("owner-grant:{grant}"),
        "checker grant differs from original activation"
    );
    let keys = authority_keys::trusted_keys(conn, AuthorityKeyRole::DispatchAuthority)?;
    authenticate_authority_extension(&keys, &extension, AuthorityValidationPhase::PreDispatch)?;
    let auth: AuthorityAuthentication =
        serde_json::from_value(invocation["authentication"].clone())?;
    ensure!(
        auth.key_id == original.authentication.key_id
            && auth.proof_ref == original.authentication.proof_ref,
        "checker invocation signer differs"
    );
    validate_integrity(
        invocation,
        &serde_json::from_value(invocation["integrity"].clone())?,
        &auth,
        INVOCATION_DOMAIN,
    )?;
    authenticate_authority_object(
        &keys,
        &auth,
        &original.producer,
        &original.decision_timestamp,
    )?;
    if report::enabled(&definition) {
        let evidence = report::authenticate(conn, packet, &definition, &typed, original, &keys)?;
        return Ok(Some(evidence));
    }
    Ok(None)
}
