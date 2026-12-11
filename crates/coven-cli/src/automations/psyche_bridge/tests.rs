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
    fn host_protected_commitment_requires_original_producer_record_before_settlement() {
        let (home, _project) = setup();
        let result = run(request(KEY), &home.conn, home.path(), host).unwrap()["result"].clone();
        let outcome = run(
            settle_command(KEY, &result),
            &home.conn,
            home.path(),
            |home, packet, mode| {
                let mut response = host(home, packet, mode)?;
                response["protectedStepDigest"] = json!(format!("sha256:{}", "a".repeat(64)));
                Ok(response)
            },
        )
        .unwrap_err();
        assert_code(outcome, ErrorCode::AmbiguousRetryForbidden);
        let packet = required_packet(&home.conn, KEY).unwrap();
        assert!(read_receipt(&home.conn, home.path(), &packet, KEY)
            .unwrap()
            .is_none());
    }

    #[test]
    fn protected_parent_requires_original_project_workspace_and_familiar() {
        let (home, _project) = setup();
        run(request(KEY), &home.conn, home.path(), host).unwrap();
        let packet = required_packet(&home.conn, KEY).unwrap();
        let binding = &packet["executionBinding"];
        let (mut definition, _) = definition_at_revision(&home.conn, "digest", 1).unwrap();
        protected::parent_context(&home.conn, home.path(), binding, &definition).unwrap();
        let previous = definition.cwd.replace("/another-owner-project".to_owned());
        assert_code(
            protected::parent_context(&home.conn, home.path(), binding, &definition).unwrap_err(),
            ErrorCode::AuthorityRequired,
        );
        definition.cwd = previous;
        definition.familiar_id = Some("another-familiar".to_owned());
        assert_code(
            protected::parent_context(&home.conn, home.path(), binding, &definition).unwrap_err(),
            ErrorCode::AuthorityRequired,
        );
    }

    #[test]
    fn protected_proposal_reopens_without_a_dispatch_binding() {
        let (home, project) = setup();
        let owner = crate::automations::owner_grants::owner_principal_id(
            &home.conn,
            &Utc::now().millis_z(),
        )
        .unwrap();
        let mut def = digest_definition(project.path(), "ACTIVE");
        def["id"] = json!("propose");
        def["authority"] = json!({"actionType":"state.migrate","riskClass":"R3","capabilities":["state.mutate"],"scopes":[marker_scope(&owner,"propose")],"proposalSafe":true,"psycheRequest":{"profile":PROTECTED_PROFILE,"operation":"record-fixture-marker"}});
        let (_, created) = route_action_with_authority(
            json!({"action":"coven.automations.definition.create.v1","definition":def,"adoptionKey":"setup:propose:1"}),
            &home.conn,
            &NoopSessionRuntime,
            CommandAuthority::OwnerLocal,
        );
        assert!(created.accepted, "{:?}", created.reason);
        let cmd = json!({"action":"coven.automations.psyche.protected.prepare.v1","profile":PROTECTED_PROFILE,"automationId":"propose","expectedRevision":1,"adoptionKey":"draft:propose:1"});
        let proposal = protected::execute(&cmd, &home.conn).unwrap();
        assert_eq!(proposal["status"], "proposal_only");
        let reopened = crate::store::open_store(&home.path().join("coven.sqlite3")).unwrap();
        assert_eq!(protected::execute(&cmd, &reopened).unwrap(), proposal);
        let mut v2 = cmd.clone();
        v2["profile"] = json!(RECOVERABLE_PROFILE);
        assert!(protected::execute(&v2, &reopened).is_err());
        for action in ["lookup", "reconcile"] {
            let owner_read = json!({"action":format!("coven.automations.psyche.protected.{action}.v1"),"profile":RECOVERABLE_PROFILE,"adoptionKey":"draft:propose:1"});
            assert!(protected::execute(&owner_read, &reopened).is_err());
        }
        assert!(schema::generation(&reopened).unwrap() == schema::Generation::Protected);
        assert_eq!(protected::execute(&cmd, &reopened).unwrap(), proposal);
        let count = |table: &str| {
            reopened
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(count("familiar_bindings"), 0);
        assert_eq!(count("automation_psyche_invocations_v1"), 0);
        assert_eq!(count("automation_psyche_protected_identity_v1"), 1);
        // Inspect restored-row shapes in isolation without altering the immutable store.
        protected::check_proposal_row_shapes(&reopened, "draft:propose:1");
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

#[cfg(unix)]
mod pair_outcomes {
    use super::*;
    use crate::automations::contract::canonical_json::sha256_hex;

    const ORIGINAL: &str = "coven.psyche.two-lane-digest.v1";
    const OUTCOME: &str = "coven.psyche.two-lane-digest.v2";
    const EXECUTION: &str = "psyche-execution:01K6METTTA1HY0JWWPMAT8BPF8";
    const KEY: &str = "dispatch:pair:1";

    fn sha(text: &str) -> String {
        format!("sha256:{}", sha256_hex(text.as_bytes()))
    }

    fn enrollment() -> Value {
        json!({
            "digest": {"id": "worker:digest", "executableDigest": format!("sha256:{}", "1".repeat(64))},
            "verifier": {"id": "worker:verifier", "executableDigest": format!("sha256:{}", "2".repeat(64))}
        })
    }

    fn pair_request(profile: &str, expected: Option<&str>) -> Value {
        let mut request =
            json!({"profile": profile, "operation": "sha256-then-verify", "text": "public"});
        if let Some(expected) = expected {
            request["expectedDigest"] = json!(expected);
        }
        request
    }

    fn setup(request: Value) -> (Home, tempfile::TempDir) {
        let home = Home::new();
        home.register("register:pair:1");
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(INPUT), "public").unwrap();
        let mut definition = digest_definition(project.path(), "ACTIVE");
        definition["authority"]["psycheRequest"] = request;
        submit_definition(&home, definition);
        (home, project)
    }

    fn grants(invocation: &Value) -> [Value; 2] {
        [
            json!({
                "role": "digest", "enrollment": invocation["workerEnrollment"]["digest"],
                "capabilities": ["analysis.read"],
                "scopes": [{"kind": "filesystem", "root": "project", "path": INPUT, "access": "read", "recursive": false}]
            }),
            json!({
                "role": "verifier", "enrollment": invocation["workerEnrollment"]["verifier"],
                "capabilities": [], "scopes": []
            }),
        ]
    }

    /// What an honest installed pair retains for this packet. It is written out here
    /// independently of the producer's reader, which these tests check.
    fn aggregate(packet: &Value) -> Value {
        let invocation = &packet["invocation"];
        let profile = invocation["profile"].as_str().unwrap();
        let observed = sha(packet["request"]["text"].as_str().unwrap());
        let grants = grants(invocation);
        let assignment = |index: usize, dependency: Option<&str>| {
            digest(&json!({
                "profile": profile,
                "executionId": EXECUTION,
                "producerInstance": invocation["producerInstance"],
                "attemptId": invocation["attemptId"],
                "invocationKey": invocation["invocationKey"],
                "requestDigest": invocation["requestDigest"],
                "bindingDigest": invocation["bindingDigest"],
                "invocationDigest": invocation["integrity"]["value"],
                "worker": grants[index],
                "dependency": dependency
            }))
            .unwrap()
        };
        let entry = |fill: &str| format!("sha256:{}", fill.repeat(64));
        let mut result = json!({
            "producerInstance": invocation["producerInstance"],
            "invocationKey": invocation["invocationKey"],
            "attemptId": invocation["attemptId"],
            "requestDigest": invocation["requestDigest"],
            "executionId": EXECUTION,
            "outputDigest": observed
        });
        if profile == ORIGINAL {
            let first = json!({
                "role": "digest", "assignmentDigest": assignment(0, None),
                "outputDigest": observed, "entryDigest": entry("a")
            });
            let second = json!({
                "role": "verifier",
                "assignmentDigest": assignment(1, Some(&digest(&first).unwrap())),
                "outputDigest": observed, "predecessorDigest": observed, "entryDigest": entry("b")
            });
            result["profile"] = json!("psyche.automation.two-lane-result.v1");
            result["workers"] = json!([first, second]);
            return result;
        }
        let expected = packet["request"]["expectedDigest"].as_str().unwrap();
        let failed = expected != observed;
        let first = json!({
            "profile": "psyche.automation.worker-outcome.v1", "outcome": "succeeded",
            "role": "digest", "assignmentDigest": assignment(0, None),
            "outputDigest": observed, "entryDigest": entry("a")
        });
        let lane = assignment(1, Some(&digest(&first).unwrap()));
        let mut second = json!({
            "profile": "psyche.automation.worker-outcome.v1",
            "outcome": if failed { "failed" } else { "succeeded" },
            "role": "verifier", "assignmentDigest": lane,
            "predecessorDigest": observed, "entryDigest": entry("b")
        });
        if failed {
            second["failure"] = json!({
                "code": "expectation_mismatch", "expectedDigest": expected, "observedDigest": observed
            });
            result["failedDependency"] = json!({"role": "verifier", "assignmentDigest": lane});
        } else {
            second["outputDigest"] = json!(observed);
        }
        result["profile"] = json!("psyche.automation.two-lane-result.v2");
        result["outcome"] = second["outcome"].clone();
        result["workers"] = json!([first, second]);
        result
    }

    fn pair_host(home: &Path, packet: &Value, mode: HostOperation) -> Result<Value> {
        let file = home.join("observed");
        match mode {
            HostOperation::NegotiatePair(_) => {
                return Ok(json!({"workerEnrollment": enrollment()}));
            }
            HostOperation::Adopt(conn, delivery_started) => {
                let permit = recovery::commit_issuance(conn, home, packet, &fresh_host_nonce())?;
                recovery::deliver_issued(conn, home, packet, &permit, delivery_started, || {
                    let _entry = std::fs::File::create_new(&file)?;
                    std::fs::write(&file, serde_json::to_vec(&aggregate(packet))?)?;
                    Ok(())
                })?;
            }
            HostOperation::Lookup | HostOperation::Inspect => {}
            _ => panic!("a pair dispatch reached another host operation"),
        }
        let result: Value = serde_json::from_slice(&std::fs::read(file)?)?;
        if matches!(mode, HostOperation::Inspect) {
            return Ok(json!({"result": result, "receiptId": null}));
        }
        Ok(result)
    }

    /// Rewrites a failed aggregate into the internally consistent success it would be
    /// if the expectation had matched.
    fn forge_success(result: &mut Value) {
        let observed = result["outputDigest"].clone();
        result["outcome"] = json!("succeeded");
        result.as_object_mut().unwrap().remove("failedDependency");
        let verifier = result["workers"][1].as_object_mut().unwrap();
        verifier.remove("failure");
        verifier.insert("outcome".into(), json!("succeeded"));
        verifier.insert("outputDigest".into(), observed);
    }

    /// Rewrites a succeeded aggregate into a well-formed failure.
    fn forge_failure(result: &mut Value) {
        let observed = result["outputDigest"].clone();
        result["outcome"] = json!("failed");
        result["failedDependency"] = json!({
            "role": "verifier", "assignmentDigest": result["workers"][1]["assignmentDigest"]
        });
        let verifier = result["workers"][1].as_object_mut().unwrap();
        verifier.remove("outputDigest");
        verifier.insert("outcome".into(), json!("failed"));
        verifier.insert(
            "failure".into(),
            json!({"code": "expectation_mismatch", "expectedDigest": observed, "observedDigest": observed}),
        );
    }

    fn forge_original_outcome(result: &mut Value) {
        result["outcome"] = json!("succeeded");
    }

    fn forge_original_dependency(result: &mut Value) {
        result["failedDependency"] = json!({
            "role": "verifier", "assignmentDigest": result["workers"][1]["assignmentDigest"]
        });
    }

    type Forge = fn(&mut Value);

    /// A pair that retains and reports a changed aggregate, as a faulty one would. The
    /// producer's own recomputation is then the only check left.
    fn forging_host(change: Forge) -> impl Fn(&Path, &Value, HostOperation) -> Result<Value> {
        move |home, packet, mode| {
            let mut response = pair_host(home, packet, mode)?;
            match mode {
                HostOperation::Inspect => change(&mut response["result"]),
                HostOperation::Adopt(..) | HostOperation::Lookup => change(&mut response),
                _ => {}
            }
            Ok(response)
        }
    }

    fn dispatch(profile: &str) -> Command {
        command(json!({
            "action": "coven.automations.psyche.dispatch.v1", "profile": profile,
            "automationId": "digest", "expectedRevision": 1, "adoptionKey": KEY
        }))
    }

    fn settle(profile: &str, result: &Value) -> Command {
        command(json!({
            "action": "coven.automations.psyche.settle.v1", "profile": profile,
            "adoptionKey": KEY, "result": result
        }))
    }

    fn assert_code(error: anyhow::Error, code: ErrorCode) {
        assert_eq!(
            error.downcast_ref::<Refused>().map(|refused| refused.0),
            Some(code),
            "{error:#}"
        );
    }

    /// Attempt state and class, occurrence state, run status, and how many of each exist.
    fn durable(home: &Home) -> (String, Option<String>, String, String, [i64; 3]) {
        let one = |sql: &str| -> String { home.conn.query_row(sql, [], |row| row.get(0)).unwrap() };
        let count = |table: &str| -> i64 {
            home.conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        (
            one("SELECT state FROM automation_attempts"),
            home.conn
                .query_row("SELECT failure_class FROM automation_attempts", [], |row| {
                    row.get(0)
                })
                .unwrap(),
            one("SELECT state FROM automation_occurrences"),
            one("SELECT status FROM automation_runs"),
            [
                count("automation_attempts"),
                count("automation_occurrences"),
                count("automation_runs"),
            ],
        )
    }

    fn live() -> (String, Option<String>, String, String, [i64; 3]) {
        (
            "started".into(),
            None,
            "running".into(),
            "running".into(),
            [1, 1, 1],
        )
    }

    fn settled(state: &str) -> (String, Option<String>, String, String, [i64; 3]) {
        (state.into(), None, state.into(), state.into(), [1, 1, 1])
    }

    fn no_receipt(home: &Home) {
        let packet = required_packet(&home.conn, KEY).unwrap();
        assert!(read_receipt(&home.conn, home.path(), &packet, KEY)
            .unwrap()
            .is_none());
    }

    #[test]
    fn authenticated_verifier_failure_settles_failed_on_the_original_attempt() {
        let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("another input"))));
        let negotiated = std::cell::RefCell::new(Vec::new());
        let run_command = |cmd| {
            run(cmd, &home.conn, home.path(), |home, packet, mode| {
                if let HostOperation::NegotiatePair(profile) = mode {
                    negotiated.borrow_mut().push(profile.to_owned());
                }
                pair_host(home, packet, mode)
            })
        };
        let initial = run_command(dispatch(OUTCOME)).unwrap();
        let (packet, result) = (&initial["packet"], &initial["result"]);
        assert_eq!(packet["invocation"]["profile"], OUTCOME);
        assert_eq!(packet["invocation"]["workerEnrollment"], enrollment());
        let runtime = &packet["executionBinding"]["runtime"];
        assert_eq!(runtime["descriptorVersion"], "sha256-then-verify.2");
        assert_eq!(
            packet["executionBinding"]["capabilities"]["granted"],
            json!(["analysis.read"])
        );
        // The retained successful sibling and the failed dependency are both present.
        assert_eq!(result["outcome"], "failed");
        assert_eq!(result["workers"][0]["outcome"], "succeeded");
        assert_eq!(result["workers"][1]["outcome"], "failed");
        assert_eq!(
            result["failedDependency"],
            json!({"role": "verifier", "assignmentDigest": result["workers"][1]["assignmentDigest"]})
        );
        assert_eq!(run_command(dispatch(OUTCOME)).unwrap(), initial);
        assert_eq!(durable(&home), live());

        // A result that is not the recomputed aggregate cannot settle the attempt.
        let mut succeeded = result.clone();
        forge_success(&mut succeeded);
        let mut crossed_dependency = result.clone();
        crossed_dependency["failedDependency"]["assignmentDigest"] =
            result["workers"][0]["assignmentDigest"].clone();
        let mut crossed_assignment = result.clone();
        crossed_assignment["workers"][1]["assignmentDigest"] = json!(sha("another lane"));
        crossed_assignment["failedDependency"]["assignmentDigest"] = json!(sha("another lane"));
        let mut other_expectation = result.clone();
        other_expectation["workers"][1]["failure"]["expectedDigest"] = json!(sha("public"));
        let mut other_code = result.clone();
        other_code["workers"][1]["failure"]["code"] = json!("worker_error");
        let mut missing_sibling = result.clone();
        missing_sibling["workers"] = json!([result["workers"][1]]);
        let mut original_shape = result.clone();
        original_shape["profile"] = json!("psyche.automation.two-lane-result.v1");
        let mut unknown_member = result.clone();
        unknown_member["retry"] = json!(true);
        for (name, changed) in [
            ("succeeded", succeeded),
            ("crossed dependency", crossed_dependency),
            ("crossed assignment", crossed_assignment),
            ("other expectation", other_expectation),
            ("other code", other_code),
            ("missing sibling", missing_sibling),
            ("original shape", original_shape),
            ("unknown member", unknown_member),
        ] {
            assert!(run_command(settle(OUTCOME, &changed)).is_err(), "{name}");
            assert_eq!(durable(&home), live(), "{name}");
            no_receipt(&home);
        }
        // The retained result belongs to its own profile's command only.
        assert_code(
            run_command(settle(ORIGINAL, result)).unwrap_err(),
            ErrorCode::AdoptionReplayMismatch,
        );

        let receipt = run_command(settle(OUTCOME, result)).unwrap();
        assert_eq!(
            receipt["baseReceipt"]["outcome"],
            json!({
                "disposition": "failed",
                "partialFailures": [
                    {"step": "verifier", "reason": "expectation_mismatch", "recovered": false}
                ],
                "recoveryDisposition": "not_required"
            })
        );
        assert_eq!(receipt["result"], *result);
        assert_eq!(
            receipt["baseReceipt"]["resultDigest"]["value"],
            digest(result).unwrap()[7..]
        );
        assert_eq!(
            receipt["baseReceipt"]["attemptId"],
            packet["invocation"]["attemptId"]
        );
        assert_eq!(durable(&home), settled("failed"));

        // The failure is terminal. Replays return the same evidence and open nothing.
        assert_eq!(run_command(settle(OUTCOME, result)).unwrap(), receipt);
        assert_eq!(run_command(dispatch(OUTCOME)).unwrap(), initial);
        let reopened = run_command(command(json!({
            "action": "coven.automations.psyche.lookup.v1", "profile": OUTCOME, "adoptionKey": KEY
        })))
        .unwrap();
        assert_eq!(reopened["receipt"], receipt);
        assert_eq!(durable(&home), settled("failed"));
        // The host was asked for exactly this profile, once, before the reservation.
        assert_eq!(*negotiated.borrow(), [OUTCOME]);
    }

    #[test]
    fn matching_expectation_settles_succeeded_and_refuses_a_failed_result() {
        let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("public"))));
        let run_command = |cmd| run(cmd, &home.conn, home.path(), pair_host);
        let initial = run_command(dispatch(OUTCOME)).unwrap();
        let result = &initial["result"];
        assert_eq!(result["outcome"], "succeeded");
        assert!(result.get("failedDependency").is_none());

        let mut failed = result.clone();
        forge_failure(&mut failed);
        assert!(run_command(settle(OUTCOME, &failed)).is_err());
        assert_eq!(durable(&home), live());
        no_receipt(&home);

        let receipt = run_command(settle(OUTCOME, result)).unwrap();
        assert_eq!(
            receipt["baseReceipt"]["outcome"],
            json!({"disposition": "succeeded", "recoveryDisposition": "not_required"})
        );
        assert_eq!(durable(&home), settled("succeeded"));
    }

    #[test]
    fn a_pair_cannot_assert_an_outcome_the_signed_request_does_not_imply() {
        let mismatch = sha("another input");
        let matching = sha("public");
        let cases: [(&str, Value, &str, Forge); 4] = [
            (
                "success for a mismatch",
                pair_request(OUTCOME, Some(&mismatch)),
                OUTCOME,
                forge_success,
            ),
            (
                "failure for a match",
                pair_request(OUTCOME, Some(&matching)),
                OUTCOME,
                forge_failure,
            ),
            (
                "outcome on the original pair",
                pair_request(ORIGINAL, None),
                ORIGINAL,
                forge_original_outcome,
            ),
            (
                "failed dependency on the original pair",
                pair_request(ORIGINAL, None),
                ORIGINAL,
                forge_original_dependency,
            ),
        ];
        for (name, request, profile, forge) in cases {
            let (home, _project) = setup(request);
            let host = forging_host(forge);
            // The pair was entered and reports a result. The producer still refuses it,
            // so the attempt stays open and unsettled rather than failed or succeeded.
            for _ in 0..2 {
                assert_code(
                    run(dispatch(profile), &home.conn, home.path(), &host).unwrap_err(),
                    ErrorCode::AdoptionReplayMismatch,
                );
            }
            let packet = required_packet(&home.conn, KEY).unwrap();
            let mut forged = aggregate(&packet);
            forge(&mut forged);
            assert_code(
                run(settle(profile, &forged), &home.conn, home.path(), &host).unwrap_err(),
                ErrorCode::AdoptionReplayMismatch,
            );
            assert_eq!(durable(&home), live(), "{name}");
            no_receipt(&home);
        }
    }

    #[test]
    fn each_pair_profile_needs_its_own_definition_command_and_enrollment() {
        fn untouched(_: &Path, _: &Value, _: HostOperation) -> Result<Value> {
            panic!("a refused profile reached the host")
        }
        let none = |home: &Home| {
            for table in [
                "automation_attempts",
                "automation_occurrences",
                "automation_runs",
            ] {
                let count: i64 = home
                    .conn
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(count, 0, "{table}");
            }
        };
        let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("another input"))));
        for command in [dispatch(ORIGINAL), request(KEY)] {
            assert_code(
                run(command, &home.conn, home.path(), untouched).unwrap_err(),
                ErrorCode::CapabilityUnsupported,
            );
        }
        // A host with no enrollment for this profile admits nothing.
        for advertised in [json!({}), json!({"workerEnrollment": null})] {
            let outcome = run(dispatch(OUTCOME), &home.conn, home.path(), |_, _, mode| {
                assert!(matches!(mode, HostOperation::NegotiatePair(OUTCOME)));
                Ok(advertised.clone())
            });
            assert_code(outcome.unwrap_err(), ErrorCode::CapabilityUnsupported);
        }
        none(&home);

        let (home, _project) = setup(pair_request(ORIGINAL, None));
        assert_code(
            run(dispatch(OUTCOME), &home.conn, home.path(), untouched).unwrap_err(),
            ErrorCode::CapabilityUnsupported,
        );
        none(&home);
    }

    #[test]
    fn a_definition_carries_an_expectation_only_under_the_outcome_profile() {
        let home = Home::new();
        home.register("register:pair:1");
        let project = tempfile::tempdir().unwrap();
        let uppercase = sha("public").to_uppercase();
        for (index, invalid) in [
            pair_request(OUTCOME, None),
            pair_request(OUTCOME, Some("sha256:abc")),
            pair_request(OUTCOME, Some(&uppercase)),
            pair_request(ORIGINAL, Some(&sha("public"))),
            json!({"profile": OUTCOME, "operation": "sha256-then-verify", "text": "public", "expectedDigest": null}),
            json!({"profile": "coven.psyche.two-lane-digest.v3", "operation": "sha256-then-verify", "text": "public", "expectedDigest": sha("public")}),
            json!({"operation": "sha256", "text": "public", "expectedDigest": sha("public")}),
        ]
        .into_iter()
        .enumerate()
        {
            let mut definition = digest_definition(project.path(), "ACTIVE");
            definition["authority"]["psycheRequest"] = invalid;
            let (_, outcome) = route_action_with_authority(
                json!({
                    "action": "coven.automations.definition.create.v1",
                    "definition": definition,
                    "adoptionKey": format!("setup:rejected-outcome:{index}")
                }),
                &home.conn,
                &NoopSessionRuntime,
                CommandAuthority::OwnerLocal,
            );
            assert!(!outcome.accepted, "invalid outcome request {index} was stored");
        }
    }

    #[test]
    fn incomplete_pair_evidence_stays_unsettled_and_is_never_redispatched() {
        let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("another input"))));
        let entries = std::cell::Cell::new(0_u32);
        // The pair was entered once and no result was ever retained.
        let lost = |home: &Path, packet: &Value, mode: HostOperation| -> Result<Value> {
            match mode {
                HostOperation::NegotiatePair(_) => Ok(json!({"workerEnrollment": enrollment()})),
                HostOperation::Adopt(conn, delivery_started) => {
                    let permit =
                        recovery::commit_issuance(conn, home, packet, &fresh_host_nonce())?;
                    recovery::deliver_issued(
                        conn,
                        home,
                        packet,
                        &permit,
                        delivery_started,
                        || {
                            entries.set(entries.get() + 1);
                            Ok(())
                        },
                    )?;
                    anyhow::bail!("the worker exited without a valid outcome")
                }
                HostOperation::Lookup | HostOperation::Inspect => {
                    Err(host::LookupFailure::Indeterminate.into())
                }
                _ => panic!("unexpected host operation"),
            }
        };
        for _ in 0..2 {
            assert_code(
                run(dispatch(OUTCOME), &home.conn, home.path(), lost).unwrap_err(),
                ErrorCode::IllegalTransition,
            );
            assert_eq!(entries.get(), 1);
            assert_eq!(durable(&home), live());
        }
        // The caller cannot settle from a result the host never retained, even one that
        // is exactly what an honest pair would have produced.
        let packet = required_packet(&home.conn, KEY).unwrap();
        let claimed = aggregate(&packet);
        assert_code(
            run(settle(OUTCOME, &claimed), &home.conn, home.path(), lost).unwrap_err(),
            ErrorCode::IllegalTransition,
        );
        // Nor from a retained result that differs from the one presented.
        let crossed = |_: &Path, packet: &Value, mode: HostOperation| -> Result<Value> {
            assert!(matches!(mode, HostOperation::Inspect));
            let mut other = aggregate(packet);
            other["workers"][0]["entryDigest"] = json!(sha("another entry"));
            Ok(json!({"result": other, "receiptId": null}))
        };
        assert!(run(settle(OUTCOME, &claimed), &home.conn, home.path(), crossed).is_err());
        assert_eq!(entries.get(), 1);
        assert_eq!(durable(&home), live());
        no_receipt(&home);
    }

    #[test]
    fn original_pair_descriptor_result_and_settlement_are_unchanged() {
        let (home, _project) = setup(pair_request(ORIGINAL, None));
        let run_command = |cmd| {
            run(cmd, &home.conn, home.path(), |home, packet, mode| {
                if let HostOperation::NegotiatePair(profile) = mode {
                    assert_eq!(profile, ORIGINAL);
                }
                pair_host(home, packet, mode)
            })
        };
        let initial = run_command(dispatch(ORIGINAL)).unwrap();
        let (packet, result) = (&initial["packet"], &initial["result"]);
        let invocation = &packet["invocation"];
        let [first, second] = grants(invocation);
        let descriptor = json!({
            "profile": ORIGINAL, "runtime": "psyche", "operation": "sha256-then-verify",
            "maxTextBytes": 4096, "workers": [first, second]
        });
        let runtime = &packet["executionBinding"]["runtime"];
        assert_eq!(runtime["descriptorVersion"], "sha256-then-verify.1");
        assert_eq!(
            runtime["descriptorDigest"]["value"],
            digest(&descriptor).unwrap()[7..]
        );
        assert_eq!(invocation["profile"], ORIGINAL);
        // The optional expectation is absent from the original signed request.
        assert_eq!(packet["request"], pair_request(ORIGINAL, None));
        assert_eq!(
            invocation["requestDigest"],
            digest(&pair_request(ORIGINAL, None)).unwrap()
        );
        assert_eq!(*result, aggregate(packet));
        assert!(result.get("outcome").is_none());

        let mut versioned = result.clone();
        versioned["outcome"] = json!("succeeded");
        assert!(run_command(settle(ORIGINAL, &versioned)).is_err());
        assert_eq!(durable(&home), live());

        let receipt = run_command(settle(ORIGINAL, result)).unwrap();
        assert_eq!(
            receipt["baseReceipt"]["outcome"],
            json!({"disposition": "succeeded", "recoveryDisposition": "not_required"})
        );
        assert_eq!(durable(&home), settled("succeeded"));
    }

    mod role_catalog {
        use super::*;

        const ROLE: &str = "coven.psyche.role-catalog.v1";
        const RESULT: &str = "psyche.automation.role-catalog-result.v1";
        const CATALOG: &str =
            "sha256:82a3236df417fa7dfa109838c7af48ceebe76aaa0528361a09f32b40e637e19e";

        fn advertised(restriction: &str) -> Value {
            json!({
                "catalogDigest": CATALOG,
                "workers": [
                    {"role": "digest", "id": "worker:digest",
                     "executableDigest": format!("sha256:{}", "1".repeat(64)),
                     "familiarRestriction": restriction},
                    {"role": "verifier", "id": "worker:verifier",
                     "executableDigest": format!("sha256:{}", "2".repeat(64)),
                     "familiarRestriction": restriction}
                ]
            })
        }

        fn request() -> Value {
            json!({"profile": ROLE, "operation": "sha256-then-verify", "text": "public", "catalogDigest": CATALOG})
        }

        fn setup(restrictions: Option<Value>) -> (Home, tempfile::TempDir) {
            let home = Home::new();
            home.register("register:pair:1");
            let project = tempfile::tempdir().unwrap();
            std::fs::write(project.path().join(INPUT), "public").unwrap();
            let mut definition = digest_definition(project.path(), "ACTIVE");
            definition["authority"]["psycheRequest"] = request();
            if let Some(restrictions) = restrictions {
                definition["authority"]["psycheFamiliarRestrictions"] = restrictions;
            }
            submit_definition(&home, definition);
            (home, project)
        }

        fn declared() -> Option<Value> {
            Some(json!({"digest": "unrestricted", "verifier": "unrestricted"}))
        }

        /// The installed Psyche advertising its owner's enrollment, which names a
        /// restriction Coven must not copy.
        fn host(home: &Path, packet: &Value, mode: HostOperation) -> Result<Value> {
            if let HostOperation::NegotiatePair(profile) = mode {
                assert_eq!(profile, ROLE);
                return Ok(json!({
                    "workerEnrollment": advertised("owner-advertised"),
                    "supportedCatalogs": [CATALOG]
                }));
            }
            role_host(home, packet, mode)
        }

        fn role_host(home: &Path, packet: &Value, mode: HostOperation) -> Result<Value> {
            let file = home.join("observed");
            match mode {
                HostOperation::Adopt(conn, delivery_started) => {
                    let permit =
                        recovery::commit_issuance(conn, home, packet, &fresh_host_nonce())?;
                    recovery::deliver_issued(
                        conn,
                        home,
                        packet,
                        &permit,
                        delivery_started,
                        || {
                            let _entry = std::fs::File::create_new(&file)?;
                            std::fs::write(&file, serde_json::to_vec(&role_aggregate(packet))?)?;
                            Ok(())
                        },
                    )?;
                }
                HostOperation::Lookup | HostOperation::Inspect => {}
                _ => panic!("a role-catalog dispatch reached another host operation"),
            }
            let result: Value = serde_json::from_slice(&std::fs::read(file)?)?;
            if matches!(mode, HostOperation::Inspect) {
                return Ok(json!({"result": result, "receiptId": null}));
            }
            Ok(result)
        }

        /// Catalog v1's admitted set for the signed enrollment, written out from
        /// Psyche's pins independently of the producer.
        fn admitted(invocation: &Value) -> String {
            let id = |index: usize| invocation["workerEnrollment"]["workers"][index]["id"].clone();
            digest(&json!({
                "schema_version": "psyche.experimental.role_assignment.v1",
                "catalog_digest": CATALOG,
                "assignments": [
                    {"role": "digest", "role_version": 1,
                     "role_digest": "sha256:6028e104728f4943b004dc188c2aedee94fceb7172549c15b9c752cfcb4bf14a",
                     "enrollment": id(0),
                     "effective_grant": {"capabilities": ["analysis.read"], "scope": "signed_input_read"}},
                    {"role": "verifier", "role_version": 1,
                     "role_digest": "sha256:0bfd6d8eb3745125129d2ef983a9eae9b025c3327802e5207cf6433017ebab32",
                     "enrollment": id(1),
                     "effective_grant": {"capabilities": [], "scope": "none"}}
                ]
            }))
            .unwrap()
        }

        fn lanes(invocation: &Value) -> [Value; 2] {
            let enrollment = |index: usize| {
                let worker = &invocation["workerEnrollment"]["workers"][index];
                json!({"id": worker["id"], "executableDigest": worker["executableDigest"]})
            };
            [
                json!({
                    "role": "digest", "enrollment": enrollment(0),
                    "capabilities": ["analysis.read"],
                    "scopes": [{"kind": "filesystem", "root": "project", "path": INPUT, "access": "read", "recursive": false}]
                }),
                json!({"role": "verifier", "enrollment": enrollment(1), "capabilities": [], "scopes": []}),
            ]
        }

        /// What an honest installed Psyche retains for a role-catalog packet.
        fn role_aggregate(packet: &Value) -> Value {
            let invocation = &packet["invocation"];
            let observed = sha(packet["request"]["text"].as_str().unwrap());
            let lanes = lanes(invocation);
            let admitted = admitted(invocation);
            let assignment = |index: usize, dependency: Option<&str>| {
                digest(&json!({
                    "profile": ROLE,
                    "executionId": EXECUTION,
                    "producerInstance": invocation["producerInstance"],
                    "attemptId": invocation["attemptId"],
                    "invocationKey": invocation["invocationKey"],
                    "requestDigest": invocation["requestDigest"],
                    "bindingDigest": invocation["bindingDigest"],
                    "invocationDigest": invocation["integrity"]["value"],
                    "worker": lanes[index],
                    "dependency": dependency,
                    "catalogDigest": CATALOG,
                    "admittedDigest": admitted
                }))
                .unwrap()
            };
            let entry = |fill: &str| format!("sha256:{}", fill.repeat(64));
            let first = json!({
                "role": "digest", "assignmentDigest": assignment(0, None),
                "outputDigest": observed, "entryDigest": entry("a")
            });
            let second = json!({
                "role": "verifier",
                "assignmentDigest": assignment(1, Some(&digest(&first).unwrap())),
                "outputDigest": observed, "predecessorDigest": observed, "entryDigest": entry("b")
            });
            json!({
                "profile": RESULT,
                "producerInstance": invocation["producerInstance"],
                "invocationKey": invocation["invocationKey"],
                "attemptId": invocation["attemptId"],
                "requestDigest": invocation["requestDigest"],
                "executionId": EXECUTION,
                "outputDigest": observed,
                "catalogDigest": CATALOG,
                "admittedDigest": admitted,
                "workers": [first, second]
            })
        }

        #[test]
        fn coven_signs_the_declared_enrollment_and_settles_a_recomputed_result() {
            let (home, _project) = setup(declared());
            let run_command = |cmd| run(cmd, &home.conn, home.path(), host);
            let initial = run_command(dispatch(ROLE)).unwrap();
            let (packet, result) = (&initial["packet"], &initial["result"]);
            let invocation = &packet["invocation"];
            assert_eq!(invocation["profile"], ROLE);
            assert_eq!(packet["request"], request());
            assert_eq!(invocation["requestDigest"], digest(&request()).unwrap());
            // The owner's advertised workers, with the definition's restriction.
            assert_eq!(invocation["workerEnrollment"], advertised("unrestricted"));
            let [first, second] = lanes(invocation);
            let descriptor = json!({
                "profile": ROLE, "runtime": "psyche", "operation": "sha256-then-verify",
                "maxTextBytes": 4096, "catalogDigest": CATALOG, "workers": [first, second]
            });
            let runtime = &packet["executionBinding"]["runtime"];
            assert_eq!(runtime["descriptorVersion"], "role-catalog.1");
            assert_eq!(
                runtime["descriptorDigest"]["value"],
                digest(&descriptor).unwrap()[7..]
            );
            assert_eq!(*result, role_aggregate(packet));

            let receipt = run_command(settle(ROLE, result)).unwrap();
            assert_eq!(
                receipt["baseReceipt"]["outcome"],
                json!({"disposition": "succeeded", "recoveryDisposition": "not_required"})
            );
            assert_eq!(durable(&home), settled("succeeded"));
        }

        fn forged(change: Forge) -> impl Fn(&Path, &Value, HostOperation) -> Result<Value> {
            move |home, packet, mode| {
                let mut response = host(home, packet, mode)?;
                match mode {
                    HostOperation::Inspect => change(&mut response["result"]),
                    HostOperation::Adopt(..) | HostOperation::Lookup => change(&mut response),
                    _ => {}
                }
                Ok(response)
            }
        }

        #[test]
        fn a_result_that_differs_from_coven_s_recomputation_never_settles() {
            let cases: [(&str, Forge); 9] = [
                ("another admitted set", |r| {
                    r["admittedDigest"] = json!(format!("sha256:{}", "c".repeat(64)))
                }),
                ("another catalog", |r| {
                    r["catalogDigest"] = json!(format!("sha256:{}", "c".repeat(64)))
                }),
                ("no admitted set", |r| {
                    r.as_object_mut().unwrap().remove("admittedDigest");
                }),
                ("no catalog", |r| {
                    r.as_object_mut().unwrap().remove("catalogDigest");
                }),
                ("the two-lane result profile", |r| {
                    r["profile"] = json!("psyche.automation.two-lane-result.v1")
                }),
                ("an outcome", |r| r["outcome"] = json!("succeeded")),
                ("a failed dependency", |r| {
                    r["failedDependency"] = json!({"role": "verifier"})
                }),
                ("another digest assignment", |r| {
                    r["workers"][0]["assignmentDigest"] =
                        json!(format!("sha256:{}", "d".repeat(64)))
                }),
                ("a dropped verifier", |r| {
                    r["workers"].as_array_mut().unwrap().pop();
                }),
            ];
            for (name, change) in cases {
                let (home, _project) = setup(declared());
                let host = forged(change);
                for _ in 0..2 {
                    assert_code(
                        run(dispatch(ROLE), &home.conn, home.path(), &host).unwrap_err(),
                        ErrorCode::AdoptionReplayMismatch,
                    );
                }
                let packet = required_packet(&home.conn, KEY).unwrap();
                let mut result = role_aggregate(&packet);
                change(&mut result);
                assert_code(
                    run(settle(ROLE, &result), &home.conn, home.path(), &host).unwrap_err(),
                    ErrorCode::AdoptionReplayMismatch,
                );
                assert_eq!(durable(&home), live(), "{name}");
                no_receipt(&home);
            }
        }

        #[test]
        fn an_undeclared_restriction_is_never_signed_and_no_result_settles() {
            let (home, _project) = setup(None);
            for _ in 0..2 {
                assert_code(
                    run(dispatch(ROLE), &home.conn, home.path(), host).unwrap_err(),
                    ErrorCode::AdoptionReplayMismatch,
                );
            }
            let packet = required_packet(&home.conn, KEY).unwrap();
            for worker in packet["invocation"]["workerEnrollment"]["workers"]
                .as_array()
                .unwrap()
            {
                assert!(worker.get("familiarRestriction").is_none(), "{worker}");
            }
            // Even a result Psyche could only have made by admitting the enrollment
            // anyway is refused: without the admitted restriction there is no admitted set.
            assert_code(
                run(
                    settle(ROLE, &role_aggregate(&packet)),
                    &home.conn,
                    home.path(),
                    host,
                )
                .unwrap_err(),
                ErrorCode::AdoptionReplayMismatch,
            );
            assert_eq!(durable(&home), live());
            no_receipt(&home);
        }

        #[test]
        fn a_host_without_a_catalog_v1_role_enrollment_is_refused_before_any_attempt() {
            let adverts = [
                json!({"workerEnrollment": advertised("unrestricted")}),
                json!({"workerEnrollment": advertised("unrestricted"), "supportedCatalogs": []}),
                json!({"workerEnrollment": enrollment(), "supportedCatalogs": [CATALOG]}),
                json!({"workerEnrollment": {"catalogDigest": format!("sha256:{}", "c".repeat(64)), "workers": advertised("unrestricted")["workers"]}, "supportedCatalogs": [CATALOG]}),
            ];
            for advert in adverts {
                let (home, _project) = setup(declared());
                let refusing = |_: &Path, _: &Value, mode: HostOperation| -> Result<Value> {
                    match mode {
                        HostOperation::NegotiatePair(_) => Ok(advert.clone()),
                        _ => panic!("no attempt may reach the host"),
                    }
                };
                assert_code(
                    run(dispatch(ROLE), &home.conn, home.path(), refusing).unwrap_err(),
                    ErrorCode::CapabilityUnsupported,
                );
                let attempts: i64 = home
                    .conn
                    .query_row("SELECT count(*) FROM automation_attempts", [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(attempts, 0, "{advert}");
            }
        }

        #[test]
        fn a_two_lane_result_never_carries_the_role_catalog_commitments() {
            fn catalogued(result: &mut Value) {
                result["catalogDigest"] = json!(CATALOG);
            }
            fn admitted_only(result: &mut Value) {
                result["admittedDigest"] = json!(format!("sha256:{}", "c".repeat(64)));
            }
            for change in [catalogued as Forge, admitted_only] {
                let (home, _project) = super::setup(pair_request(ORIGINAL, None));
                let host = forging_host(change);
                assert_code(
                    run(dispatch(ORIGINAL), &home.conn, home.path(), &host).unwrap_err(),
                    ErrorCode::AdoptionReplayMismatch,
                );
                assert_eq!(durable(&home), live());
                no_receipt(&home);
            }
        }

        #[test]
        fn only_a_role_catalog_definition_declares_catalog_v1_restrictions() {
            for (request, restrictions) in [
                (pair_request(ORIGINAL, None), declared().unwrap()),
                (request(), json!({"reviewer": "unrestricted"})),
                (request(), json!({})),
                (request(), json!({"digest": ""})),
                (request(), json!({"digest": "un restricted"})),
            ] {
                let home = Home::new();
                let project = tempfile::tempdir().unwrap();
                let mut definition = digest_definition(project.path(), "ACTIVE");
                definition["authority"]["psycheRequest"] = request;
                definition["authority"]["psycheFamiliarRestrictions"] = restrictions.clone();
                let (_, refused) = route_action_with_authority(
                    json!({"action": "coven.automations.definition.create.v1", "definition": definition, "adoptionKey": "setup:digest:1"}),
                    &home.conn,
                    &NoopSessionRuntime,
                    CommandAuthority::OwnerLocal,
                );
                assert!(!refused.accepted, "{restrictions}");
            }
        }
    }
}
