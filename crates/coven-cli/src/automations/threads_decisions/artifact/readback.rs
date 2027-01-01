//! A lookup accepts only the four original references. The wire request
//! cannot supply a selection, authorize an action or repair a missing row.
use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    action: String,
    ticket: Expected,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Expected {
    operation: String,
    action_digest: String,
    approval_id: String,
    decision_id: String,
}

pub(in crate::automations) fn lookup(
    conn: &Connection,
    authority: CommandAuthority,
    request_body: &Value,
) -> Result<Value> {
    ensure!(authority == CommandAuthority::OwnerLocal, "owner required");
    let query: Query = serde_json::from_value(request_body.clone())?;
    ensure!(query.action == LOOKUP, "unexpected action");
    let expected = query.ticket;
    let operation = Uuid::parse_str(&expected.operation)?;
    ensure!(
        !operation.is_nil() && id(operation) == expected.operation,
        "invalid operation"
    );
    let ticket = Ticket {
        operation,
        action: expected.action_digest,
        approval_id: expected.approval_id,
        decision_id: expected.decision_id,
    };
    let tx = conn.unchecked_transaction()?;
    let event = request(&tx, &ticket)?;
    let applied = receipt(&tx, &ticket, &event)?.context("missing historical application")?;
    history::verify_prefix(&tx, &applied)?;
    let result = json!({
        "profile": PROFILE,
        "status": "applied",
        "operation": operation,
        "actionDigest": ticket.action,
        "decisionId": ticket.decision_id,
        "target": TARGET,
        "revision": applied.receipt.revision,
        "artifactDigest": applied.receipt.artifact,
        "appliedAt": applied.at,
    });
    ensure!(
        serde_json::to_vec(&result)?.len() <= 4096,
        "oversized receipt"
    );
    tx.commit()?;
    Ok(result)
}
