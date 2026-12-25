//! Recover a bounded view from an exact selection. Only an immutable,
//! consumed owner decision can supply the limits for this view.
use super::*;
use crate::automations::{contract::migration, store};

// Omission selects the current agreement. An explicit null, zero or wrong
// type must never cause the caller to see a different revision instead.
pub(super) fn supplied_revision<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<u8>, D::Error> {
    u8::deserialize(input).map(Some)
}

pub(super) fn inspect(
    conn: &Connection,
    automation: &str,
    revision: u64,
    requested: Option<u8>,
) -> Result<Value> {
    let tx = conn.unchecked_transaction()?;
    let (_, view) = selected(&tx, automation, revision, requested)?;
    tx.commit()?;
    Ok(view)
}

/// Share the signed selection and caller's snapshot with the sample reader.
pub(super) fn selected(
    tx: &Transaction<'_>,
    automation: &str,
    revision: u64,
    requested: Option<u8>,
) -> Result<(Terms, Value)> {
    let definition = store::get_definition(tx, automation)?.context("missing automation")?;
    let hash = definition
        .definition_digest
        .context("missing definition digest")?;
    ensure!(
        definition.revision == revision
            && revision > 0
            && migration::definition_digest(&definition.definition_json)? == hash,
        "changed selection"
    );
    let def: RoutineDefinition = serde_json::from_str(&definition.definition_json)?;
    def.validate_durable().map_err(anyhow::Error::msg)?;
    profile_request(&def, OUTCOME_PAIR_PROFILE)?;
    let reference = def
        .authority
        .and_then(|a| a.psyche_finite_outcome)
        .context("no registration")?;
    ensure!(
        def.id == automation
            && def.name == definition.name
            && serde_json::to_value(def.status)? == definition.status
            && migration::lifecycle_state(&definition.status) == definition.lifecycle_state
            && reference.strip_prefix(FINITE_REFERENCE).is_some_and(valid)
            && schema::has(tx, Adjunct::Finite)?,
        "invalid selection"
    );
    // (kind, operation) is unique. Never fall back to another agreement
    // from the same routine or search the owner's other registrations.
    let fingerprint: String = tx.query_row(
        "SELECT pin FROM automation_psyche_finite_v1 WHERE kind='terms' AND operation=?1",
        [&reference],
        |row| row.get(0),
    )?;
    let (terms, revoked) = retained(tx, &fingerprint)?;
    let accepted = terms
        .registration
        .as_ref()
        .context("missing registration")?;
    ensure!(
        terms.automation == automation
            && accepted.reference == reference
            && accepted.automation_revision <= revision
            && (accepted.automation_revision != revision || terms.definition == hash)
            && owner_grants::read_owner_principal_id(tx)?.as_ref() == Some(&terms.principal),
        "foreign registration"
    );
    let (proposal, receipt) = verify_registration(tx, &terms)?;
    let current = usize::try_from(terms.revision)?;
    let chain = proposal["binding"]["candidate"]["chain"]
        .as_array()
        .context("missing chain")?;
    ensure!(
        (1..=32).contains(&current)
            && chain.len() == current
            && chain[current - 1]["fingerprint"] == fingerprint,
        "invalid chain"
    );
    let wanted = requested.map_or(current, usize::from);
    ensure!(
        (1..=current).contains(&wanted),
        "unknown agreement revision"
    );
    if wanted == current {
        let view = projection(tx, revision, &terms, revoked, &proposal, &receipt)?;
        Ok((terms, view))
    } else {
        // The only locator comes from the authenticated, selected chain.
        // Reopen the prior decision under its own signature and verify the
        // entire prefix. Never cross into another automation or principal.
        let pin = pin(&chain[wanted - 1], "fingerprint")?;
        let (prior, stopped) = retained(tx, &pin)?;
        ensure!(
            prior.root == terms.root
                && prior.automation == automation
                && prior.principal == terms.principal
                && prior.revision == i64::try_from(wanted)?
                && prior
                    .registration
                    .as_ref()
                    .is_some_and(|r| r.automation_revision < accepted.automation_revision),
            "different agreement"
        );
        let (before, confirmed) = verify_registration(tx, &prior)?;
        ensure!(
            before["binding"]["candidate"]["chain"] == json!(&chain[..wanted]),
            "changed prefix"
        );
        let view = projection(tx, revision, &prior, stopped, &before, &confirmed)?;
        Ok((prior, view))
    }
}

fn projection(
    tx: &Transaction<'_>,
    revision: u64,
    terms: &Terms,
    revoked: bool,
    proposal: &Value,
    receipt: &Value,
) -> Result<Value> {
    let accepted = terms
        .registration
        .as_ref()
        .context("missing registration")?;
    let signed = &proposal["binding"]["readback"]["terms"];
    let response = text(signed, "response")?;
    ensure!(
        matches!(response, "Observe" | "Propose" | "RequestAuthorization"),
        "bad response"
    );
    // This is the accepted evidence policy. A historical checker digest
    // does not identify a current result or confer permission to run.
    let mut view = lifecycle::observation(tx, terms, revoked, receipt)?;
    view["definitionRevision"] = json!(revision);
    view["acceptedDefinitionRevision"] = json!(accepted.automation_revision);
    view["previous"] = json!(terms.previous);
    view["startsAt"] = json!(UtcTime::from_timestamp_millis(terms.start_ms)
        .context("start")?
        .millis_z());
    view["freshnessSeconds"] = json!(terms.freshness_seconds);
    view["response"] = json!(response);
    view["checker"] = json!(terms.checker);
    for field in ["criteria", "scope", "triggers"] {
        view[field] = json!(pin(signed, field)?);
    }
    ensure!(
        serde_json::to_vec(&view)?.len() <= 4096,
        "oversized inspection"
    );
    Ok(view)
}
