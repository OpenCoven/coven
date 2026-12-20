//! Recover only authenticated finite agreement observations for an exact selection.
use super::*;

fn request(revision: u64) -> Value {
    json!({"action":"coven.automations.psyche.finite.inspect.v1",
        "automationId":"digest","expectedRevision":revision})
}

fn read(conn: &Connection, revision: u64) -> Value {
    execute(&request(revision), conn, CommandAuthority::OwnerLocal).unwrap()
}

#[test]
fn exact_selection_reopens_without_a_ticket_and_never_authorizes_or_writes() {
    let (home, _project, terms, ticket) = accepted_registration();
    let conn = reopen(&home);
    let before = conn.total_changes();
    conn.execute_batch("PRAGMA query_only=ON").unwrap();
    let view = read(&conn, 1);
    assert_eq!(view["automationId"], "digest");
    assert_eq!(view["definitionRevision"], 1);
    assert_eq!(view["acceptedDefinitionRevision"], 1);
    assert_eq!(view["revision"], terms.revision);
    assert_eq!(view["fingerprint"], terms.pin);
    assert_eq!(view["previous"], Value::Null);
    assert_eq!(view["status"], "registered");
    assert_eq!(view["checks"], json!({"limit":1,"spent":0,"remaining":1}));
    assert_eq!(view["checksWithoutSettlement"], 0);
    assert_eq!(view["repairs"], view["checks"]);
    assert_eq!(view["freshnessSeconds"], terms.freshness_seconds);
    assert_eq!(view["response"], "Propose");
    assert_eq!(view["checker"], terms.checker);
    for field in ["criteria", "triggers", "scope"] {
        assert_eq!(view[field], digest(&json!(field)).unwrap());
    }
    for (field, ms) in [("startsAt", terms.start_ms), ("expiresAt", terms.expiry_ms)] {
        assert_eq!(
            view[field],
            UtcTime::from_timestamp_millis(ms).unwrap().millis_z()
        );
    }
    assert!(view["at"].is_string() && view["observedAt"].is_string());
    assert_eq!(view.as_object().unwrap().len(), 20);
    let rendered = view.to_string();
    for hidden in [
        &terms.principal,
        &terms.declaration,
        ticket["operation"].as_str().unwrap(),
        ticket["actionDigest"].as_str().unwrap(),
        &terms.registration.as_ref().unwrap().reference,
    ] {
        assert!(!rendered.contains(hidden));
    }
    assert!(execute(&request(1), &conn, CommandAuthority::Unauthenticated).is_err());
    let call = |payload: Value| execute(&payload, &conn, CommandAuthority::OwnerLocal);
    for (key, value) in [
        ("automationId", json!("unrelated")),
        ("expectedRevision", json!(0)),
        ("expectedRevision", json!(2)),
        ("expectedRevision", json!("1")),
        ("ticket", ticket),
        ("confirmRevocation", json!(true)),
        ("expectedFingerprint", json!(terms.pin)),
    ] {
        let mut changed = request(1);
        changed[key] = value;
        assert!(call(changed).is_err());
    }
    assert!(packet(&conn, KEY).unwrap().is_none());
    assert_eq!(conn.total_changes(), before);
}

#[test]
fn charged_checks_reopen_after_pause_and_revocation_without_rebinding() {
    let (home, _project, terms, ticket) = accepted_registration();
    run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
    let charged = read(&reopen(&home), 1);
    assert_eq!(charged["status"], "check_budget_exhausted");
    assert_eq!(charged["checksWithoutSettlement"], 1);
    assert_eq!(
        charged["checks"],
        json!({"limit":1,"spent":1,"remaining":0})
    );
    let (_, pause) = route_action_with_authority(
        json!({"action":"coven.automations.definition.pause.v1","id":"digest","expectedRevision":1,"adoptionKey":"pause:inspection"}),
        &home.conn,
        &NoopSessionRuntime,
        CommandAuthority::OwnerLocal,
    );
    assert!(pause.accepted);
    let conn = reopen(&home);
    assert!(execute(&request(1), &conn, CommandAuthority::OwnerLocal).is_err());
    let paused = read(&conn, 2);
    assert_eq!(paused["status"], "paused");
    assert_eq!(paused["definitionRevision"], 2);
    assert_eq!(paused["acceptedDefinitionRevision"], 1);
    assert_eq!(paused["revision"], 1);
    assert_eq!(paused["fingerprint"], terms.pin);
    let revoke = json!({"action":"coven.automations.psyche.finite.revoke.v1","ticket":ticket,
        "expectedPrincipalId":terms.principal,"expectedFingerprint":terms.pin,"confirmRevocation":true});
    execute(&revoke, &conn, CommandAuthority::OwnerLocal).unwrap();
    let stopped = read(&reopen(&home), 2);
    assert_eq!(stopped["status"], "revoked");
    assert_eq!(stopped["checks"], charged["checks"]);
    assert_eq!(stopped["checksWithoutSettlement"], 1);
}

#[test]
fn inconsistent_or_missing_owner_evidence_is_never_projected() {
    for damage in [
        "DROP TRIGGER automation_threads_store_events_retained",
        "DROP TRIGGER automation_threads_decisions_immutable;
         CREATE TRIGGER automation_threads_decisions_immutable BEFORE UPDATE ON automation_threads_decisions BEGIN SELECT 1; END",
        "DROP TRIGGER immutable_finite_acceptance",
        "DROP TRIGGER immutable_finite",
    ] {
        let (home, _project, _, ticket) = accepted_registration();
        let conn = &home.conn;
        let lookup = json!({"action":"coven.automations.psyche.finite.lookup.v1","operation":ticket["operation"]});
        assert_eq!(read(conn, 1)["status"], "registered");
        conn.execute_batch(damage).unwrap();
        let version: i64 = conn.query_row("PRAGMA schema_version",[],|r|r.get(0)).unwrap();
        assert!(execute(&request(1), conn, CommandAuthority::OwnerLocal).is_err(),"{damage}");
        assert!(execute(&lookup, conn, CommandAuthority::OwnerLocal).is_err(),"{damage}");
        assert_eq!(conn.query_row("PRAGMA schema_version",[],|r|r.get::<_,i64>(0)).unwrap(),version);
    }
}

#[test]
fn revision_is_optional_but_never_silently_replaced() {
    let (home, _project, terms, _) = accepted_registration();
    let mut selected = request(1);
    selected["agreementRevision"] = json!(1);
    let result = execute(&selected, &home.conn, CommandAuthority::OwnerLocal).unwrap();
    assert_eq!(result["revision"], 1);
    assert_eq!(result["fingerprint"], terms.pin);
    for invalid in [
        Value::Null,
        json!("1"),
        json!(0),
        json!(-1),
        json!(1.1),
        json!(2),
        json!(33),
    ] {
        selected["agreementRevision"] = invalid;
        assert!(execute(&selected, &home.conn, CommandAuthority::OwnerLocal).is_err());
    }
}

#[test]
fn terminal_columns_and_the_selected_definition_must_match_retention() {
    for change in [
        "decision=decision||'0'",
        "action=action||'0'",
        "pin=pin||'0'",
    ] {
        let (home, _project, _, _) = accepted_registration();
        let conn = &home.conn;
        let guard: String = conn
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name='immutable_finite_acceptance'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF; DROP TRIGGER immutable_finite_acceptance")
            .unwrap();
        assert_eq!(conn.execute(
            &format!("UPDATE automation_psyche_acceptance_v1 SET {change} WHERE phase='terminal' AND json_extract(body,'$.status')='registered'"),
            [],
        ).unwrap(),1);
        conn.execute_batch(&guard).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        assert!(
            execute(&request(1), conn, CommandAuthority::OwnerLocal).is_err(),
            "{change}"
        );
    }
    for damage in [
        "UPDATE automation_definitions SET lifecycle_state='paused' WHERE id='digest'",
        "UPDATE automation_definitions SET status='DISABLED' WHERE id='digest'",
        "UPDATE automation_definitions SET name='other label' WHERE id='digest'",
        "UPDATE automation_definitions SET definition_digest=NULL WHERE id='digest'",
        "UPDATE automation_definitions SET tombstoned_at='2026-01-01T00:00:00Z' WHERE id='digest'",
        "UPDATE automation_owner_principal SET principal_id='foreign' WHERE singleton=1",
        "DELETE FROM automation_owner_principal",
    ] {
        let (home, _project, _, _) = accepted_registration();
        let isolated = reopen(&home);
        isolated.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        isolated.execute_batch(damage).unwrap();
        let before = isolated.total_changes();
        assert!(
            execute(&request(1), &isolated, CommandAuthority::OwnerLocal).is_err(),
            "{damage}"
        );
        assert_eq!(isolated.total_changes(), before);
        drop(isolated);
    }
}

#[test]
fn predecessor_uses_its_own_accepted_prefix_and_budgets_after_restart() {
    let (home, project, mut terms, _) = accepted_registration();
    let first = terms.pin.clone();
    run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
    let reference = format!("registration:v1:{}", "c".repeat(64));
    let mut def = digest_definition(project.path(), "ACTIVE");
    def["authority"]["psycheRequest"] = pair_request(OUTCOME, Some(&sha("revised")));
    def["authority"]["psycheFiniteOutcome"] = json!(reference);
    let (_, revised) = route_action_with_authority(
        json!({"action":"coven.automations.definition.revise.v1","expectedRevision":1,
            "adoptionKey":"revise:inspection:2","definition":def}),
        &home.conn,
        &NoopSessionRuntime,
        CommandAuthority::OwnerLocal,
    );
    assert!(revised.accepted);
    assert!(execute(&request(2), &home.conn, CommandAuthority::OwnerLocal).is_err());
    let subject = finite::subject::observe(&home.conn, "digest", 2, &reference, || {
        Ok(subject_capabilities())
    })
    .unwrap();
    terms.pin = digest(&json!(["successor", subject["familiar"], first])).unwrap();
    terms.previous = Some(first.clone());
    terms.revision = 2;
    terms.checks = 4;
    terms.definition = definition_at_revision(&home.conn, "digest", 2).unwrap().1;
    terms.registration = Some(finite::Registration {
        reference,
        automation_revision: 2,
        subject: subject["familiar"].as_str().unwrap().to_owned(),
    });
    finite::acceptance::exercise(&home.conn, home.path(), &terms).unwrap();
    let conn = reopen(&home);
    conn.pragma_update(None, "query_only", true).unwrap();
    let current = read(&conn, 2);
    assert_eq!(current["status"], "registered");
    assert_eq!(current["revision"], 2);
    assert_eq!(current["acceptedDefinitionRevision"], 2);
    assert_eq!(current["previous"], first);
    assert_eq!(
        current["checks"],
        json!({"limit":4,"spent":0,"remaining":4})
    );
    let mut selected = request(2);
    selected["agreementRevision"] = json!(1);
    let prior = execute(&selected, &conn, CommandAuthority::OwnerLocal).unwrap();
    assert_eq!(prior["status"], "superseded");
    assert_eq!(prior["revision"], 1);
    assert_eq!(prior["acceptedDefinitionRevision"], 1);
    assert_eq!(prior["definitionRevision"], 2);
    assert_eq!(prior["fingerprint"], first);
    assert_eq!(prior["previous"], Value::Null);
    assert_eq!(prior["checksWithoutSettlement"], 1);
    assert_eq!(prior["checks"], json!({"limit":1,"spent":1,"remaining":0}));
    assert!(execute(&request(1), &conn, CommandAuthority::OwnerLocal).is_err());
    assert_eq!(conn.total_changes(), 0);
}
