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
fn host(home: &Path, p: &Value, mode: HostOperation) -> Result<Value> {
    let file = home.join("observed");
    if matches!(mode, HostOperation::Negotiate) {
        return Ok(Value::Null);
    }
    if matches!(mode, HostOperation::Adopt(_)) {
        let _entry = std::fs::File::create_new(&file)?;
        std::fs::write(
            &file,
            serde_json::to_vec(&json!({
                "profile":"psyche.automation.result.v1","attemptId":p["invocation"]["attemptId"],"invocationKey":p["invocation"]["invocationKey"],
                "producerInstance":p["invocation"]["producerInstance"],"requestDigest":p["invocation"]["requestDigest"],"executionId":"psyche-execution:01K6METTTA1HY0JWWPMAT8BPF8",
                "outputDigest":format!("sha256:{}",super::super::contract::canonical_json::sha256_hex(p["request"]["text"].as_str().unwrap().as_bytes()))
            }))?,
        )?;
    }
    Ok(serde_json::from_slice(&std::fs::read(file)?)?)
}
fn create(home: &Home, project: &Path, status: &str) {
    let def = json!({"schemaVersion":1,"id":"digest","name":"digest","status":status,"rrule":"FREQ=DAILY;BYHOUR=9","timezone":"utc","misfire":"latest","overlap":"forbid","timeoutMinutes":5,"runtime":"psyche","familiarId":"sage","cwd":project,"prompt":"Hash the bounded public input.","authority":{"actionType":"analysis.read","riskClass":"R0","capabilities":["analysis.read"],"scopes":[{"kind":"filesystem","root":"project","path":INPUT,"access":"read","recursive":false}],"proposalSafe":false,"psycheRequest":{"operation":"sha256","text":"public"}}});
    let (_, r) = route_action_with_authority(
        json!({"action":"coven.automations.definition.create.v1","definition":def,"adoptionKey":"setup:digest:1"}),
        &home.conn,
        &NoopSessionRuntime,
        CommandAuthority::OwnerLocal,
    );
    assert!(r.accepted, "{:?}", r.reason);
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
        descriptor_digest()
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
        ensure!(matches!(mode, HostOperation::Adopt(_)), "unexpected lookup");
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
        reserve(&home.conn, home.path(), "dispatch:withheld:1", "digest", 1)
    })
    .unwrap();
    let nonce = "ab".repeat(32);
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
        assert!(host_admission(&tx, home.path(), &packet, "wrong").is_err());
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
        reserve(&home.conn, home.path(), key, "digest", 1)?;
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
