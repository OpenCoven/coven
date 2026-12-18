//! A fresh client knows only the selected definition and the accepted link.
use super::*;

fn select(t: &finite::Terms, revision: u64) -> Value {
    json!({"action":"coven.automations.psyche.finite.samples.v1",
        "automationId":"digest","expectedRevision":revision,
        "agreementRevision":t.revision,"expectedFingerprint":t.pin})
}

fn samples(conn: &Connection, t: &finite::Terms, revision: u64) -> Value {
    execute(&select(t, revision), conn, CommandAuthority::OwnerLocal).unwrap()
}

fn denied(conn: &Connection, input: &Value) {
    let failure = execute(input, conn, CommandAuthority::OwnerLocal).unwrap_err();
    assert_eq!(failure.code(), ErrorCode::AuthorityRequired);
}

#[test]
fn cold_reads_match_each_original_packet_and_signed_settlement_including_repeat_samples() {
    let (home, project, t) = fixture();
    denied(&home.conn, &select(&t, 1));
    let mut expected = vec![];
    for (index, (rev, ready)) in [(1, true), (2, false), (2, false), (3, true)]
        .into_iter()
        .enumerate()
    {
        let key = format!("dispatch:samples:{index}");
        let source = sample(rev, ready);
        write(project.path(), &source);
        let pair = dispatch_key(&home, &key, host).unwrap();
        let mut entry = json!({
            "attemptId":pair["packet"]["invocation"]["attemptId"],
            "packetDigest":digest(&pair["packet"]).unwrap(),
            "reportRevision":rev,"sourceDigest":digest(&source).unwrap(),
            "reportedDependencies":source["dependencies"],"status":"unsettled"
        });
        let pending = samples(&home.conn, &t, 1);
        assert_eq!(pending["checksSpent"], index + 1);
        assert_eq!(pending["checksWithoutSettlement"], 1);
        assert!(pending["samples"].as_array().unwrap().contains(&entry));
        let settled = settle_key(&home, &key, &pair["result"]);
        entry["status"] = json!("settled");
        entry["receiptId"] = settled["baseReceipt"]["receiptId"].clone();
        entry["producedAt"] = settled["baseReceipt"]["producedAt"].clone();
        entry["outcome"] = json!(if ready { "succeeded" } else { "failed" });
        expected.push(entry);
    }
    expected.sort_by_key(|s| {
        (
            s["reportRevision"].as_u64().unwrap(),
            s["attemptId"].as_str().unwrap().to_owned(),
        )
    });
    // History must survive the disappearance of today's mutable project input.
    std::fs::remove_file(project.path().join(INPUT)).unwrap();
    let conn = reopen(&home);
    conn.execute_batch("PRAGMA query_only=ON").unwrap();
    let before = conn.total_changes();
    let mut want = json!({
        "automationId":"digest","definitionRevision":1,"acceptedDefinitionRevision":1,
        "agreementRevision":1,"fingerprint":t.pin,"checksSpent":4,
        "checksWithoutSettlement":0,"samples":expected
    });
    assert_eq!(samples(&conn, &t, 1), want);
    assert_eq!(samples(&conn, &t, 1), want);
    assert_eq!(before, conn.total_changes());
    let (_, pause) = route_action_with_authority(
        json!({"action":"coven.automations.definition.pause.v1","id":"digest","expectedRevision":1,"adoptionKey":"pause:samples"}),
        &home.conn,
        &NoopSessionRuntime,
        CommandAuthority::OwnerLocal,
    );
    assert!(pause.accepted);
    denied(&conn, &select(&t, 1));
    want["definitionRevision"] = json!(2);
    assert_eq!(samples(&conn, &t, 2), want);
    let tx = home.conn.unchecked_transaction().unwrap();
    finite::revoke(&tx, &t.pin).unwrap();
    tx.commit().unwrap();
    assert_eq!(samples(&reopen(&home), &t, 2), want);
    accounting(&home, 4);
}

#[test]
fn only_owner_and_exact_registration_select_a_sample() {
    let (home, _project, t) = fixture();
    let pair = dispatch_key(&home, KEY, host).unwrap();
    let valid = select(&t, 1);
    let observation = samples(&home.conn, &t, 1);
    assert_eq!(observation["samples"][0]["status"], "unsettled");
    assert!(!observation.to_string().contains(KEY));
    assert_eq!(
        observation["samples"][0]["packetDigest"],
        digest(&pair["packet"]).unwrap()
    );
    assert!(execute(&valid, &home.conn, CommandAuthority::Unauthenticated).is_err());
    for (field, value) in [
        ("automationId", json!("another")),
        ("expectedRevision", json!(2)),
        ("agreementRevision", json!(2)),
        ("agreementRevision", json!(0)),
        ("expectedFingerprint", json!(sha("different"))),
        ("adoptionKey", json!(KEY)),
        ("profile", json!(PROFILE)),
    ] {
        let mut invalid = valid.clone();
        invalid[field] = value;
        denied(&home.conn, &invalid);
    }
    for field in [
        "automationId",
        "expectedRevision",
        "agreementRevision",
        "expectedFingerprint",
    ] {
        let mut invalid = valid.clone();
        invalid[field] = Value::Null;
        denied(&home.conn, &invalid);
        invalid.as_object_mut().unwrap().remove(field);
        denied(&home.conn, &invalid);
    }
    let (literal, _other, terms, _ticket) = accepted_registration();
    run(dispatch(OUTCOME), &literal.conn, literal.path(), pair_host).unwrap();
    denied(&literal.conn, &select(&terms, 1));
    assert_eq!(samples(&home.conn, &t, 1), observation);
}

#[test]
fn damaged_charge_cannot_hide_behind_a_valid_later_sample() {
    let (home, project, t) = fixture();
    for (key, rev) in [(KEY, 1), ("dispatch:later", 2)] {
        write(project.path(), &sample(rev, true));
        let pair = dispatch_key(&home, key, host).unwrap();
        settle_key(&home, key, &pair["result"]);
    }
    assert_eq!(samples(&home.conn, &t, 1)["checksSpent"], 2);
    let mut evidence = lookup(&home, KEY, &t.pin)["reportEvidence"].clone();
    evidence["sourceDigest"] = json!(sha("changed"));
    replace_charge(&home, KEY, &evidence);
    denied(&reopen(&home), &select(&t, 1));
}

#[test]
fn partial_restore_cannot_shrink_the_charge_set_or_hide_a_settled_receipt() {
    for (guard, table, filter) in [
        (
            "retain_finite",
            "automation_psyche_finite_v1",
            "kind='check' AND operation=?1",
        ),
        (
            "automation_psyche_result_retained",
            "automation_psyche_results_v1",
            "adoption_key=?1",
        ),
    ] {
        let (home, _project, t) = fixture();
        for key in [KEY, "dispatch:another"] {
            let pair = dispatch_key(&home, key, host).unwrap();
            settle_key(&home, key, &pair["result"]);
        }
        assert_eq!(samples(&home.conn, &t, 1)["checksSpent"], 2);
        let tx = home.conn.unchecked_transaction().unwrap();
        let trigger: String = tx
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name=?1",
                [guard],
                |row| row.get(0),
            )
            .unwrap();
        tx.execute_batch(&format!("DROP TRIGGER {guard}")).unwrap();
        assert_eq!(
            tx.execute(&format!("DELETE FROM {table} WHERE {filter}"), [KEY])
                .unwrap(),
            1
        );
        tx.execute_batch(&trigger).unwrap();
        tx.commit().unwrap();
        denied(&reopen(&home), &select(&t, 1));
    }
}

#[test]
fn refuse_crossed_and_unknown_unsettled_states() {
    for statement in [
        "UPDATE automation_runs SET status='cancelled'",
        "UPDATE automation_runs SET status='unexpected'",
        "UPDATE automation_occurrences SET state='cancelled'",
        "UPDATE automation_attempts SET state='cancelled'",
        "UPDATE automation_runs SET status='cancelled';
         UPDATE automation_attempts SET state='cancelled';
         UPDATE automation_occurrences SET state='cancelled'",
    ] {
        // A committed terminal attempt is immutable. Use a new store per fault.
        let (home, _project, t) = fixture();
        dispatch_key(&home, KEY, host).unwrap();
        assert_eq!(samples(&home.conn, &t, 1)["checksWithoutSettlement"], 1);
        let tx = home.conn.unchecked_transaction().unwrap();
        tx.execute_batch(statement).unwrap();
        tx.commit().unwrap();
        denied(&reopen(&home), &select(&t, 1));
    }
}

#[test]
fn confirmed_no_entry_keeps_the_charge_and_requires_stop_evidence() {
    let (home, _project, t) = fixture();
    let stop_key = "stop:before-report";
    let result = dispatch_key(&home, KEY, |root, packet, op| {
        if matches!(op, HostOperation::Adopt(..)) {
            let (code, error) = stop(&home, packet, stop_key);
            assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
            assert_eq!(samples(&reopen(&home), &t, 1)["checksWithoutSettlement"], 1);
        }
        host(root, packet, op)
    });
    assert_code(result.unwrap_err(), ErrorCode::CancelPending);
    let packet = required_packet(&home.conn, KEY).unwrap();
    let (code, reply) = stop_answer(&home, &packet, stop_key);
    assert_eq!(code, 200, "{reply:?}");
    assert_eq!(reply["status"], "cancelled");
    let result = samples(&reopen(&home), &t, 1);
    assert_eq!(result["checksSpent"], 1);
    assert_eq!(result["checksWithoutSettlement"], 1);
    assert_eq!(result["samples"][0]["status"], "unsettled");
    assert!(result["samples"][0].get("receiptId").is_none());
    assert_eq!(entered(home.path()), [false, false]);
    home.conn
        .execute_batch("DROP TABLE automation_psyche_stops_v1")
        .unwrap();
    denied(&reopen(&home), &select(&t, 1));
}

#[test]
fn settled_history_requires_the_original_occurrence_to_agree() {
    let (home, _project, t) = fixture();
    let pair = dispatch_key(&home, KEY, host).unwrap();
    settle_key(&home, KEY, &pair["result"]);
    assert_eq!(
        samples(&home.conn, &t, 1)["samples"][0]["status"],
        "settled"
    );
    home.conn
        .execute_batch("UPDATE automation_occurrences SET state='failed'")
        .unwrap();
    denied(&reopen(&home), &select(&t, 1));
}
