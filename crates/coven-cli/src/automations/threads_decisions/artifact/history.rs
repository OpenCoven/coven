//! Authenticated local revisions. Stay inside one transaction. A damaged
//! tail can leave a spent Threads decision without any target bytes. In
//! that case its slot is unknown and a new write must wait for reconciliation.
use super::*;

pub(super) fn require_accounted_decisions(conn: &Connection, slot: &str) -> Result<()> {
    let inconsistent: bool = conn.query_row(
        "SELECT EXISTS (
           SELECT 1 FROM automation_threads_decisions d
           LEFT JOIN rehearsal_requests_v1 r ON r.decision=d.decision_id
           LEFT JOIN rehearsal_state_v1 s ON s.operation=r.operation
           LEFT JOIN automation_threads_store_events c
             ON c.decision_id=d.decision_id AND c.kind='consumption'
           WHERE d.adoption_key GLOB 'rehearsal:*' AND
             (r.operation IS NULL OR d.adoption_key != 'rehearsal:' || r.operation
              OR (c.revision IS NULL) != (s.operation IS NULL))
         ) OR EXISTS (
           SELECT 1 FROM rehearsal_requests_v1 r
           LEFT JOIN automation_threads_decisions d ON d.decision_id=r.decision
           LEFT JOIN automation_threads_store_events a
             ON a.decision_id=r.decision AND a.kind='adoption'
           WHERE d.adoption_key IS NOT ('rehearsal:' || r.operation)
              OR a.revision IS NULL OR a.revision<=0
         ) OR EXISTS (
           SELECT 1 FROM automation_threads_store_events e
           LEFT JOIN automation_threads_decisions d USING(decision_id)
           WHERE d.decision_id IS NULL
         )",
        [],
        |row| row.get(0),
    )?;
    ensure!(!inconsistent, "unaccounted rehearsal history");

    // A moved row could make the selected slot look empty. For other rows
    // verify only their signed location. A damaged payload in an independent
    // slot must not prevent recovery or use of a healthy one.
    let mut stmt = conn.prepare(
        "SELECT s.slot,s.operation,r.decision FROM rehearsal_state_v1 s
         LEFT JOIN rehearsal_requests_v1 r USING(operation) WHERE s.slot<>?1",
    )?;
    let mut rows = stmt.query([slot])?;
    while let Some(row) = rows.next()? {
        let other: String = row.get(0)?;
        let op: String = row.get(1)?;
        let id: String = row.get(2)?;
        let d = recorded_existing(conn, &id)?.map_err(|_| anyhow::anyhow!("unknown target"))?;
        ensure!(
            d.decision["decision_id"] == id
                && d.request["versions"]["manifest"] == PROFILE
                && d.request["replay"]["adoption_key"] == format!("rehearsal:{op}")
                && signed_slot(&d)? == other,
            "misplaced rehearsal history"
        );
    }
    Ok(())
}

pub(super) fn signed_slot(d: &ThreadsDecision) -> Result<String> {
    let context = &d.request["context"];
    digest(&json!([
        PROFILE,
        context["project_id"],
        context["workspace_id"],
        TARGET
    ]))
}

pub(super) fn head(conn: &Connection, slot: &str, through: i64) -> Result<(i64, String)> {
    let mut stmt = conn.prepare(
        "SELECT s.revision,s.operation,r.action,r.approval,r.decision
         FROM rehearsal_state_v1 s LEFT JOIN rehearsal_requests_v1 r USING(operation)
         WHERE s.slot=?1 AND s.revision<=?2 ORDER BY s.revision",
    )?;
    let mut rows = stmt.query(params![slot, through])?;
    let mut revision = 0;
    let mut previous = hash(&[]);
    while let Some(row) = rows.next()? {
        let current: i64 = row.get(0)?;
        ensure!(current == revision + 1, "missing target revision");
        let operation: String = row.get(1)?;
        let t = Ticket {
            operation: Uuid::parse_str(&operation)?,
            action: row.get(2)?,
            approval_id: row.get(3)?,
            decision_id: row.get(4)?,
        };
        ensure!(id(t.operation) == operation, "invalid operation id");
        let event = retained_event(conn, &t)?;
        let applied = receipt(conn, &t, &event)?.context("missing target history")?;
        ensure!(
            applied.slot == slot
                && applied.receipt.revision == current
                && applied.previous == previous,
            "target history changed"
        );
        revision = current;
        previous = applied.receipt.artifact;
    }
    Ok((revision, previous))
}

pub(super) fn verify_prefix(conn: &Connection, applied: &Applied) -> Result<()> {
    let previous = applied.receipt.revision - 1;
    let (revision, digest) = head(conn, &applied.slot, previous)?;
    ensure!(
        revision == previous && digest == applied.previous,
        "incomplete target history"
    );
    Ok(())
}

pub(super) fn exact_adoption(conn: &Connection, t: &Ticket, d: &ThreadsDecision) -> Result<()> {
    let key = format!("rehearsal:{}", t.operation);
    let request_id = format!("request:{}", t.operation);
    ensure!(
        d.outcome == "requires_approval"
            && d.decision["decision_id"] == t.decision_id
            && d.request["request_id"] == request_id
            && d.request["replay"]["adoption_key"] == key
            && t.approval_id == format!("approval:{}", t.operation)
            && d.request["action"]["digest"] == t.action
            && d.request["versions"]["manifest"] == PROFILE,
        "unrelated rehearsal request"
    );
    let matched: bool = conn.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM automation_threads_decisions d
           JOIN automation_threads_store_events a USING(decision_id)
           LEFT JOIN automation_threads_store_events c
             ON c.decision_id=d.decision_id AND c.kind='consumption'
           WHERE a.kind='adoption' AND a.revision>0
             AND (c.revision IS NULL OR a.revision<c.revision)
             AND d.decision_id=?1 AND d.adoption_key=?2
             AND d.request_id=?3 AND d.request_digest=?4 AND d.decision_digest=?5
             AND d.nonce=?6 AND d.outcome='requires_approval'
             AND a.recorded_at=d.decided_at AND d.decided_at=?7)",
        params![
            t.decision_id,
            key,
            request_id,
            d.request_digest,
            d.decision_digest,
            d.request["replay"]["nonce"].as_str(),
            timestamp(d.decided_at)
        ],
        |row| row.get(0),
    )?;
    ensure!(matched, "inconsistent rehearsal adoption");
    Ok(())
}
