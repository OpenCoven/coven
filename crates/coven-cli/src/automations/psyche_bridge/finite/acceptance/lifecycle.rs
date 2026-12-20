//! Owner-local lifecycle of one already confirmed registration. Nothing in
//! this projection authorizes dispatch or certifies a checker result.
use super::*;

fn accepted(
    tx: &Transaction<'_>,
    ticket: &Ticket,
    principal: &str,
    fingerprint: &str,
) -> Result<(Terms, bool, Value)> {
    ensure!(
        owner_grants::read_owner_principal_id(tx)?.as_deref() == Some(principal),
        "owner changed"
    );
    let (expected, proposal) = pending(tx, ticket.operation)?;
    ensure!(&expected == ticket, "different ticket");
    let receipt = terminal(tx, ticket, &proposal)?.context("pending registration")?;
    ensure!(
        receipt["status"] == "registered" && receipt["fingerprint"] == fingerprint,
        "registration differs"
    );
    let (terms, revoked) = retained(tx, fingerprint)?;
    ensure!(
        terms.principal == principal
            && terms.registration.is_some()
            && proposal["binding"]["projection"] == json!(terms),
        "stored terms differ"
    );
    Ok((terms, revoked, receipt))
}

// A stop is permanent for this fingerprint. A retry after a lost reply
// addresses the same marker, even if a successor was installed meanwhile.
pub(super) fn stop(
    conn: &Connection,
    ticket: Ticket,
    principal: &str,
    fingerprint: &str,
) -> Result<Value> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let (terms, revoked, _) = accepted(&tx, &ticket, principal, fingerprint)?;
    if !revoked {
        ensure!(
            prior(&tx, &terms.root)? == Some((terms.revision, terms.pin.clone())),
            "superseded agreement"
        );
        revoke(&tx, fingerprint)?;
    }
    tx.commit()?;
    Ok(json!({"ticket":ticket,"fingerprint":fingerprint,"status":"revoked"}))
}

fn budget(limit: u32, spent: u32) -> Result<Value> {
    let remaining = limit.checked_sub(spent).context("overspent agreement")?;
    Ok(json!({"limit":limit,"spent":spent,"remaining":remaining}))
}

fn state(
    tx: &Transaction<'_>,
    terms: &Terms,
    revoked: bool,
    spent: u32,
    now: i64,
) -> Result<&'static str> {
    if revoked {
        return Ok("revoked");
    }
    if prior(tx, &terms.root)? != Some((terms.revision, terms.pin.clone())) {
        return Ok("superseded");
    }
    if now >= terms.expiry_ms {
        return Ok("expired");
    }
    if now < terms.start_ms {
        return Ok("not_started");
    }
    let definition =
        crate::automations::store::get_definition_with_tombstone(tx, &terms.automation, true)?
            .context("missing definition")?;
    let registration = terms
        .registration
        .as_ref()
        .context("missing registration")?;
    if definition.tombstoned_at.is_none() && definition.lifecycle_state == "paused" {
        return Ok("paused");
    }
    if registration.verify(tx, terms, None).is_err() {
        return Ok("blocked");
    }
    Ok(if spent == terms.checks {
        "check_budget_exhausted"
    } else {
        "registered"
    })
}

pub(super) fn status(
    conn: &Connection,
    ticket: Ticket,
    principal: &str,
    fingerprint: &str,
) -> Result<Value> {
    let tx = conn.unchecked_transaction()?;
    let (terms, revoked, receipt) = accepted(&tx, &ticket, principal, fingerprint)?;
    let mut result = observation(&tx, &terms, revoked, &receipt)?;
    result["ticket"] = json!(ticket);
    tx.commit()?;
    Ok(result)
}

// Both recovery paths use the same owner snapshot, clock and accounting.
pub(super) fn observation(
    tx: &Transaction<'_>,
    terms: &Terms,
    revoked: bool,
    receipt: &Value,
) -> Result<Value> {
    let fingerprint = &terms.pin;
    // A missing result means only that no settlement was retained. It is
    // never proof of non-entry, a safe cancellation, or a refundable charge.
    let (checks, repairs, unsettled): (u32, u32, u32) = tx.query_row(
        "SELECT COUNT(*) FILTER (WHERE s.kind='check'),
                COUNT(*) FILTER (WHERE s.kind='repair'),
                COUNT(*) FILTER (WHERE s.kind='check' AND r.adoption_key IS NULL)
         FROM automation_psyche_finite_v1 s
         LEFT JOIN automation_psyche_results_v1 r ON r.adoption_key=s.operation
         WHERE s.pin=?1 AND s.kind IN ('check','repair')",
        [fingerprint],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let now = UtcTime::now();
    let status = state(tx, terms, revoked, checks, now.timestamp_millis())?;
    Ok(json!({
        "fingerprint":fingerprint, "at":receipt["at"],
        "automationId":terms.automation,"revision":terms.revision,
        "status":status,"observedAt":now.millis_z(),
        "expiresAt":UtcTime::from_timestamp_millis(terms.expiry_ms).context("expiry")?.millis_z(),
        "checks":budget(terms.checks,checks)?,"repairs":budget(terms.repairs,repairs)?,
        "checksWithoutSettlement":unsettled
    }))
}
