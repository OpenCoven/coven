//! Release of the Ward audit capacity a Threads proposal holds under its
//! `proposal:<id>:<decision>` reservations: superseded and terminal decisions
//! give theirs back, an expiry inherits theirs, and the reservation a writer is
//! actively using is never released. Taking reservations, and deciding when to
//! release them, stay with the API coordinator.

use anyhow::{Context, Result};
use uuid::Uuid;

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

#[cfg(test)]
mod tests;
