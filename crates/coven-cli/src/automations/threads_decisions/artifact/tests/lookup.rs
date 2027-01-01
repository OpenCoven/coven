use super::*;
use crate::automations::psyche_bridge;

fn query(t: &Ticket) -> Value {
    json!({"action":"coven.automations.psyche.rehearsal.lookup.v1",
        "ticket":{"operation":t.operation,"approvalId":t.approval_id,
        "decisionId":t.decision_id,"actionDigest":t.action}})
}

fn observe(conn: &Connection, value: &Value) -> std::result::Result<Value, String> {
    psyche_bridge::execute(value, conn, CommandAuthority::OwnerLocal).map_err(|e| format!("{e:?}"))
}

#[test]
fn exact_owner_read_recovers_original_receipts_without_exposing_authority() {
    let home = Home::new();
    let (_, first, second) = two_revisions(&home);
    let conn = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
    conn.execute_batch("PRAGMA query_only=ON;").unwrap();
    let before = conn.total_changes();
    for (ticket, n, bytes) in [
        (&first, 1, b"local mode".as_slice()),
        (&second, 2, b"second revision".as_slice()),
    ] {
        let q = query(ticket);
        assert!(psyche_bridge::execute(&q, &conn, CommandAuthority::Unauthenticated).is_err());
        let current = observe(&conn, &q).unwrap();
        let at: String = conn
            .query_row(
                "SELECT applied FROM rehearsal_state_v1 WHERE operation=?1",
                [id(ticket.operation)],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            current,
            json!({"profile":PROFILE,"status":"applied","operation":ticket.operation,
            "actionDigest":ticket.action,"decisionId":ticket.decision_id,"target":TARGET,
            "revision":n,"artifactDigest":hash(bytes),"appliedAt":at})
        );
        assert_eq!(observe(&conn, &q).unwrap(), current);
        assert!(serde_json::to_vec(&current).unwrap().len() <= 4096);
    }
    assert_eq!(conn.total_changes(), before);
    assert_eq!(count(&conn), 2);
}

#[test]
fn changed_pending_missing_and_damaged_lookups_have_one_refusal() {
    let home = Home::new();
    let c = &home.conn;
    let s = fixture(&home);
    let ticket = prepare(c, home.path(), &s).unwrap();
    let pending = query(&ticket);
    let refusal = observe(c, &pending).unwrap_err();
    assert!(!refusal.contains(&ticket.decision_id));
    withdraw(c, CommandAuthority::OwnerLocal, &ticket).unwrap();
    let (_, first, second) = two_revisions(&home);
    let valid = query(&second);
    assert!(observe(c, &valid).is_ok());
    let mut invalid = vec![pending];
    for field in ["operation", "approvalId", "decisionId", "actionDigest"] {
        let mut q = valid.clone();
        q["ticket"][field] = query(&first)["ticket"][field].clone();
        invalid.push(q);
        let mut q = valid.clone();
        q["ticket"].as_object_mut().unwrap().remove(field);
        invalid.push(q);
    }
    for (field, value) in [
        ("operation", json!(second.operation.simple().to_string())),
        ("grant", json!(true)),
        ("actionDigest", json!(null)),
    ] {
        let mut q = valid.clone();
        q["ticket"][field] = value;
        invalid.push(q);
    }
    let mut extra = valid.clone();
    extra["confirm"] = json!(true);
    invalid.push(extra);
    let pristine = Connection::open_in_memory().unwrap();
    assert_eq!(observe(&pristine, &valid).unwrap_err(), refusal);
    let schema: i64 = pristine
        .query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))
        .unwrap();
    assert_eq!(schema, 0);
    let before = c.total_changes();
    for q in invalid {
        assert_eq!(observe(c, &q).unwrap_err(), refusal);
    }
    assert_eq!(c.total_changes(), before);
    c.execute_batch("DROP TRIGGER rehearsal_no_change; UPDATE rehearsal_state_v1 SET artifact=X'ff' WHERE revision=1;").unwrap();
    c.execute_batch(DDL).unwrap();
    assert_eq!(observe(c, &valid).unwrap_err(), refusal);
    assert_eq!(count(c), 2);
}
