use super::*;
use crate::{
    api::NoopSessionRuntime, control_plane::route_action_with_authority,
    familiar_ledger::tests::Home,
};

fn command(value: Value) -> Command {
    serde_json::from_value(value).unwrap()
}
fn request(key: &str) -> Command {
    command(
        json!({"action":"coven.automations.psyche.dispatch.v1","profile":PROFILE,"automationId":"digest","expectedRevision":1,"adoptionKey":key}),
    )
}
#[cfg(unix)]
fn settle_command(key: &str, result: &Value) -> Command {
    command(
        json!({"action":"coven.automations.psyche.settle.v1","profile":PROFILE,"adoptionKey":key,"result":result}),
    )
}
fn fresh_host_nonce() -> String {
    use ring::rand::{SecureRandom, SystemRandom};

    let mut bytes = [0_u8; 32];
    SystemRandom::new().fill(&mut bytes).unwrap();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn host(home: &Path, p: &Value, mode: HostOperation) -> Result<Value> {
    let file = home.join("observed");
    if matches!(mode, HostOperation::Negotiate) {
        return Ok(Value::Null);
    }
    if let HostOperation::Adopt(conn, delivery_started) = mode {
        let permit = recovery::commit_issuance(conn, home, p, &fresh_host_nonce())?;
        recovery::deliver_issued(conn, home, p, &permit, delivery_started, || {
            let _entry = std::fs::File::create_new(&file)?;
            std::fs::write(
                &file,
                serde_json::to_vec(&json!({
                    "profile":"psyche.automation.result.v1","attemptId":p["invocation"]["attemptId"],"invocationKey":p["invocation"]["invocationKey"],
                    "producerInstance":p["invocation"]["producerInstance"],"requestDigest":p["invocation"]["requestDigest"],"executionId":"psyche-execution:01K6METTTA1HY0JWWPMAT8BPF8",
                    "outputDigest":format!("sha256:{}",super::super::contract::canonical_json::sha256_hex(p["request"]["text"].as_str().unwrap().as_bytes()))
                }))?,
            )?;
            Ok(())
        })?;
    }
    let result: Value = serde_json::from_slice(&std::fs::read(file)?)?;
    if matches!(mode, HostOperation::Inspect) {
        let receipt = std::fs::read_to_string(home.join("verified-receipt")).ok();
        return Ok(json!({"result":result, "receiptId":receipt}));
    }
    Ok(result)
}
fn digest_definition(project: &Path, status: &str) -> Value {
    json!({"schemaVersion":1,"id":"digest","name":"digest","status":status,"rrule":"FREQ=DAILY;BYHOUR=9","timezone":"utc","misfire":"latest","overlap":"forbid","timeoutMinutes":5,"runtime":"psyche","familiarId":"sage","cwd":project,"prompt":"Hash the bounded public input.","authority":{"actionType":"analysis.read","riskClass":"R0","capabilities":["analysis.read"],"scopes":[{"kind":"filesystem","root":"project","path":INPUT,"access":"read","recursive":false}],"proposalSafe":false,"psycheRequest":{"operation":"sha256","text":"public"}}})
}

fn create(home: &Home, project: &Path, status: &str) {
    submit_definition(home, digest_definition(project, status));
}

fn create_request(
    home: &Home,
    project: &Path,
    status: &str,
    path: &str,
    operation: &str,
    text: &str,
) {
    let mut definition = digest_definition(project, status);
    definition["authority"]["scopes"][0]["path"] = json!(path);
    definition["authority"]["psycheRequest"] = json!({"operation": operation, "text": text});
    submit_definition(home, definition);
}

fn submit_definition(home: &Home, def: Value) {
    let (_, r) = route_action_with_authority(
        json!({"action":"coven.automations.definition.create.v1","definition":def,"adoptionKey":"setup:digest:1"}),
        &home.conn,
        &NoopSessionRuntime,
        CommandAuthority::OwnerLocal,
    );
    assert!(r.accepted, "{:?}", r.reason);
}

#[test]
fn registers_the_opt_in_pair_without_entering_the_legacy_dispatch_path() {
    let home = Home::new();
    home.register("register:pair:1");
    let project = tempfile::tempdir().unwrap();
    let mut def = digest_definition(project.path(), "ACTIVE");
    def["authority"]["psycheRequest"] = json!({
        "profile": "coven.psyche.two-lane-digest.v1",
        "operation": "sha256-then-verify",
        "text": "public",
    });
    let create = json!({
        "action": "coven.automations.definition.create.v1",
        "definition": def,
        "adoptionKey": "setup:pair:1",
    });
    for (index, invalid) in [
        json!({"profile":"coven.psyche.two-lane-digest.v2","operation":"sha256-then-verify","text":"public"}),
        json!({"profile":"coven.psyche.two-lane-digest.v1","operation":"sha256","text":"public"}),
        json!({"operation":"sha256-then-verify","text":"public"}),
        json!({"profile":"coven.psyche.two-lane-digest.v1","operation":"sha256-then-verify","text":"public","capabilities":["analysis.read"]}),
        json!({"profile":"coven.psyche.two-lane-digest.v1","operation":"sha256-then-verify","text":"é".repeat(2049)}),
    ].into_iter().enumerate() {
        let mut invalid_create = create.clone();
        invalid_create["adoptionKey"] = json!(format!("setup:rejected-pair:{index}"));
        invalid_create["definition"]["authority"]["psycheRequest"] = invalid;
        let (_, result) = route_action_with_authority(
            invalid_create,
            &home.conn,
            &NoopSessionRuntime,
            CommandAuthority::OwnerLocal,
        );
        assert!(!result.accepted, "invalid pair variant {index} was stored");
    }
    for _ in 0..2 {
        let (_, result) = route_action_with_authority(
            create.clone(),
            &home.conn,
            &NoopSessionRuntime,
            CommandAuthority::OwnerLocal,
        );
        assert!(result.accepted, "{:?}", result.reason);
    }
    let saved: String = home
        .conn
        .query_row(
            "SELECT definition_json FROM automation_definitions WHERE id='digest'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(
        saved["authority"]["psycheRequest"],
        def["authority"]["psycheRequest"]
    );

    let outcome = run(
        request("dispatch:pair:1"),
        &home.conn,
        home.path(),
        |_, _, _| {
            panic!("the digest-v1 route must refuse a pair before contacting a host");
        },
    );
    let error = outcome.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Refused>(),
        Some(Refused(ErrorCode::CapabilityUnsupported, _))
    ));
    for table in [
        "automation_occurrences",
        "automation_runs",
        "automation_attempts",
    ] {
        let count: i64 = home
            .conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
    assert!(!schema::installed(&home.conn).unwrap());
}

#[cfg(unix)]
#[test]
fn authorized_host_result_and_receipt_survive_redelivery() {
    let home = Home::new();
    home.register("register:digest:1");
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join(INPUT), "public").unwrap();
    create(&home, project.path(), "ACTIVE");
    let key = "dispatch:digest:1";
    let run_command = |cmd| run(cmd, &home.conn, home.path(), host);
    assert!(!schema::installed(&home.conn).unwrap());
    let initial = run_command(request(key)).unwrap();
    assert!(schema::installed(&home.conn).unwrap());
    assert_eq!(run_command(request(key)).unwrap(), initial);
    let mut wrong = initial["result"].clone();
    wrong["executionId"] = json!("psyche-execution:01K6METTTA1HY0JWWPMAT8BPF0");
    assert!(run_command(settle_command(key, &wrong)).is_err());
    let result = &initial["result"];
    let receipt = run_command(settle_command(key, result)).unwrap();
    std::fs::remove_file(home.path().join("observed")).unwrap();
    assert_eq!(run_command(settle_command(key, result)).unwrap(), receipt);
    assert_eq!(
        receipt["baseReceipt"]["resultDigest"]["value"],
        digest(result).unwrap()[7..]
    );
    assert_eq!(
        receipt["receiptEvidence"]["baseReceiptDigest"]["value"],
        receipt["baseReceipt"]["integrity"]["value"]
    );
}
#[test]
fn unavailable_authority_and_changed_file_do_not_publish_a_packet() {
    for status in ["PAUSED", "ACTIVE"] {
        let home = Home::new();
        home.register("register:digest:1");
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(INPUT), "changed").unwrap();
        create(&home, project.path(), status);
        let key = "dispatch:digest:1";
        assert!(run(request(key), &home.conn, home.path(), host).is_err());
        assert!(packet(&home.conn, key).unwrap().is_none());
        assert!(!schema::installed(&home.conn).unwrap());
        assert!(!home.path().join("observed").exists());
    }
}
#[test]
fn consumer_and_producer_agree_on_first_signed_vector() {
    let vector: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/psyche-bridge/paired.json"
    ))
    .unwrap();
    let receipt = &vector["receipt"];
    let packet = &receipt["packet"];
    validate_result(packet, &receipt["result"]).unwrap();
    let inv = &packet["invocation"];
    assert_eq!(inv["requestDigest"], digest(&packet["request"]).unwrap());
    assert_eq!(
        packet["executionBinding"]["runtime"]["descriptorDigest"]["value"],
        Operation::Sha256.descriptor_digest()
    );
    // The same owner-provisioned public key must verify all three independent domains.
    use crate::automations::contract::canonical_json::{canonicalize, sha256_hex};
    use crate::automations::ed25519_trust::{TrustedKey, TrustedKeys};
    let pin = &vector["pin"];
    let key = TrustedKey::from_spki_der_hex(
        pin["keyId"].as_str().unwrap(),
        pin["proofRef"].as_str().unwrap(),
        pin["publicKeyDerHex"].as_str().unwrap(),
        pin["validFrom"].as_str().unwrap().parse().unwrap(),
        None,
    )
    .unwrap()
    .for_producer("coven-daemon", "local-authority");
    let mut keys = TrustedKeys::default();
    keys.insert(key).unwrap();
    for (body, domain) in [
        (inv, b"opencoven:coven-psyche-invocation:v1".as_slice()),
        (&packet["executionBinding"], BINDING_DOMAIN),
        (&receipt["receiptEvidence"], RECEIPT_DOMAIN),
    ] {
        let mut unsigned = body.clone();
        unsigned.as_object_mut().unwrap().remove("integrity");
        unsigned.as_object_mut().unwrap().remove("authentication");
        let mut preimage = domain.to_vec();
        preimage.push(0);
        preimage.extend_from_slice(&canonicalize(&unsigned).unwrap());
        let signed = sha256_hex(&preimage);
        let auth = &body["authentication"];
        assert_eq!(body["integrity"]["value"], signed);
        assert_eq!(auth["signedDigest"], signed);
        keys.authenticate(
            auth["keyId"].as_str().unwrap(),
            auth["proofRef"].as_str().unwrap(),
            ("coven-daemon", "local-authority"),
            packet["executionBinding"]["decisionTimestamp"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
            &signed,
            auth["signature"].as_str().unwrap(),
        )
        .unwrap();
    }
}

#[cfg(unix)]
#[test]
fn lost_acknowledgement_and_missing_host_result_never_authorize_second_entry() {
    fn lose_response(home: &Path, p: &Value, mode: HostOperation) -> Result<Value> {
        if matches!(mode, HostOperation::Negotiate) {
            return Ok(Value::Null);
        }
        ensure!(
            matches!(mode, HostOperation::Adopt(..)),
            "unexpected lookup"
        );
        host(home, p, mode)?;
        bail!("simulated lost acknowledgement");
    }
    let home = Home::new();
    home.register("register:digest:1");
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join(INPUT), "public").unwrap();
    create(&home, project.path(), "ACTIVE");
    let key = "dispatch:restart:1";
    assert!(run(request(key), &home.conn, home.path(), lose_response).is_err());
    let original = required_packet(&home.conn, key).unwrap();
    let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
    let keys = authority_keys::key_records(&reopened).unwrap();
    let owner = keys
        .iter()
        .find(|r| r.role == AuthorityKeyRole::OwnerPrincipal)
        .unwrap();
    authority_keys::revoke_key(
        &reopened,
        home.path(),
        &owner.key_id,
        "retired for restart test",
        Utc::now(),
    )
    .unwrap();
    let replay = run(request(key), &reopened, home.path(), host).unwrap();
    assert_eq!(replay["packet"], original);
    assert_eq!(
        authority_keys::key_records(&reopened).unwrap().len(),
        keys.len()
    );
    std::fs::remove_file(home.path().join("observed")).unwrap();
    assert!(run(request(key), &reopened, home.path(), host).is_err());
    assert!(run(
        settle_command(key, &replay["result"]),
        &reopened,
        home.path(),
        host
    )
    .is_err());
    assert!(!home.path().join("observed").exists());
    assert!(read_receipt(&reopened, home.path(), &original, key)
        .unwrap()
        .is_none());
    let mut altered = json!({"action":"coven.automations.psyche.dispatch.v1","profile":PROFILE,"automationId":"digest","expectedRevision":1,"adoptionKey":key});
    altered["automationId"] = json!("unrelated");
    assert!(run(command(altered), &reopened, home.path(), host).is_err());
    assert_eq!(required_packet(&reopened, key).unwrap(), original);
}

#[test]
fn unauthenticated_and_unnegotiated_commands_never_create_a_signing_key() {
    let home = Home::new();
    let payload = json!({"action":"coven.automations.psyche.pin.v1","profile":PROFILE});
    assert!(execute(&payload, &home.conn, CommandAuthority::Unauthenticated).is_err());
    let unknown = json!({"action":"coven.automations.psyche.pin.v1","profile":"unknown"});
    assert!(execute(&unknown, &home.conn, CommandAuthority::OwnerLocal).is_err());
    let extra =
        json!({"action":"coven.automations.psyche.pin.v1","profile":PROFILE,"payload":"to sign"});
    assert!(execute(&extra, &home.conn, CommandAuthority::OwnerLocal).is_err());
    let empty_selector =
        json!({"action":"coven.automations.psyche.pin.v1","profile":PROFILE,"keyId":null});
    assert_eq!(
        execute(&empty_selector, &home.conn, CommandAuthority::OwnerLocal)
            .unwrap_err()
            .code(),
        ErrorCode::ValidationFailed
    );
    assert!(authority_keys::key_records(&home.conn).unwrap().is_empty());
}

#[cfg(not(unix))]
#[test]
fn unavailable_platform_refuses_fresh_host_before_keys_or_reservation() {
    let home = Home::new();
    let changes = home.conn.total_changes();
    let refused = run(
        request("dispatch:unsupported:1"),
        &home.conn,
        home.path(),
        |_, _, _| panic!("unsupported platform attempted child negotiation"),
    )
    .unwrap_err();
    assert_eq!(
        refused.downcast_ref::<Refused>().unwrap().0,
        ErrorCode::CapabilityUnsupported
    );
    assert_eq!(home.conn.total_changes(), changes);
    assert!(!schema::installed(&home.conn).unwrap());
    assert!(authority_keys::key_records(&home.conn).unwrap().is_empty());
}

#[test]
fn unsupported_peer_cannot_reserve_even_an_authorized_definition() {
    let home = Home::new();
    home.register("register:digest:1");
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join(INPUT), "public").unwrap();
    create(&home, project.path(), "ACTIVE");
    let keys_before = authority_keys::key_records(&home.conn).unwrap();
    let refused = run(
        request("dispatch:digest:1"),
        &home.conn,
        home.path(),
        |_, _, mode| {
            assert!(matches!(mode, HostOperation::Negotiate));
            bail!("old peer")
        },
    )
    .unwrap_err();
    assert_eq!(
        refused.downcast_ref::<Refused>().unwrap().0,
        ErrorCode::CapabilityUnsupported
    );
    assert_eq!(
        authority_keys::key_records(&home.conn).unwrap(),
        keys_before
    );
    assert!(required_packet(&home.conn, "dispatch:digest:1").is_err());
}

#[cfg(unix)]
#[test]
fn grant_withdrawal_between_reservation_and_challenge_refuses_live_permit() {
    let home = Home::new();
    home.register("register:digest:1");
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join(INPUT), "public").unwrap();
    create(&home, project.path(), "ACTIVE");
    authority_keys::ensure_role_keys(&home.conn, home.path(), Utc::now()).unwrap();
    let packet = crate::store::durable_transaction(&home.conn, || {
        reserve(
            &home.conn,
            home.path(),
            "dispatch:withheld:1",
            "digest",
            1,
            PROFILE,
            &HostNegotiation::default(),
        )
    })
    .unwrap();
    let nonce = fresh_host_nonce();
    {
        let tx = Transaction::new_unchecked(&home.conn, TransactionBehavior::Immediate).unwrap();
        let permit = host_admission(&tx, home.path(), &packet, &nonce).unwrap();
        assert_eq!(permit["nonce"], nonce);
        assert_eq!(permit["profile"], HOST_ADMISSION);
        assert_eq!(
            permit["invocationDigest"],
            format!(
                "sha256:{}",
                packet["invocation"]["integrity"]["value"].as_str().unwrap()
            )
        );
        let truncated_challenge = &nonce[1..];
        assert!(host_admission(&tx, home.path(), &packet, truncated_challenge).is_err());
        let mut non_hex_challenge = nonce.clone();
        non_hex_challenge.replace_range(..1, "g");
        assert!(host_admission(&tx, home.path(), &packet, &non_hex_challenge).is_err());
    }
    let (_, response) = route_action_with_authority(
        json!({"action":"coven.automations.definition.pause.v1","id":"digest","expectedRevision":1,"adoptionKey":"pause:before-host"}),
        &home.conn,
        &NoopSessionRuntime,
        CommandAuthority::OwnerLocal,
    );
    assert!(response.accepted);
    let tx = Transaction::new_unchecked(&home.conn, TransactionBehavior::Immediate).unwrap();
    assert!(host_admission(&tx, home.path(), &packet, &nonce).is_err());
    assert_eq!(required_packet(&tx, "dispatch:withheld:1").unwrap(), packet);
    assert!(!home.path().join("observed").exists());
}

#[cfg(unix)]
#[test]
fn first_reservation_rolls_back_its_schema_with_the_attempt() {
    let home = Home::new();
    let key = "dispatch:first:rollback";
    let lookup = command(
        json!({"action":"coven.automations.psyche.lookup.v1","profile":PROFILE,"adoptionKey":key}),
    );
    let changes = home.conn.total_changes();
    assert!(run(lookup, &home.conn, home.path(), host).is_err());
    assert_eq!(home.conn.total_changes(), changes);
    assert!(!schema::installed(&home.conn).unwrap());

    home.register("register:digest:1");
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join(INPUT), "public").unwrap();
    create(&home, project.path(), "ACTIVE");
    authority_keys::ensure_role_keys(&home.conn, home.path(), Utc::now()).unwrap();
    let failed: Result<()> = crate::store::durable_transaction(&home.conn, || {
        reserve(
            &home.conn,
            home.path(),
            key,
            "digest",
            1,
            PROFILE,
            &HostNegotiation::default(),
        )?;
        assert!(schema::installed(&home.conn)?);
        assert!(packet(&home.conn, key)?.is_some());
        bail!("injected failure before first commit")
    });
    assert_eq!(
        failed.unwrap_err().to_string(),
        "injected failure before first commit"
    );
    let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
    assert!(!schema::installed(&reopened).unwrap());
    check_unclaimed_key(&reopened, key).unwrap();
    assert!(!home.path().join("observed").exists());
}

#[cfg(unix)]
#[test]
fn postcommit_barrier_failure_withholds_dispatch_and_receipt_response() {
    fn fail_barrier(conn: &Connection) {
        conn.execute_batch("CREATE TEMP TRIGGER fail_bridge_barrier BEFORE INSERT ON store_meta WHEN NEW.key='ward_durability_barrier' BEGIN SELECT RAISE(ABORT,'injected postcommit barrier failure'); END;").unwrap();
    }
    let setup = || {
        let home = Home::new();
        home.register("register:digest:1");
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(INPUT), "public").unwrap();
        create(&home, project.path(), "ACTIVE");
        (home, project)
    };
    let (home, _project) = setup();
    let key = "dispatch:barrier:1";
    fail_barrier(&home.conn);
    assert!(run(request(key), &home.conn, home.path(), host).is_err());
    assert!(required_packet(&home.conn, key).is_ok());
    assert!(!home.path().join("observed").exists());
    let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
    assert!(run(request(key), &reopened, home.path(), host).is_err());
    assert!(!home.path().join("observed").exists());
    let (home, _project) = setup();
    let initial = run(request(key), &home.conn, home.path(), host).unwrap();
    fail_barrier(&home.conn);
    assert!(run(
        settle_command(key, &initial["result"]),
        &home.conn,
        home.path(),
        host
    )
    .is_err());
    let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
    let retained = run(
        settle_command(key, &initial["result"]),
        &reopened,
        home.path(),
        host,
    )
    .unwrap();
    assert_eq!(retained["result"], initial["result"]);
}

#[test]
fn partial_or_incompatible_adjunct_is_never_repaired_in_place() {
    for sql in [
        "CREATE TABLE automation_psyche_invocations_v1(adoption_key TEXT)",
        "CREATE TABLE AUTOMATION_PSYCHE_INVOCATIONS_V1(adoption_key TEXT)",
        &SCHEMA.replace(
            "automation_psyche_results_v1",
            "Automation_Psyche_Results_v1",
        ),
        &SCHEMA.replace(
            "REFERENCES automation_receipts(id)",
            "REFERENCES automation_receipts(attempt_id)",
        ),
        &format!("{SCHEMA} DROP TRIGGER automation_psyche_result_immutable"),
        &format!("{SCHEMA} CREATE INDEX stray ON automation_psyche_results_v1(result)"),
    ] {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(sql).unwrap();
        let originals = |conn: &Connection| {
            conn.query_row(
                "SELECT group_concat(name || coalesce(sql,'')) FROM sqlite_schema",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        };
        let before = originals(&conn);
        assert!(check_existing_schema(&conn).is_err());
        let tx = conn.unchecked_transaction().unwrap();
        assert!(ensure_schema(&tx).is_err());
        tx.commit().unwrap();
        assert_eq!(originals(&conn), before);
    }
    let conn = Connection::open_in_memory().unwrap();
    check_existing_schema(&conn).unwrap();
    assert!(!schema::installed(&conn).unwrap());
    let tx = conn.unchecked_transaction().unwrap();
    ensure_schema(&tx).unwrap();
    ensure_schema(&tx).unwrap();
    tx.commit().unwrap();
    check_existing_schema(&conn).unwrap();
}

#[test]
fn legacy_psyche_harness_still_plans_and_launches_manually() {
    let home = Home::new();
    let project = tempfile::tempdir().unwrap();
    let body = json!({"schemaVersion":1,"id":"legacy-psyche","name":"External Psyche","status":"ACTIVE","rrule":"FREQ=DAILY;BYHOUR=9","timezone":"utc","misfire":"latest","overlap":"forbid","timeoutMinutes":5,"runtime":"psyche","familiarId":"sage","cwd":project.path(),"prompt":"Legacy external harness."});
    let definition = RoutineDefinition::from_json(&body).unwrap();
    let (_, response) = route_action_with_authority(
        json!({"action":"coven.automations.definition.create.v1","adoptionKey":"create:legacy-psyche","definition":body}),
        &home.conn,
        &NoopSessionRuntime,
        CommandAuthority::OwnerLocal,
    );
    assert!(response.accepted);
    let now = Utc::now();
    let planned = occurrences::plan_latest_due_occurrence(
        &home.conn,
        &definition,
        now,
        now + TimeDelta::hours(25),
    )
    .unwrap();
    assert!(matches!(planned, occurrences::PlanOutcome::Planned(_)));
    assert!(occurrences::insert_claimed_occurrence(
        &home.conn,
        "occurrence-legacy",
        "legacy-psyche",
        "manual",
        5,
        now
    )
    .unwrap());
    let run = super::super::runner::dispatch_manual_occurrence(
        &home.conn,
        &NoopSessionRuntime,
        &definition,
        "occurrence-legacy",
        now,
    )
    .unwrap();
    assert!(run.session_id.is_some());
    let generic_key: String = home
        .conn
        .query_row(
            "SELECT adoption_key FROM automation_attempts WHERE run_id=?1",
            [run.run_id],
            |r| r.get(0),
        )
        .unwrap();
    for key in ["create:legacy-psyche", generic_key.as_str()] {
        let err = super::run(request(key), &home.conn, home.path(), |_, _, _| {
            panic!("foreign key reached the host")
        })
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<Refused>().unwrap().0,
            ErrorCode::AdoptionReplayMismatch
        );
        assert!(packet(&home.conn, key).unwrap().is_none());
        let attempts: i64 = home
            .conn
            .query_row("SELECT count(*) FROM automation_attempts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(attempts, 1);
    }
}

#[cfg(unix)]
#[test]
fn concurrent_exact_delivery_observes_the_reservation_committed_during_negotiation() {
    use std::sync::mpsc;
    let home = Home::new();
    home.register("register:digest:1");
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join(INPUT), "public").unwrap();
    create(&home, project.path(), "ACTIVE");
    let key = "dispatch:simultaneous:1";
    let path = home.path().to_owned();
    let (started, ready) = mpsc::sync_channel(0);
    let (resume, proceed) = mpsc::sync_channel(0);
    let peer = std::thread::spawn(move || {
        let conn = crate::store::open_store(&crate::api::store_path(&path)).unwrap();
        run(request(key), &conn, &path, |home, packet, mode| {
            if matches!(mode, HostOperation::Negotiate) {
                started.send(())?;
                proceed.recv()?;
            }
            host(home, packet, mode)
        })
    });
    ready.recv().unwrap();
    let first = run(request(key), &home.conn, home.path(), host);
    resume.send(()).unwrap();
    assert_eq!(peer.join().unwrap().unwrap(), first.unwrap());
    let attempts: i64 = home
        .conn
        .query_row("SELECT count(*) FROM automation_attempts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(attempts, 1);
}

#[cfg(unix)]
#[test]
fn named_pin_preserves_rotation_and_revocation_without_private_key_or_reprovision() {
    let home = Home::new();
    let role = AuthorityKeyRole::DispatchAuthority;
    let initial =
        authority_keys::current_signing_key(&home.conn, home.path(), role, Utc::now()).unwrap();
    let id = initial.record().key_id.clone();
    let at = initial.record().valid_from + TimeDelta::seconds(1);
    authority_keys::rotate_signing_key(&home.conn, home.path(), role, at).unwrap();
    let inspect = || {
        run(
            command(
                json!({"action":"coven.automations.psyche.pin.v1","profile":PROFILE,"keyId":id}),
            ),
            &home.conn,
            home.path(),
            host,
        )
        .unwrap()
    };
    let changes = home.conn.total_changes();
    let retired = inspect();
    assert_eq!(retired["keyId"], id);
    assert_eq!(retired["validUntil"], at.millis_z());
    assert!(retired["revokedAt"].is_null());
    assert_eq!(changes, home.conn.total_changes());
    let revoked = at + TimeDelta::seconds(1);
    authority_keys::revoke_key(
        &home.conn,
        home.path(),
        &id,
        "retired key compromised",
        revoked,
    )
    .unwrap();
    assert_eq!(inspect()["revokedAt"], revoked.millis_z());
}

#[cfg(unix)]
mod recovery_cases {
    use super::*;
    const KEY: &str = "dispatch:recovery:1";
    fn setup() -> (Home, tempfile::TempDir) {
        let home = Home::new();
        home.register("register:digest:1");
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(INPUT), "public").unwrap();
        create(&home, project.path(), "ACTIVE");
        (home, project)
    }
    fn reconcile(conn: &Connection, home: &Path) -> Value {
        run(command(json!({"action":"coven.automations.psyche.reconcile.v1","profile":PROFILE,"adoptionKey":KEY})),conn,home,|home,p,mode| {
            assert!(matches!(mode,HostOperation::Inspect));
            host(home,p,mode)
        }).unwrap()
    }
    fn assert_code(error: anyhow::Error, code: ErrorCode) {
        assert_eq!(
            error.downcast_ref::<Refused>().map(|f| f.0),
            Some(code),
            "{error:#}"
        );
    }

    fn stop(
        home: &Home,
        attempt: &Value,
        key: &str,
        authority: CommandAuthority,
    ) -> (u16, crate::control_plane::ControlActionResponse) {
        route_action_with_authority(
            json!({"action":"coven.automations.attempt.cancel.v1","attemptId":attempt,"adoptionKey":key}),
            &home.conn,
            &NoopSessionRuntime,
            authority,
        )
    }

    #[test]
    fn exact_stop_before_challenge_blocks_the_host_and_requires_original_withholding_to_confirm() {
        let (home, _project) = setup();
        let cancelled = run(request(KEY), &home.conn, home.path(), |root, p, op| {
            if let HostOperation::Adopt(..) = op {
                let attempt = &p["invocation"]["attemptId"];
                let (code, body) = stop(
                    &home,
                    attempt,
                    "exact-stop:first",
                    CommandAuthority::OwnerLocal,
                );
                assert_eq!(code, 409);
                assert_eq!(body.error.unwrap()["code"], "CANCEL_PENDING");
                assert_eq!(reconcile(&home.conn, root)["stop"]["state"], "requested");
                assert!(!root.join("observed").exists());
            }
            host(root, p, op)
        });
        assert_code(cancelled.unwrap_err(), ErrorCode::CancelPending);
        let packet = required_packet(&home.conn, KEY).unwrap();
        let attempt = &packet["invocation"]["attemptId"];
        let (code, body) = stop(
            &home,
            attempt,
            "exact-stop:first",
            CommandAuthority::OwnerLocal,
        );
        assert_eq!(code, 200);
        assert_eq!(body.result.unwrap()["status"], "cancelled");
        let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
        let report = reconcile(&reopened, home.path());
        assert_eq!(report["stop"]["state"], "confirmed_no_entry");
        assert_eq!(report["admission"], "withheld");
        assert!(report["receiptId"].is_null());
        assert!(!home.path().join("observed").exists());
    }

    fn reserve_only(home: &Home) -> Value {
        authority_keys::ensure_role_keys(&home.conn, home.path(), Utc::now()).unwrap();
        crate::store::durable_transaction(&home.conn, || {
            reserve(&home.conn, home.path(), KEY, "digest", 1)
        })
        .unwrap()
    }

    fn envelope(attempt: &Value, key: &str) -> Value {
        json!({"action":"coven.automations.command.v1","envelope":{
            "schemaVersion":"coven.automations.v1","command":"attempt.cancel.v1","adoptionKey":key,
            "origin":{"principal":{"principalId":"principal:owner"},"channel":"sdk","correlationId":"corr-exact-stop"},
            "intent":{"statement":"Stop the original attempt."},"payload":{"attemptId":attempt}}})
    }

    #[test]
    fn exact_stop_survives_failed_ack_and_restart_and_missing_fence_evidence() {
        let (home, _project) = setup();
        let p = reserve_only(&home);
        let attempt = &p["invocation"]["attemptId"];
        let k = "exact-stop:restart";
        crate::durable_fs::fail_next_directory_sync();
        let (code, _) = stop(&home, attempt, k, CommandAuthority::OwnerLocal);
        assert_eq!(code, 500);
        let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
        let prove_fence = || {
            assert_code(
                recovery::commit_issuance(&reopened, home.path(), &p, &fresh_host_nonce())
                    .unwrap_err(),
                ErrorCode::CancelPending,
            );
            let r = reconcile(&reopened, home.path());
            assert_eq!(r["admission"], "prepared");
            assert_eq!(r["disposition"], "indeterminate");
            assert!(r["receiptId"].is_null());
            assert!(!home.path().join("observed").exists());
            r["stop"]["state"].clone()
        };
        assert_eq!(prove_fence(), "requested");
        let (code, answer) = stop(&home, attempt, k, CommandAuthority::OwnerLocal);
        assert_eq!(code, 409);
        assert_eq!(answer.error.unwrap()["code"], "CANCEL_PENDING");
        let (_, mismatch) = route_action_with_authority(
            json!({"action":"coven.automations.attempt.cancel.v1","attemptId":attempt,"adoptionKey":k,"reason":"changed"}),
            &reopened,
            &NoopSessionRuntime,
            CommandAuthority::OwnerLocal,
        );
        assert_eq!(mismatch.error.unwrap()["code"], "ADOPTION_REPLAY_MISMATCH");
        let fences: i64 = reopened
            .query_row("SELECT COUNT(*) FROM automation_psyche_stops_v1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fences, 1);
        reopened
            .execute_batch("DROP TABLE automation_psyche_stops_v1")
            .unwrap();
        assert_eq!(prove_fence(), "evidence_unavailable");
        let (_, again) = stop(&home, attempt, k, CommandAuthority::OwnerLocal);
        assert_eq!(again.error.unwrap()["code"], "CANCEL_PENDING");
    }

    #[test]
    fn exact_stop_after_issue_before_pipe_blocks_delivery_but_cannot_confirm_containment() {
        let (home, _project) = setup();
        let p = reserve_only(&home);
        let permit =
            recovery::commit_issuance(&home.conn, home.path(), &p, &fresh_host_nonce()).unwrap();
        let (code, response) = stop(
            &home,
            &p["invocation"]["attemptId"],
            "exact-stop:issued",
            CommandAuthority::OwnerLocal,
        );
        assert_eq!(code, 409);
        assert_eq!(response.error.unwrap()["code"], "CANCEL_PENDING");
        let sent = std::cell::Cell::new(false);
        let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
        assert_code(
            recovery::deliver_issued(
                &reopened,
                home.path(),
                &p,
                &permit,
                &sent,
                || -> Result<()> { panic!("stop released permit") },
            )
            .unwrap_err(),
            ErrorCode::CancelPending,
        );
        assert!(!sent.get());
        let r = reconcile(&reopened, home.path());
        assert_eq!(r["stop"]["state"], "requested");
        assert_eq!(r["admission"], "issuance_committed");
        assert_eq!(r["disposition"], "indeterminate");
        assert!(r["receiptId"].is_null());
        assert!(!home.path().join("observed").exists());
    }

    #[test]
    fn exact_stop_after_effect_keeps_original_result_and_receipt_across_restart() {
        let (home, _project) = setup();
        let first = run(request(KEY), &home.conn, home.path(), host).unwrap();
        let p = required_packet(&home.conn, KEY).unwrap();
        let attempt = &p["invocation"]["attemptId"];
        let k = "exact-stop:after-host";
        let (code, r) = stop(&home, attempt, k, CommandAuthority::OwnerLocal);
        assert_eq!(code, 409);
        assert_eq!(r.error.unwrap()["code"], "CANCEL_PENDING");
        let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
        assert_eq!(
            reconcile(&reopened, home.path())["stop"]["state"],
            "effect_observed"
        );
        assert_eq!(
            run(request(KEY), &reopened, home.path(), host).unwrap(),
            first
        );
        let original = run(
            settle_command(KEY, &first["result"]),
            &reopened,
            home.path(),
            host,
        )
        .unwrap();
        std::fs::remove_file(home.path().join("observed")).unwrap();
        let r = reconcile(&reopened, home.path());
        assert_eq!(r["receipt"], original);
        assert_eq!(r["stop"]["state"], "effect_observed");
        let (_, late) = stop(&home, attempt, k, CommandAuthority::OwnerLocal);
        assert_eq!(late.error.unwrap()["code"], "ILLEGAL_TRANSITION");
    }

    #[test]
    fn exact_stop_transport_and_immutable_envelope_confirmation() {
        let (home, _project) = setup();
        let k = "exact-stop:authority";
        let err = run(request(KEY), &home.conn, home.path(), |root, p, mode| {
            if matches!(mode, HostOperation::Adopt(..)) {
                let attempt = &p["invocation"]["attemptId"];
                let (code, r) = stop(&home, attempt, k, CommandAuthority::Unauthenticated);
                assert_eq!(code, 403);
                assert_eq!(r.error.unwrap()["code"], "AUTHORITY_REQUIRED");
                let request = envelope(attempt, k);
                let (code, r) = route_action_with_authority(
                    request.clone(),
                    &home.conn,
                    &NoopSessionRuntime,
                    CommandAuthority::Unauthenticated,
                );
                assert_eq!(code, 403);
                assert_eq!(r.result.unwrap()["error"]["code"], "AUTHORITY_REQUIRED");
                assert!(reconcile(&home.conn, root)["stop"].is_null());
                let (code, r) = route_action_with_authority(
                    request,
                    &home.conn,
                    &NoopSessionRuntime,
                    CommandAuthority::OwnerLocal,
                );
                assert_eq!(code, 409);
                assert_eq!(r.result.unwrap()["error"]["code"], "CANCEL_PENDING");
            }
            host(root, p, mode)
        })
        .unwrap_err();
        assert_code(err, ErrorCode::CancelPending);
        let packet = required_packet(&home.conn, KEY).unwrap();
        let (code, r) = route_action_with_authority(
            envelope(&packet["invocation"]["attemptId"], k),
            &home.conn,
            &NoopSessionRuntime,
            CommandAuthority::OwnerLocal,
        );
        assert_eq!(code, 200, "{r:?}");
        let r = r.result.unwrap();
        assert_eq!(r["outcome"], "replayed");
        assert_eq!(r["result"]["cancelledAt"], r["replay"]["firstCommittedAt"]);
        assert_eq!(r["result"]["status"], "cancelled");
    }

    #[test]
    fn exact_stop_restored_pre_request_backup_never_promotes_missing_intent_to_containment() {
        let (home, _project) = setup();
        let archive = tempfile::tempdir().unwrap();
        let path = archive.path().join("before-stop.sqlite3");
        let result = run(request(KEY), &home.conn, home.path(), |root, p, mode| {
            if let HostOperation::Adopt(conn, _) = mode {
                conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])?;
                let (code, r) = stop(
                    &home,
                    &p["invocation"]["attemptId"],
                    "exact-stop:pre-backup",
                    CommandAuthority::OwnerLocal,
                );
                assert_eq!(code, 409);
                assert_eq!(r.error.unwrap()["code"], "CANCEL_PENDING");
            }
            host(root, p, mode)
        });
        assert_code(result.unwrap_err(), ErrorCode::CancelPending);
        assert_eq!(
            reconcile(&home.conn, home.path())["stop"]["state"],
            "confirmed_no_entry"
        );
        let restored = crate::store::open_store(&path).unwrap();
        let observation = reconcile(&restored, home.path());
        assert_eq!(observation["admission"], "prepared");
        assert_eq!(observation["disposition"], "indeterminate");
        assert!(observation["stop"].is_null());
        assert!(observation["receiptId"].is_null());
        assert_code(
            run(request(KEY), &restored, home.path(), host).unwrap_err(),
            ErrorCode::IllegalTransition,
        );
        assert!(!home.path().join("observed").exists());
    }

    #[test]
    fn exact_stop_rolls_back_the_entire_first_install_if_command_adoption_fails() {
        let (home, _project) = setup();
        let packet = reserve_only(&home);
        let attempt = &packet["invocation"]["attemptId"];
        home.conn.execute_batch(
            "CREATE TEMP TRIGGER deny_stop_adoption BEFORE INSERT ON automation_command_adoptions
             WHEN NEW.adoption_key='exact-stop:rollback' BEGIN SELECT RAISE(ABORT,'test'); END;"
        ).unwrap();
        let (status, _) = stop(
            &home,
            attempt,
            "exact-stop:rollback",
            CommandAuthority::OwnerLocal,
        );
        assert_eq!(status, 500);
        let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
        assert!(matches!(
            schema::generation(&reopened).unwrap(),
            schema::Generation::Recovery
        ));
        let report = reconcile(&reopened, home.path());
        assert!(report["stop"].is_null());
        assert_eq!(report["admission"], "prepared");
        home.conn
            .execute_batch("DROP TRIGGER deny_stop_adoption")
            .unwrap();
        let (status, response) = stop(
            &home,
            attempt,
            "exact-stop:rollback",
            CommandAuthority::OwnerLocal,
        );
        assert_eq!(status, 409);
        assert_eq!(response.error.unwrap()["code"], "CANCEL_PENDING");
        assert_eq!(
            reconcile(&reopened, home.path())["stop"]["state"],
            "requested"
        );
        assert!(!home.path().join("observed").exists());
    }

    #[test]
    fn exact_stop_preserves_legacy_rejection_and_rejects_partial_schema() {
        let (home, _project) = setup();
        let p = reserve_only(&home);
        let attempt = &p["invocation"]["attemptId"];
        let key = "exact-stop:legacy";
        let original = crate::automations::cancel_commands::execute_attempt_cancel(&home.conn,&NoopSessionRuntime,
            json!({"action":"coven.automations.attempt.cancel.v1","attemptId":attempt,"adoptionKey":key}),Utc::now()).unwrap();
        assert!(
            matches!(original,crate::automations::cancel_commands::CancelExecution::Rejected(err) if err.code()==ErrorCode::CancelPending)
        );
        let (code, r) = stop(&home, attempt, key, CommandAuthority::OwnerLocal);
        assert_eq!(code, 409);
        assert_eq!(r.error.unwrap()["code"], "CANCEL_PENDING");
        assert!(reconcile(&home.conn, home.path())["stop"].is_null());
        assert!(matches!(
            schema::generation(&home.conn).unwrap(),
            schema::Generation::Recovery
        ));
        let (code, _) = stop(
            &home,
            attempt,
            "exact-stop:new",
            CommandAuthority::OwnerLocal,
        );
        assert_eq!(code, 409);
        assert_eq!(
            reconcile(&home.conn, home.path())["stop"]["state"],
            "requested"
        );
        assert!(home
            .conn
            .execute("DELETE FROM automation_psyche_stops_v1", [])
            .is_err());
        assert!(home
            .conn
            .execute(
                "UPDATE automation_psyche_stops_v1 SET requested_at='rewritten'",
                []
            )
            .is_err());
        home.conn
            .execute_batch("DROP TRIGGER automation_psyche_stop_confirmation")
            .unwrap();
        assert!(check_existing_schema(&home.conn).is_err());
        assert!(crate::store::initialize_store(&crate::api::store_path(home.path())).is_err());
        assert!(!home.path().join("observed").exists());
    }

    #[test]
    fn restored_preissuance_snapshot_conflicts_with_actual_later_host_and_cannot_settle() {
        let (home, _project) = setup();
        let archive = tempfile::tempdir().unwrap();
        let path = archive.path().join("coven.sqlite3");
        let first = run(request(KEY), &home.conn, home.path(), |home, p, mode| {
            if let HostOperation::Adopt(conn, _) = mode {
                conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])?;
            }
            host(home, p, mode)
        })
        .unwrap();
        let original = run(
            settle_command(KEY, &first["result"]),
            &home.conn,
            home.path(),
            host,
        )
        .unwrap();
        let restored = crate::store::open_store(&path).unwrap();
        let conflict = reconcile(&restored, home.path());
        assert_eq!(conflict["disposition"], "evidence_conflict");
        assert_eq!(conflict["admission"], "prepared");
        assert_eq!(conflict["result"], first["result"]);
        assert_eq!(conflict["receiptId"], Value::Null);
        for cmd in [request(KEY), settle_command(KEY, &first["result"])] {
            assert_code(
                run(cmd, &restored, home.path(), host).unwrap_err(),
                ErrorCode::IllegalTransition,
            );
        }
        std::fs::remove_file(home.path().join("observed")).unwrap();
        assert_eq!(
            reconcile(&restored, home.path())["disposition"],
            "indeterminate"
        );
        assert_eq!(reconcile(&home.conn, home.path())["receipt"], original);
    }

    #[test]
    fn already_attempted_delivery_never_marks_a_rewound_issuer_as_definitely_withheld() {
        let (home, _project) = setup();
        let result = run(request(KEY), &home.conn, home.path(), |home, p, mode| {
            if let HostOperation::Adopt(conn, _) = mode {
                host(home, p, mode)?;
                // Mimic a rolled-back journal becoming visible before a lost-reply handler.
                let guard:String=conn.query_row("SELECT sql FROM sqlite_schema WHERE name='automation_psyche_admission_transition'",[],|r|r.get(0))?;
                conn.execute_batch("DROP TRIGGER automation_psyche_admission_transition")?;
                conn.execute("UPDATE automation_psyche_admission_v2 SET stage='prepared',permit=NULL WHERE adoption_key=?1",[KEY])?;
                conn.execute_batch(&guard)?;
                bail!("lost host reply");
            }
            Ok(Value::Null)
        });
        assert_code(result.unwrap_err(), ErrorCode::IllegalTransition);
        let report = reconcile(&home.conn, home.path());
        assert_eq!(report["admission"], "prepared");
        assert_eq!(report["disposition"], "evidence_conflict");
        assert!(home.path().join("observed").exists());
    }

    #[test]
    fn restored_issued_snapshot_cannot_replace_a_receipt_already_retained_by_the_host() {
        let (home, _project) = setup();
        let out = run(request(KEY), &home.conn, home.path(), host).unwrap();
        let archive = tempfile::tempdir().unwrap();
        let path = archive.path().join("coven.sqlite3");
        home.conn
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        let original = run(
            settle_command(KEY, &out["result"]),
            &home.conn,
            home.path(),
            host,
        )
        .unwrap();
        let id = original["baseReceipt"]["receiptId"].as_str().unwrap();
        std::fs::write(home.path().join("verified-receipt"), id).unwrap();
        let conn = crate::store::open_store(&path).unwrap();
        let report = reconcile(&conn, home.path());
        assert_eq!(report["disposition"], "evidence_conflict");
        assert_eq!(report["hostReceiptId"], id);
        assert!(report["receiptId"].is_null());
        assert_code(
            run(
                settle_command(KEY, &out["result"]),
                &conn,
                home.path(),
                host,
            )
            .unwrap_err(),
            ErrorCode::IllegalTransition,
        );
        assert_eq!(reconcile(&home.conn, home.path())["receipt"], original);
    }

    #[test]
    fn exact_base_schema_upgrades_once_and_never_backfills_a_legacy_admission() {
        let (home, _project) = setup();
        let out = run(request(KEY), &home.conn, home.path(), host).unwrap();
        let original = run(
            settle_command(KEY, &out["result"]),
            &home.conn,
            home.path(),
            host,
        )
        .unwrap();
        home.conn
            .execute_batch("DROP TABLE automation_psyche_admission_v2")
            .unwrap();
        assert!(matches!(
            schema::generation(&home.conn).unwrap(),
            schema::Generation::Base
        ));
        assert_eq!(reconcile(&home.conn, home.path())["receipt"], original);
        crate::store::durable_transaction(&home.conn, || ensure_schema(&home.conn)).unwrap();
        let after = reconcile(&home.conn, home.path());
        assert_eq!(after["admission"], "unknown");
        assert_eq!(after["receipt"], original);
        home.conn
            .execute_batch("DROP TRIGGER automation_psyche_admission_transition")
            .unwrap();
        assert!(check_existing_schema(&home.conn).is_err());
        assert!(
            crate::store::durable_transaction(&home.conn, || ensure_schema(&home.conn)).is_err()
        );
    }

    #[test]
    fn malformed_permit_cannot_enable_settlement_or_positive_nonentry() {
        let (home, _project) = setup();
        let out = run(request(KEY), &home.conn, home.path(), host).unwrap();
        // Represent tampered data with the original declared schema restored.
        let guard: String = home
            .conn
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name='automation_psyche_admission_transition'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        home.conn
            .execute_batch("DROP TRIGGER automation_psyche_admission_transition")
            .unwrap();
        home.conn
            .execute(
                "UPDATE automation_psyche_admission_v2 SET permit='{}' WHERE adoption_key=?1",
                [KEY],
            )
            .unwrap();
        home.conn.execute_batch(&guard).unwrap();
        let report = reconcile(&home.conn, home.path());
        assert_eq!(report["disposition"], "issuance_unverified");
        assert_eq!(report["permitVerification"], "unverified");
        assert_code(
            run(
                settle_command(KEY, &out["result"]),
                &home.conn,
                home.path(),
                host,
            )
            .unwrap_err(),
            ErrorCode::AuthorityRequired,
        );
        assert!(report["receiptId"].is_null());
    }

    #[test]
    fn definite_withholding_is_positive_and_reopening_never_promotes_missing_evidence() {
        let (home, _project) = setup();
        let initial = run(request(KEY), &home.conn, home.path(), |home, p, mode| {
            if let HostOperation::Adopt(conn, _) = mode {
                let (_, response) = route_action_with_authority(
                    json!({"action":"coven.automations.definition.pause.v1","id":"digest","expectedRevision":1,"adoptionKey":"pause:before-challenge"}),
                    conn,
                    &NoopSessionRuntime,
                    CommandAuthority::OwnerLocal,
                );
                assert!(response.accepted);
                recovery::commit_issuance(conn, home, p, &fresh_host_nonce())?;
                unreachable!("withdrawn grant signed a permit")
            }
            Ok(Value::Null)
        });
        assert_code(initial.unwrap_err(), ErrorCode::AuthorityRequired);
        let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
        let result = reconcile(&reopened, home.path());
        assert_eq!(result["disposition"], "permit_withheld");
        assert_eq!(result["admission"], "withheld");
        assert!(result["permitDigest"].is_null() && result["receiptId"].is_null());
        assert_code(
            run(request(KEY), &reopened, home.path(), host).unwrap_err(),
            ErrorCode::IllegalTransition,
        );
        assert!(!home.path().join("observed").exists());
        // A complete base-v1 backup contains the original packet but no admission journal.
        reopened
            .execute_batch("DROP TABLE automation_psyche_admission_v2")
            .unwrap();
        check_existing_schema(&reopened).unwrap();
        let legacy = reconcile(&reopened, home.path());
        assert_eq!(legacy["admission"], "unknown");
        assert_eq!(legacy["disposition"], "indeterminate");
        assert!(!home.path().join("observed").exists());
    }

    #[test]
    fn postcommit_issuance_barrier_failure_withholds_permit_and_remains_ambiguous() {
        let (home, _project) = setup();
        let nonce = fresh_host_nonce();
        let initial = run(request(KEY), &home.conn, home.path(), |home, p, mode| {
            if let HostOperation::Adopt(conn, _) = mode {
                crate::durable_fs::fail_next_directory_sync();
                recovery::commit_issuance(conn, home, p, &nonce)?;
                unreachable!("failed durability barrier permitted delivery")
            }
            Ok(Value::Null)
        });
        assert_code(initial.unwrap_err(), ErrorCode::IllegalTransition);
        let reopened = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
        let result = reconcile(&reopened, home.path());
        assert_eq!(result["disposition"], "indeterminate");
        assert_eq!(result["admission"], "issuance_committed");
        assert_eq!(result["permitVerification"], "authenticated");
        assert!(result["permitDigest"].is_string() && result["receiptId"].is_null());
        assert!(!result.to_string().contains(&nonce));
        assert!(!home.path().join("observed").exists());
    }

    #[test]
    fn rotation_or_revocation_after_durable_issuance_fences_the_live_pipe() {
        for revoke in [true, false] {
            let (home, _project) = setup();
            let initial = run(request(KEY), &home.conn, home.path(), |home, p, mode| {
                if let HostOperation::Adopt(conn, delivery_started) = mode {
                    let permit = recovery::commit_issuance(conn, home, p, &fresh_host_nonce())?;
                    let id = permit["authentication"]["keyId"].as_str().unwrap();
                    let at = Utc::now() + TimeDelta::milliseconds(1);
                    if revoke {
                        authority_keys::revoke_key(conn, home, id, "incident", at)?;
                    } else {
                        authority_keys::rotate_signing_key(
                            conn,
                            home,
                            AuthorityKeyRole::DispatchAuthority,
                            at,
                        )?;
                    }
                    recovery::deliver_issued(
                        conn,
                        home,
                        p,
                        &permit,
                        delivery_started,
                        || -> Result<()> { panic!("changed authority released a permit") },
                    )?;
                    unreachable!()
                }
                Ok(Value::Null)
            });
            assert_code(initial.unwrap_err(), ErrorCode::AuthorityRequired);
            let report = reconcile(&home.conn, home.path());
            assert_eq!(report["disposition"], "indeterminate");
            assert_eq!(report["admission"], "issuance_committed");
            assert_eq!(
                report["signerStatus"],
                if revoke { "revoked" } else { "retired" }
            );
            assert_eq!(
                report["permitVerification"],
                if revoke {
                    "unverified"
                } else {
                    "authenticated"
                }
            );
            assert!(report["receiptId"].is_null());
            assert!(!home.path().join("observed").exists());
        }
    }

    #[test]
    fn retired_signer_refuses_new_settlement_and_revoked_history_retains_original_receipt() {
        for settled in [false, true] {
            let (home, _project) = setup();
            let out = run(request(KEY), &home.conn, home.path(), host).unwrap();
            let signed = settled.then(|| {
                run(
                    settle_command(KEY, &out["result"]),
                    &home.conn,
                    home.path(),
                    host,
                )
                .unwrap()
            });
            let id = out["packet"]["invocation"]["authentication"]["keyId"]
                .as_str()
                .unwrap();
            let at = Utc::now() + TimeDelta::milliseconds(1);
            authority_keys::rotate_signing_key(
                &home.conn,
                home.path(),
                AuthorityKeyRole::DispatchAuthority,
                at,
            )
            .unwrap();
            let report = reconcile(&home.conn, home.path());
            assert_eq!(report["signerStatus"], "retired");
            if let Some(signed) = signed {
                assert_eq!(report["disposition"], "verified_receipt");
                assert_eq!(report["receipt"], signed);
                authority_keys::revoke_key(
                    &home.conn,
                    home.path(),
                    id,
                    "historical compromise",
                    at + TimeDelta::milliseconds(1),
                )
                .unwrap();
                let report = reconcile(&home.conn, home.path());
                assert_eq!(report["disposition"], "retained_receipt_unverified");
                assert_eq!(report["receiptId"], signed["baseReceipt"]["receiptId"]);
                assert!(report["receipt"].is_null());
            } else {
                assert_eq!(report["disposition"], "original_signer_unavailable");
                assert_code(
                    run(
                        settle_command(KEY, &out["result"]),
                        &home.conn,
                        home.path(),
                        host,
                    )
                    .unwrap_err(),
                    ErrorCode::AuthorityRequired,
                );
                assert!(reconcile(&home.conn, home.path())["receiptId"].is_null());
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn retention_operation_requires_negotiation_and_checks_report_bytes() {
    const TEXT: &str =
        "Project: Control\nRequired retention: 17 days\nConfigured retention: 12 days\n";
    const REPORT: &str =
        "Required retention: 17 days\nConfigured retention: 12 days\nRetention shortfall: 5 days\n";
    let home = Home::new();
    home.register("register:retention:control");
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("retention.txt"), TEXT).unwrap();
    create_request(
        &home,
        project.path(),
        "ACTIVE",
        "retention.txt",
        "retention-report",
        TEXT,
    );
    let key = "dispatch:retention:control";
    assert!(run(request(key), &home.conn, home.path(), host).is_err());
    assert!(packet(&home.conn, key).unwrap().is_none());
    let packet = crate::store::durable_transaction(&home.conn, || {
        reserve(
            &home.conn,
            home.path(),
            key,
            "digest",
            1,
            PROFILE,
            &HostNegotiation {
                retention_supported: true,
                ..HostNegotiation::default()
            },
        )
    })
    .unwrap();
    assert_eq!(
        packet["executionBinding"]["runtime"]["descriptorVersion"],
        "retention-report.1"
    );
    let i = &packet["invocation"];
    let mut result = json!({"profile":"psyche.automation.result.v1","producerInstance":i["producerInstance"],"invocationKey":i["invocationKey"],"attemptId":i["attemptId"],"executionId":"psyche-execution:01K6METTTA1HY0JWWPMAT8BPF8","requestDigest":i["requestDigest"],"outputDigest":format!("sha256:{}",super::super::contract::canonical_json::sha256_hex(REPORT.as_bytes())),"report":REPORT});
    validate_result(&packet, &result).unwrap();
    result["report"] = json!("different report");
    assert!(validate_result(&packet, &result).is_err());
}

#[cfg(unix)]
#[test]
fn event_subscription_commits_only_a_contiguous_authenticated_prefix() {
    let home = Home::new();
    home.register("register:digest:1");
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join(INPUT), "public").unwrap();
    create(&home, project.path(), "ACTIVE");
    let key = "dispatch:event:1";
    let initial = run(request(key), &home.conn, home.path(), host).unwrap();
    let execution = initial["result"]["executionId"].as_str().unwrap();
    let inv = &initial["packet"]["invocation"];
    let stream = json!({"attemptId":inv["attemptId"],"producerInstance":inv["producerInstance"],"invocationKey":key,
        "requestDigest":inv["requestDigest"],"executionId":execution});
    let id = digest(&stream).unwrap();
    let epoch = Utc::now().timestamp() / 86400;
    let page = |after: u8, last: u8, more: bool| {
        let kinds = ["reserved", "result_available", "receipt_verified"];
        let events = (after + 1..=last)
            .map(|seq| json!({"streamId":id,"sequence":seq,"kind":kinds[usize::from(seq-1)]}))
            .collect::<Vec<_>>();
        json!({"profile":"psyche.automation.events.page.v1","stream":stream,"streamId":id,"after":after,
        "events":events,"cursor":{"streamId":id,"sequence":last,"epoch":epoch},"hasMore":more})
    };
    let poll = |reset: bool, reply: Value, after: Option<u64>| {
        events::poll(&home.conn, key, execution, 1, reset, |packet, query| {
            assert_eq!(packet, &initial["packet"]);
            assert_eq!(query["cursor"]["sequence"].as_u64(), after);
            Ok(reply)
        })
    };
    let first = poll(false, page(0, 1, true), None).unwrap();
    assert_eq!(first["observations"], json!(["reserved"]));
    for field in ["streamId", "sequence", "kind"] {
        let mut bad = page(1, 2, false);
        bad["events"][0][field] = json!("foreign");
        assert!(poll(false, bad, Some(1)).is_err());
    }
    for field in [
        "producerInstance",
        "invocationKey",
        "executionId",
        "attemptId",
        "requestDigest",
    ] {
        let mut bad = page(1, 2, false);
        bad["stream"][field] = json!("foreign");
        assert!(poll(false, bad, Some(1)).is_err());
    }
    for (path, wrong) in [
        ("profile", json!("future")),
        ("after", json!(0)),
        ("hasMore", json!("yes")),
        ("extra", json!(0)),
    ] {
        let mut bad = page(1, 2, false);
        bad[path] = wrong;
        assert!(poll(false, bad, Some(1)).is_err());
    }
    let mut expired = page(1, 2, false);
    expired["cursor"]["epoch"] = json!(epoch - 1);
    assert!(poll(false, expired, Some(1)).is_err());
    assert!(poll(false, page(1, 3, false), Some(1)).is_err());
    assert_eq!(
        poll(false, page(1, 2, false), Some(1)).unwrap()["observations"],
        json!(["reserved", "result_available"])
    );
    assert!(poll(true, page(0, 1, true), None).is_err());
    let replay = poll(true, page(0, 2, false), None).unwrap();
    assert_eq!(replay, poll(false, page(2, 2, false), Some(2)).unwrap());
    assert!(events::poll(
        &home.conn,
        key,
        "psyche-execution:01K6METTTA1HY0JWWPMAT8BPF0",
        1,
        false,
        |_, _| panic!("foreign checkpoint reached host")
    )
    .is_err());
    // Simulate a competing subscriber finishing the last page while the first host read is open.
    let stale = events::poll(&home.conn, key, execution, 1, false, |_, _| {
        let completed = poll(false, page(2, 3, false), Some(2))?;
        assert_eq!(completed["checkpoint"]["sequence"], 3);
        Ok(page(2, 2, false))
    })
    .unwrap_err();
    assert_eq!(
        stale.downcast_ref::<Refused>().unwrap().0,
        ErrorCode::RevisionConflict
    );

    // Move the stored checkpoint to the preceding UTC day, preserving its integrity digest.
    let old = json!({"streamId":id,"sequence":3,"epoch":epoch-1});
    let sum = digest(&json!([key, old])).unwrap();
    home.conn
        .execute(
            "UPDATE coven_psyche_event_cursors_v1 SET epoch=?1,checksum=?2 WHERE adoption_key=?3",
            params![epoch - 1, sum, key],
        )
        .unwrap();
    let expired = events::poll(&home.conn, key, execution, 1, false, |_, _| {
        panic!("expired checkpoint reached host")
    })
    .unwrap_err();
    assert_eq!(
        expired.downcast_ref::<Refused>().unwrap().0,
        ErrorCode::CursorExpired
    );
    assert!(poll(true, page(0, 2, false), None).is_err());
    assert_eq!(
        poll(true, page(0, 3, false), None).unwrap()["checkpoint"]["epoch"],
        epoch
    );

    // Detect local corruption and schema drift before even invoking the pinned process.
    home.conn
        .execute(
            "UPDATE coven_psyche_event_cursors_v1 SET sequence=1 WHERE adoption_key=?1",
            [key],
        )
        .unwrap();
    assert!(
        events::poll(&home.conn, key, execution, 1, false, |_, _| panic!(
            "damaged checkpoint reached host"
        ))
        .is_err()
    );
    home.conn.execute_batch("CREATE TRIGGER corrupt_event_checkpoint AFTER INSERT ON coven_psyche_event_cursors_v1 BEGIN SELECT 1; END;").unwrap();
    assert!(
        events::poll(&home.conn, key, execution, 1, true, |_, _| panic!(
            "changed checkpoint schema reached host"
        ))
        .is_err()
    );
    assert!(
        read_receipt(&home.conn, home.path(), &initial["packet"], key)
            .unwrap()
            .is_none()
    );
}

#[test]
fn event_frame_preserves_duplicate_detection_and_byte_bound() {
    let vector: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/psyche-bridge/paired.json"
    ))
    .unwrap();
    let result = &vector["receipt"]["result"];
    let stream = json!({"producerInstance":result["producerInstance"],"executionId":result["executionId"],"invocationKey":result["invocationKey"],"attemptId":result["attemptId"],"requestDigest":result["requestDigest"]});
    assert_eq!(
        digest(&stream).unwrap(),
        "sha256:a4642f97bef3c49fc34240b5633808ba472dcec81becd93520f099e43e77a88c"
    );
    assert!(events::decode_frame(br#"{"status":"cursor_ahead","status":"not_found"}"#).is_err());
    let mut bytes = br#"{"status":"cursor_ahead"}"#.to_vec();
    bytes.resize(8192, b' ');
    assert!(events::decode_frame(&bytes).is_ok());
    bytes.push(b' ');
    assert!(events::decode_frame(&bytes).is_err());
}
