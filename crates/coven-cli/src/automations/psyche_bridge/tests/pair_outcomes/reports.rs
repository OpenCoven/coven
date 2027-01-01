//! Owner-side report checks use the existing pair, signed registration and finite charges.
use super::*;
use crate::automations::contract::canonical_json::canonicalize;

const PROFILE: &str = "coven.psyche.disposable-report.v1";
const POLICY: &str = "disposable-report.v1";
const EXPECTED: &str = r#"{"ready":true}"#;

fn definition(project: &Path) -> Value {
    let mut def = digest_definition(project, "ACTIVE");
    let authority = &mut def["authority"];
    authority["psycheRequest"] = pair_request(OUTCOME, Some(&sha(EXPECTED)));
    authority["psycheRequest"]["text"] = json!(EXPECTED);
    authority["psycheFiniteOutcome"] = json!(format!("{FINITE_REFERENCE}{}", "d".repeat(64)));
    authority["psycheInputProjection"] = json!(POLICY);
    def
}

fn sample(revision: u64, ready: bool) -> Value {
    json!({"dependencies":sha("revision vector"),"outcome":{"ready":ready},"revision":revision})
}

fn write(project: &Path, value: &Value) {
    std::fs::write(project.join(INPUT), canonicalize(value).unwrap()).unwrap();
}

#[test]
fn literal_pair_still_rejects_a_different_source_before_entry() {
    let (home, project) = setup(outcome_request());
    write(project.path(), &sample(1, false));
    let err = run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap_err();
    assert_code(err, ErrorCode::ValidationFailed);
    assert!(packet(&home.conn, KEY).unwrap().is_none());
    assert!(!home.path().join("observed").exists());
}

#[test]
fn report_policy_requires_the_fixed_expectation_registration_and_read_scope() {
    let project = tempfile::tempdir().unwrap();
    let def = definition(project.path());
    let valid = |value: &Value| {
        serde_json::from_value::<RoutineDefinition>(value.clone())
            .is_ok_and(|d| validate_definition(&d).is_ok())
    };
    assert!(valid(&def));
    for (pointer, replacement) in [
        ("/authority/psycheInputProjection", Value::Null),
        ("/authority/psycheInputProjection", json!("any-file")),
        (
            "/authority/psycheInputProjection",
            json!({"profile":POLICY}),
        ),
        ("/authority/psycheFiniteOutcome", json!(sha("literal"))),
        ("/authority/psycheRequest", pair_request(ORIGINAL, None)),
        (
            "/authority/psycheRequest/expectedDigest",
            json!(sha("other")),
        ),
        ("/authority/scopes/0/recursive", json!(true)),
        ("/authority/scopes/0/path", json!("report.json")),
        ("/authority/proposalSafe", json!(true)),
    ] {
        let mut invalid = def.clone();
        *invalid.pointer_mut(pointer).unwrap() = replacement;
        assert!(!valid(&invalid), "accepted changed {pointer}");
    }
    let mut missing = def.clone();
    missing["authority"]
        .as_object_mut()
        .unwrap()
        .remove("psycheFiniteOutcome");
    assert!(!valid(&missing));
    for text in [
        "{}",
        "[]",
        "plain",
        "{ }",
        "{\"a\":1,\"a\":2}",
        "{\"a\":0.5}",
        "{\"a\":1}\n",
    ] {
        let mut invalid = def.clone();
        invalid["authority"]["psycheRequest"]["text"] = json!(text);
        invalid["authority"]["psycheRequest"]["expectedDigest"] = json!(sha(text));
        assert!(!valid(&invalid), "accepted invalid expectation");
    }
}

// Prepare a disposable owner registration through the same signed Threads decision
// as the normal fixture. The local test reader never issues check authority.
fn fixture() -> (Home, tempfile::TempDir, finite::Terms) {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    home.register("register:report:1");
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().canonicalize().unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    write(&dir, &sample(1, true));
    submit_definition(&home, definition(&dir));
    let (def, hash) = definition_at_revision(&home.conn, "digest", 1).unwrap();
    let authority = def.authority.unwrap();
    let grant = crate::automations::owner_grants::activation_grant(&home.conn, "digest", 1)
        .unwrap()
        .unwrap();
    let ledger = home.head();
    let reference = authority.psyche_finite_outcome.clone().unwrap();
    let subject = digest(&json!(["psyche.finite-subject.v1", {
        "dispatch":{
            "principal":grant.principal_id, "proof":format!("owner-grant:{}",grant.request_digest),
            "audience":"psyche.automation.v1", "automation":"digest","revision":1,
            "definition":format!("sha256:{hash}"), "root":ledger.root.root_id,
            "identity":ledger.head.revision_id, "declaration":format!("sha256:{}",ledger.head.declaration_digest),
            "policy":"familiar-freshness:v1","ceiling":300
        },
        "generation":ledger.root.generation,"bundle":format!("sha256:{}",ledger.head.bundle_digest),
        "restrictions":digest(&json!(authority)).unwrap()
    }])).unwrap();
    let now = UtcTime::now().timestamp_millis();
    let t = finite::Terms {
        registration: Some(finite::Registration {
            reference,
            automation_revision: 1,
            subject: subject.clone(),
        }),
        pin: digest(&json!(["report agreement", subject])).unwrap(),
        root: "disposable".into(),
        revision: 1,
        previous: None,
        automation: "digest".into(),
        definition: hash,
        principal: grant.principal_id,
        familiar_revision: ledger.head.revision_id,
        declaration: ledger.head.declaration_digest,
        checker: digest(&enrollment()).unwrap(),
        start_ms: now - 1000,
        expiry_ms: now + 300_000,
        freshness_seconds: 120,
        checks: 4,
        repairs: 0,
    };
    assert!(dispatch_key(&home, KEY, host).is_err());
    assert!(packet(&home.conn, KEY).unwrap().is_none());
    finite::acceptance::exercise(&home.conn, home.path(), &t).unwrap();
    (home, project, t)
}

fn dispatch_key(
    home: &Home,
    key: &str,
    exchange: impl FnMut(&Path, &Value, HostOperation<'_>) -> Result<Value>,
) -> Result<Value> {
    run(
        command(json!({
            "action":"coven.automations.psyche.dispatch.v1","profile":OUTCOME,
            "automationId":"digest","expectedRevision":1,"adoptionKey":key
        })),
        &home.conn,
        home.path(),
        exchange,
    )
}

fn host(home: &Path, packet: &Value, mode: HostOperation<'_>) -> Result<Value> {
    match mode {
        HostOperation::NegotiatePair(OUTCOME) => {
            return Ok(json!({"workerAdmission":WORKER_ADMISSION,"workerEnrollment":enrollment()}))
        }
        HostOperation::Adopt(conn, delivery) => {
            let permit = recovery::commit_issuance(conn, home, packet, &fresh_host_nonce())?;
            recovery::deliver_issued(conn, home, packet, &permit, delivery, || Ok(()))?;
            for index in 0..2 {
                worker::admit(
                    conn,
                    home,
                    packet,
                    delivery.lanes.as_ref().unwrap(),
                    &lane_frame(packet, index),
                    |_| {
                        std::fs::File::create_new(home.join(format!(
                            "entered-{index}-{}",
                            packet["invocation"]["attemptId"].as_str().unwrap()
                        )))?;
                        Ok(())
                    },
                )?;
            }
            std::fs::write(
                home.join(digest(packet)?),
                serde_json::to_vec(&aggregate(packet))?,
            )?;
        }
        HostOperation::Inspect | HostOperation::Lookup => {}
        _ => panic!("unexpected operation"),
    }
    let result: Value = serde_json::from_slice(&std::fs::read(home.join(digest(packet)?))?)?;
    Ok(if matches!(mode, HostOperation::Inspect) {
        json!({"result":result,"receiptId":null})
    } else {
        result
    })
}

fn settle_key(home: &Home, key: &str, result: &Value) -> Value {
    run(command(json!({"action":"coven.automations.psyche.settle.v1","profile":OUTCOME,"adoptionKey":key,"result":result})),
        &home.conn,home.path(),host).unwrap()
}

fn read(key: &str, pin: &str) -> Value {
    json!({"action":"coven.automations.psyche.report.lookup.v1","profile":PROFILE,"adoptionKey":key,"expectedFingerprint":pin})
}

fn lookup(home: &Home, key: &str, pin: &str) -> Value {
    execute(&read(key, pin), &home.conn, CommandAuthority::OwnerLocal).unwrap()
}

#[test]
fn only_an_exact_owner_lookup_can_read_a_retained_report() {
    let (home, _project, t) = fixture();
    let cmd = read(KEY, &t.pin);
    let denied =
        |request: &Value, authority| execute(request, &home.conn, authority).unwrap_err().code();
    let owner = CommandAuthority::OwnerLocal;
    assert_eq!(denied(&cmd, owner), ErrorCode::NotFound);
    let result = dispatch_key(&home, KEY, host).unwrap();
    assert_eq!(
        denied(&cmd, CommandAuthority::Unauthenticated),
        ErrorCode::AuthorityRequired
    );
    for field in ["adoptionKey", "expectedFingerprint"] {
        let mut partial = cmd.clone();
        partial.as_object_mut().unwrap().remove(field);
        assert_eq!(denied(&partial, owner), ErrorCode::ValidationFailed);
    }
    let mut extra = cmd.clone();
    extra["revision"] = json!(1);
    assert_eq!(denied(&extra, owner), ErrorCode::ValidationFailed);
    let mut wrong = cmd.clone();
    wrong["profile"] = json!(OUTCOME);
    assert_eq!(denied(&wrong, owner), ErrorCode::NotFound);
    assert_eq!(
        denied(&read(KEY, &sha("foreign")), owner),
        ErrorCode::NotFound
    );
    let reopened = lookup(&home, KEY, &t.pin);
    assert_eq!(reopened["packet"], result["packet"]);
    assert!(reopened["receipt"].is_null());
    accounting(&home, 1);
    let (literal, _literal_project) = setup(outcome_request());
    run(dispatch(OUTCOME), &literal.conn, literal.path(), pair_host).unwrap();
    assert_eq!(
        execute(&cmd, &literal.conn, owner).unwrap_err().code(),
        ErrorCode::NotFound
    );
}

fn accounting(home: &Home, expected: u32) {
    let counts:(u32,u32,u32)=home.conn.query_row(
        "SELECT COUNT(*) FILTER(WHERE kind='check'),COUNT(*) FILTER(WHERE kind='repair'),(SELECT COUNT(*) FROM automation_psyche_invocations_v1) FROM automation_psyche_finite_v1",[],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(counts, (expected, 0, expected));
}

#[test]
fn stable_agreement_observes_change_and_recheck_without_reopening_authority() {
    let (mut home, project, terms) = fixture();
    let mut history = vec![];
    for (index, (revision, ready)) in [(1, true), (2, false), (2, false), (3, true)]
        .into_iter()
        .enumerate()
    {
        let key = format!("dispatch:report:{index}");
        let source = sample(revision, ready);
        write(project.path(), &source);
        let result = dispatch_key(&home, &key, host).unwrap();
        assert_eq!(
            result["result"]["outcome"],
            if ready { "succeeded" } else { "failed" }
        );
        assert_eq!(result["packet"]["request"]["expectedDigest"], sha(EXPECTED));
        let initial = lookup(&home, &key, &terms.pin);
        assert!(initial["receipt"].is_null());
        let evidence = &initial["reportEvidence"];
        assert_eq!(evidence["sourceDigest"], digest(&source).unwrap());
        assert_eq!(evidence["packetDigest"], digest(&result["packet"]).unwrap());
        assert_eq!(evidence["agreementRevision"], 1);
        assert_eq!(evidence["revision"], revision);
        let receipt = settle_key(&home, &key, &result["result"]);
        let original = execute(&json!({"action":"coven.automations.psyche.lookup.v1","profile":OUTCOME,"adoptionKey":key}),&home.conn,CommandAuthority::OwnerLocal).unwrap();
        assert_eq!(
            original,
            json!({"packet":result["packet"],"receipt":receipt})
        );
        let after = lookup(&home, &key, &terms.pin);
        assert_eq!(
            after,
            json!({"packet":original["packet"],"receipt":receipt,"reportEvidence":evidence})
        );
        let tx = home.conn.unchecked_transaction().unwrap();
        assert!(finite::reserve_repair(&tx, home.path(), &terms.pin, &key).is_err());
        tx.rollback().unwrap();
        if revision == 2 {
            let mut different = sample(2, false);
            different["dependencies"] = json!(sha("different vector"));
            for bad in [sample(1, true), sample(2, true), different] {
                write(project.path(), &bad);
                assert!(dispatch_key(&home, KEY, host).is_err());
                assert!(packet(&home.conn, KEY).unwrap().is_none());
            }
        }
        accounting(&home, index as u32 + 1);
        history.push((key, result, after));
    }
    write(project.path(), &sample(4, true));
    assert!(dispatch_key(&home, KEY, host).is_err());
    std::fs::remove_file(project.path().join(INPUT)).unwrap();
    home.conn = reopen(&home);
    for (key, result, after) in &history {
        assert_eq!(dispatch_key(&home, key, host).unwrap(), *result);
        assert_eq!(settle_key(&home, key, &result["result"]), after["receipt"]);
        assert_eq!(lookup(&home, key, &terms.pin), *after);
    }
    accounting(&home, 4);
}

#[test]
fn malformed_reports_and_legacy_hosts_never_reserve_or_enter() {
    let (home, project, terms) = fixture();
    let source = sample(1, true);
    let text = String::from_utf8(canonicalize(&source).unwrap()).unwrap();
    let path = project.path().join(INPUT);
    for bad in [
        "{}".to_owned(),
        text.clone() + "\n",
        text.replace("true", "0.5"),
        text.replace("\"revision\":1", "\"revision\":0"),
        text.replace("\"revision\":1", "\"revision\":9007199254740992"),
        text.replace("\"revision\":1", "\"revision\":1,\"revision\":1"),
        text.replace("sha256:", "SHA256:"),
        text.replace("\"outcome\"", "\"data\":1,\"outcome\""),
        text.replace("{\"ready\":true}", "{}"),
        text.replace("true", &format!("\"{}\"", "x".repeat(4096))),
    ] {
        std::fs::write(&path, bad).unwrap();
        assert!(dispatch_key(&home, KEY, host).is_err());
        accounting(&home, 0);
    }
    std::fs::write(&path, [0xff, 0xf0]).unwrap();
    assert!(dispatch_key(&home, KEY, host).is_err());
    write(project.path(), &source);
    let alias = project.path().join("other");
    std::fs::rename(&path, &alias).unwrap();
    std::os::unix::fs::symlink(&alias, &path).unwrap();
    assert!(dispatch_key(&home, KEY, host).is_err());
    std::fs::remove_file(&path).unwrap();
    std::fs::hard_link(&alias, &path).unwrap();
    assert!(dispatch_key(&home, KEY, host).is_err());
    std::fs::remove_file(&alias).unwrap();
    assert!(dispatch_key(&home, KEY, pair_host).is_err());
    accounting(&home, 0);
    let mut bad = read(KEY, &terms.pin);
    bad["outcome"] = json!({"ready":true});
    assert!(execute(&bad, &home.conn, CommandAuthority::OwnerLocal).is_err());
    assert!(execute(
        &read(KEY, &terms.pin),
        &home.conn,
        CommandAuthority::Unauthenticated
    )
    .is_err());
}

#[test]
fn later_revision_with_identical_outcome_stops_every_fresh_boundary() {
    for stage in 0..4 {
        let (home, project, terms) = fixture();
        let mut advanced = false;
        let error = dispatch_key(&home, KEY, |root, p, mode| {
            let HostOperation::Adopt(conn, delivery) = mode else {
                return host(root, p, mode);
            };
            let mut advance = |index| {
                if index == stage {
                    write(project.path(), &sample(2, true));
                    advanced = true;
                }
            };
            advance(0);
            let permit = recovery::commit_issuance(conn, root, p, &fresh_host_nonce())?;
            advance(1);
            recovery::deliver_issued(conn, root, p, &permit, delivery, || Ok(()))?;
            for index in 0..2 {
                advance(index + 2);
                ask(
                    conn,
                    root,
                    p,
                    delivery.lanes.as_ref().unwrap(),
                    index,
                    &lane_frame(p, index),
                )?;
            }
            panic!("both workers admitted after report drift")
        });
        assert!(error.is_err() && advanced);
        assert_eq!(entered(home.path()), [stage == 3, false]);
        accounting(&home, 1);
        let retained = lookup(&home, KEY, &terms.pin);
        assert_eq!(retained["reportEvidence"]["revision"], 1);
        assert!(retained["receipt"].is_null());
        write(project.path(), &sample(1, true));
        assert!(dispatch_key(&home, KEY, host).is_err());
        assert_eq!(entered(home.path()), [stage == 3, false]);
        accounting(&home, 1);
    }
}

#[test]
fn original_signed_report_cannot_be_substituted_or_downgraded() {
    let (home, _project, terms) = fixture();
    let (other, _other_project, other_terms) = fixture();
    let result = dispatch_key(&home, KEY, host).unwrap();
    let receipt = settle_key(&home, KEY, &result["result"]);
    dispatch_key(&other, KEY, host).unwrap();
    let foreign = lookup(&other, KEY, &other_terms.pin);
    let original = lookup(&home, KEY, &terms.pin);
    assert_eq!(original["receipt"], receipt);
    assert_ne!(terms.pin, other_terms.pin);
    assert!(execute(
        &read(KEY, &other_terms.pin),
        &home.conn,
        CommandAuthority::OwnerLocal
    )
    .is_err());
    let check = || {
        assert!(execute(
            &read(KEY, &terms.pin),
            &home.conn,
            CommandAuthority::OwnerLocal
        )
        .is_err());
        assert!(packet(&home.conn, KEY).is_err());
        assert!(dispatch_key(&home, KEY, host).is_err());
    };
    let mut altered = original["reportEvidence"].clone();
    altered["revision"] = json!(2);
    let mut signature = original["reportEvidence"].clone();
    signature["authentication"]["signature"] = json!("0".repeat(128));
    for fake in [
        foreign["reportEvidence"].clone(),
        altered,
        signature,
        Value::Null,
    ] {
        replace_charge(&home, KEY, &fake);
        check();
    }
    replace_charge(&home, KEY, &original["reportEvidence"]);
    assert_eq!(lookup(&home, KEY, &terms.pin), original);
}

#[test]
fn report_preserves_history_without_new_grants_after_revocation() {
    let (mut home, project, terms) = fixture();
    let result = dispatch_key(&home, KEY, host).unwrap();
    let tx = home.conn.unchecked_transaction().unwrap();
    finite::revoke(&tx, &terms.pin).unwrap();
    tx.commit().unwrap();
    home.conn = reopen(&home);
    write(project.path(), &sample(2, false));
    let receipt = settle_key(&home, KEY, &result["result"]);
    assert_eq!(lookup(&home, KEY, &terms.pin)["receipt"], receipt);
    assert!(dispatch_key(&home, "dispatch:future:2", host).is_err());
    assert_eq!(dispatch_key(&home, KEY, host).unwrap(), result);
    accounting(&home, 1);
}

#[test]
fn missing_charge_cannot_reset_revision_or_budget() {
    let (home, project, terms) = fixture();
    write(project.path(), &sample(4, false));
    let result = dispatch_key(&home, KEY, host).unwrap();
    settle_key(&home, KEY, &result["result"]);
    let tx = home.conn.unchecked_transaction().unwrap();
    let trigger: String = tx
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='retain_finite'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    tx.execute_batch("DROP TRIGGER retain_finite").unwrap();
    assert_eq!(
        tx.execute(
            "DELETE FROM automation_psyche_finite_v1 WHERE operation=?1 AND kind='check'",
            [KEY]
        )
        .unwrap(),
        1
    );
    tx.execute_batch(&trigger).unwrap();
    tx.commit().unwrap();
    assert!(schema::has(&home.conn, schema::Adjunct::Finite).unwrap());
    assert!(execute(
        &read(KEY, &terms.pin),
        &home.conn,
        CommandAuthority::OwnerLocal
    )
    .is_err());
    for revision in [1, 5] {
        write(project.path(), &sample(revision, true));
        assert!(dispatch_key(&home, "dispatch:restored:1", host).is_err());
        assert!(packet(&home.conn, "dispatch:restored:1").unwrap().is_none());
    }
}

#[test]
fn report_has_one_private_project_and_exact_canonical_byte_ceiling() {
    use std::os::unix::fs::PermissionsExt;
    let (home, project, terms) = fixture();
    std::fs::set_permissions(project.path(), std::fs::Permissions::from_mode(0o750)).unwrap();
    assert!(dispatch_key(&home, KEY, host).is_err());
    accounting(&home, 0);
    std::fs::set_permissions(project.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut value = sample(1, true);
    value["outcome"] = json!({"name":"é"});
    let pad = 4096 - canonicalize(&value).unwrap().len();
    value["outcome"]["name"] = json!(format!("é{}", "x".repeat(pad)));
    let bytes = canonicalize(&value).unwrap();
    assert_eq!(bytes.len(), 4096);
    let mut too_large = value.clone();
    too_large["outcome"]["name"] = json!(format!("é{}", "x".repeat(pad + 1)));
    write(project.path(), &too_large);
    assert!(dispatch_key(&home, KEY, host).is_err());
    accounting(&home, 0);
    write(project.path(), &value);
    let result = dispatch_key(&home, KEY, host).unwrap();
    assert_eq!(result["result"]["outcome"], "failed");
    assert_eq!(
        lookup(&home, KEY, &terms.pin)["reportEvidence"]["sourceDigest"],
        digest(&value).unwrap()
    );
    accounting(&home, 1);
}

fn replace_charge(home: &Home, key: &str, body: &Value) {
    let tx = home.conn.unchecked_transaction().unwrap();
    let trigger: String = tx
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='immutable_finite'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    tx.execute_batch("DROP TRIGGER immutable_finite").unwrap();
    assert_eq!(
        tx.execute(
            "UPDATE automation_psyche_finite_v1 SET body=?1 WHERE operation=?2 AND kind='check'",
            params![body.to_string(), key],
        )
        .unwrap(),
        1
    );
    tx.execute_batch(&trigger).unwrap();
    tx.commit().unwrap();
    assert!(schema::has(&home.conn, schema::Adjunct::Finite).unwrap());
}

#[test]
fn untrusted_revision_cannot_hide_a_later_charge_during_restore() {
    let (home, project, terms) = fixture();
    for (key, revision) in [("dispatch:older:2", 2), ("dispatch:newer:7", 7)] {
        write(project.path(), &sample(revision, true));
        let result = dispatch_key(&home, key, host).unwrap();
        settle_key(&home, key, &result["result"]);
    }
    let key = "dispatch:newer:7";
    let mut damaged = lookup(&home, key, &terms.pin)["reportEvidence"].clone();
    damaged["revision"] = json!(1);
    replace_charge(&home, key, &damaged);
    assert!(packet(&home.conn, key).is_err());
    write(project.path(), &sample(3, true));
    assert!(dispatch_key(&home, KEY, host).is_err());
    accounting(&home, 2);
    assert!(packet(&home.conn, KEY).unwrap().is_none());
    assert!(lookup(&home, "dispatch:older:2", &terms.pin)["receipt"].is_object());
}

#[test]
fn delayed_entry_rechecks_the_highest_signed_revision_after_file_rollback() {
    let (home, project, terms) = fixture();
    let older = dispatch_key(&home, KEY, host).unwrap();
    let first = settle_key(&home, KEY, &older["result"]);
    write(project.path(), &sample(2, true));
    let newer = dispatch_key(&home, "dispatch:newer:2", host).unwrap();
    // Exercise the same finite gate called by both host and lane issuance,
    // independently of the separate run-state and overlap checks.
    let tx = home.conn.unchecked_transaction().unwrap();
    finite::entry(&tx, &newer["packet"]).unwrap();
    write(project.path(), &sample(1, true));
    assert!(finite::entry(&tx, &older["packet"]).is_err());
    tx.rollback().unwrap();
    assert_eq!(lookup(&home, KEY, &terms.pin)["receipt"], first);
    assert_eq!(dispatch_key(&home, KEY, host).unwrap(), older);
    accounting(&home, 2);
}

#[test]
fn canonical_outcomes_have_sixteen_levels_including_root_and_leaves() {
    let mut value = json!(false);
    for edges in 1..=16 {
        value = json!({"nested":value});
        let mut source = sample(1, true);
        source["outcome"] = value.clone();
        let bytes = String::from_utf8(canonicalize(&source).unwrap()).unwrap();
        assert_eq!(Report::parse(&bytes).is_ok(), edges <= 15, "{edges} edges");
    }
}

#[test]
fn checked_project_metadata_must_match_the_bound_directory() {
    use std::os::unix::fs::PermissionsExt;
    let (home, project, _terms) = fixture();
    let dir = project.path().canonicalize().unwrap();
    let (def, _) = definition_at_revision(&home.conn, "digest", 1).unwrap();
    let checked = report::project(home.path(), &def).unwrap();
    let read = |metadata: &std::fs::Metadata| {
        read_checked_operation_input(
            home.path(),
            &dir,
            &def.authority.as_ref().unwrap().scopes,
            INPUT,
            Some(metadata),
        )
    };
    let value = std::fs::read_to_string(dir.join(INPUT)).unwrap();
    assert_eq!(read(&checked).unwrap(), value);
    let refuses = |metadata: &std::fs::Metadata| {
        let rejection = read(metadata).unwrap_err();
        assert!(matches!(
            rejection.downcast_ref::<Refused>(),
            Some(Refused(
                ErrorCode::AuthorityRequired,
                "Disposable project changed before read."
            ))
        ));
    };
    let other = tempfile::tempdir().unwrap();
    std::fs::set_permissions(other.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    refuses(&other.path().symlink_metadata().unwrap());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
    refuses(&checked);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(read(&checked).unwrap(), value);
    accounting(&home, 0);
}
