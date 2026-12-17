use super::*;

fn terms(n: u8) -> Terms {
    let now = UtcTime::now().timestamp_millis();
    Terms {
        registration: None,
        root: format!("root-{n}"),
        revision: 1,
        previous: None,
        pin: digest(&json!(["agreement", n])).unwrap(),
        automation: format!("automation-{n}"),
        definition: "a".repeat(64),
        principal: format!("principal-{n}"),
        familiar_revision: format!("revision-{n}"),
        declaration: "b".repeat(64),
        checker: digest(&json!(["checker", n])).unwrap(),
        freshness_seconds: 120,
        start_ms: now - 1000,
        expiry_ms: now + 300_000,
        checks: 1,
        repairs: u32::from(n),
    }
}

#[test]
fn finite_competing_connections_keep_one_reservation_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("automation.db");
    let conn = Connection::open(&path).unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    for n in 0..3 {
        install(&tx, &terms(n)).unwrap();
    }
    tx.commit().unwrap();
    drop(conn);
    let pin = terms(1).pin;
    let barrier = std::sync::Barrier::new(2);
    let writers = std::thread::scope(|scope| {
        let attempt = |op| {
            let conn = Connection::open(&path).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            barrier.wait();
            let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate).unwrap();
            let t = current(&tx, &pin).unwrap();
            let result = charge(&tx, &t, "check", op, "evidence", t.checks);
            tx.commit().unwrap();
            result
        };
        let a = scope.spawn(move || attempt("a"));
        let b = scope.spawn(move || attempt("b"));
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(writers.iter().filter(|x| x.is_ok()).count(), 1);
    assert_eq!(
        writers
            .into_iter()
            .find_map(Result::err)
            .unwrap()
            .to_string(),
        "finite allowance exhausted"
    );
    let conn = Connection::open(&path).unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let t = current(&tx, &pin).unwrap();
    assert!(charge(&tx, &t, "check", "late", "value", t.checks).is_err());
    charge(&tx, &t, "repair", "response", "value", t.repairs).unwrap();
    tx.rollback().unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    charge(&tx, &t, "repair", "response", "value", t.repairs).unwrap();
    assert!(charge(&tx, &t, "repair", "duplicate", "value", t.repairs).is_err());
    for n in [0, 2] {
        let other = current(&tx, &terms(n).pin).unwrap();
        charge(
            &tx,
            &other,
            "check",
            &format!("key-{n}"),
            "value",
            other.checks,
        )
        .unwrap();
        assert_eq!(
            charge(&tx, &other, "repair", "other", "value", other.repairs).is_ok(),
            n == 2
        );
    }
    tx.commit().unwrap();
}

#[test]
fn finite_successors_revocation_and_partial_schema_fail_closed() {
    let conn = Connection::open_in_memory().unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let t = terms(1);
    install(&tx, &t).unwrap();
    assert!(install(&tx, &t).is_err());
    let mut next = terms(2);
    next.root = t.root.clone();
    next.revision = 2;
    assert!(install(&tx, &next).is_err());
    next.previous = Some(t.pin.clone());
    install(&tx, &next).unwrap();
    assert!(current(&tx, &t.pin).is_err());
    assert_eq!(current(&tx, &next.pin).unwrap(), next);
    revoke(&tx, &next.pin).unwrap();
    assert!(current(&tx, &next.pin).is_err());
    let mut future = terms(3);
    future.start_ms += 100_000;
    install(&tx, &future).unwrap();
    assert!(current(&tx, &future.pin).is_err());
    revoke(&tx, &future.pin).unwrap();
    let mut expired = terms(4);
    expired.start_ms -= 2000;
    expired.expiry_ms = expired.start_ms + 1;
    install(&tx, &expired).unwrap();
    assert!(current(&tx, &expired.pin).is_err());
    assert!(tx
        .execute("DELETE FROM automation_psyche_finite_v1", [])
        .is_err());
    assert!(tx
        .execute("UPDATE automation_psyche_finite_v1 SET revision=9", [])
        .is_err());
    tx.execute_batch("DROP TRIGGER retain_finite").unwrap();
    assert!(install(&tx, &terms(5)).is_err());
    assert!(schema::generation(&tx).is_err());
}
