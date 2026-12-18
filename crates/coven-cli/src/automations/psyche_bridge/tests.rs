use super::*;
use crate::timestamp::UtcTime;
use crate::{
    api::NoopSessionRuntime, control_plane::route_action_with_authority,
    familiar_ledger::tests::Home,
};

#[test]
fn mission_inspection_distinguishes_pending_verification_from_inconsistent_evidence() {
    let result = json!({"executionId": "execution-1", "report": "original"});
    let receipt = json!({"baseReceipt": {"receiptId": "r1"}, "result": result});
    let pending = json!({"receiptId": null, "result": result});
    let verified = json!({"receiptId": "r1", "result": result});
    check_mission_receipt(Some("r1"), &receipt, &verified).unwrap();
    let error = check_mission_receipt(Some("r1"), &receipt, &pending).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Refused>(),
        Some(Refused(ErrorCode::IllegalTransition, _))
    ));

    for (attempt_id, checked) in [
        (None, pending.clone()),
        (Some("other"), pending),
        (Some("r1"), json!({"result": result})),
        (Some("r1"), json!({"receiptId": "other", "result": result})),
        (
            Some("r1"),
            json!({"receiptId": null, "result": {"report": "changed"}}),
        ),
        (
            Some("r1"),
            json!({"receiptId": "r1", "result": {"report": "changed"}}),
        ),
    ] {
        let error = check_mission_receipt(attempt_id, &receipt, &checked).unwrap_err();
        assert!(error.downcast_ref::<Refused>().is_none());
    }
}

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

#[cfg(unix)]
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
        UtcTime::now(),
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

#[cfg(unix)]
#[test]
fn protected_consent_contention_preserves_uncertainty() {
    let home = Home::new();
    let conn = &home.conn;
    authority_keys::ensure_role_keys(conn, home.path(), UtcTime::now()).unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let blocker = Connection::open(crate::api::store_path(home.path())).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let before = conn.total_changes();
    let cause = authority_keys::ensure_role_keys(conn, home.path(), UtcTime::now()).unwrap_err();
    assert_eq!(
        cause
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code),
        Some(rusqlite::ErrorCode::DatabaseBusy)
    );
    let decision = |action: &str| {
        json!({
            "action":format!("coven.automations.psyche.protected.{action}.v1"),
            "profile":RECOVERABLE_PROFILE, "adoptionKey":"draft:propose:1",
            "approvalRef":"approval", "scopeDigest":"scope", "attemptId":"attempt"
        })
    };
    for action in ["withdraw", "approve", "expire"] {
        let payload = decision(action);
        assert_eq!(
            execute(&payload, conn, CommandAuthority::Unauthenticated)
                .unwrap_err()
                .code(),
            ErrorCode::AuthorityRequired
        );
        let refusal = execute(&payload, conn, CommandAuthority::OwnerLocal).unwrap_err();
        assert_eq!(refusal.code(), ErrorCode::AmbiguousRetryForbidden);
        assert_eq!(refusal.http_status(), 422);
        assert!(!refusal.retryable);
    }
    let lookup = json!({"action":"coven.automations.psyche.protected.lookup.v1",
        "profile":RECOVERABLE_PROFILE, "adoptionKey":"draft:propose:1"});
    assert_eq!(
        execute(&lookup, conn, CommandAuthority::OwnerLocal)
            .unwrap_err()
            .code(),
        ErrorCode::Internal
    );
    assert_eq!(conn.total_changes(), before);
    blocker.execute_batch("ROLLBACK").unwrap();
    conn.execute_batch("PRAGMA query_only = ON").unwrap();
    assert_eq!(
        execute(&decision("withdraw"), conn, CommandAuthority::OwnerLocal)
            .unwrap_err()
            .code(),
        ErrorCode::Internal
    );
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
    authority_keys::ensure_role_keys(&home.conn, home.path(), UtcTime::now()).unwrap();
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
    authority_keys::ensure_role_keys(&home.conn, home.path(), UtcTime::now()).unwrap();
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
fn the_termination_adjunct_is_recognized_only_exactly_and_beside_its_stop() {
    let recovered = || {
        let conn = Connection::open_in_memory().unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        ensure_schema(&tx).unwrap();
        tx.commit().unwrap();
        conn
    };
    let conn = recovered();
    let tx = conn.unchecked_transaction().unwrap();
    schema::ensure_adjunct(&tx, schema::Adjunct::Stop).unwrap();
    schema::ensure_adjunct(&tx, schema::Adjunct::Termination).unwrap();
    schema::ensure_adjunct(&tx, schema::Adjunct::Termination).unwrap();
    tx.commit().unwrap();
    check_existing_schema(&conn).unwrap();
    assert!(schema::has(&conn, schema::Adjunct::Termination).unwrap());
    for ddl in [
        // A termination never stands without the stop it confirms.
        stop::TERMINATION_SCHEMA.to_owned(),
        format!(
            "{}{}",
            stop::SCHEMA,
            stop::TERMINATION_SCHEMA.replace(
                "CREATE TRIGGER automation_psyche_termination_immutable",
                "CREATE TRIGGER automation_psyche_termination_changed",
            )
        ),
        format!(
            "{}{}",
            stop::SCHEMA,
            stop::TERMINATION_SCHEMA.replace("CHECK(length(stop_permit_digest)=71)", "")
        ),
    ] {
        let conn = recovered();
        conn.execute_batch(&ddl).unwrap();
        assert!(check_existing_schema(&conn).is_err());
    }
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
    let now = UtcTime::now();
    let planned = occurrences::plan_latest_due_occurrence(
        &home.conn,
        &definition,
        now,
        now + jiff::SignedDuration::from_hours(25),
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
        authority_keys::current_signing_key(&home.conn, home.path(), role, UtcTime::now()).unwrap();
    let id = initial.record().key_id.clone();
    let at = initial.record().valid_from + jiff::SignedDuration::from_secs(1);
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
    let revoked = at + jiff::SignedDuration::from_secs(1);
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
        authority_keys::ensure_role_keys(&home.conn, home.path(), UtcTime::now()).unwrap();
        crate::store::durable_transaction(&home.conn, || {
            reserve(
                &home.conn,
                home.path(),
                KEY,
                "digest",
                1,
                PROFILE,
                &HostNegotiation::default(),
            )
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
        let sent = Delivery::default();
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
        assert!(!sent.started.get());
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
            json!({"action":"coven.automations.attempt.cancel.v1","attemptId":attempt,"adoptionKey":key}),UtcTime::now()).unwrap();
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
            &UtcTime::now().millis_z(),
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
                    let at = UtcTime::now() + jiff::SignedDuration::from_millis(1);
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
            let at = UtcTime::now() + jiff::SignedDuration::from_millis(1);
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
                    at + jiff::SignedDuration::from_millis(1),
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
    let epoch = UtcTime::now().timestamp() / 86400;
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

    mod reports;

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
        // This helper also runs after signer withdrawal. Inspect the retained row
        // directly so the assertion does not require current checker authority.
        let packet = stored_packet(&home.conn, KEY).unwrap().unwrap();
        assert!(read_receipt(&home.conn, home.path(), &packet, KEY)
            .unwrap()
            .is_none());
    }

    #[test]
    fn unsettled_checker_cannot_be_downgraded_by_a_partial_restore() {
        let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("public"))));
        let accepted = run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
        let before = durable(&home);
        let mut changed = accepted["packet"].clone();
        changed["request"] = pair_request(ORIGINAL, None);
        changed["invocation"]["profile"] = json!(ORIGINAL);
        changed["executionBinding"]["runtime"]["descriptorVersion"] = json!(PAIR_VERSION);
        home.conn
            .execute_batch("DROP TRIGGER automation_psyche_invocation_immutable")
            .unwrap();
        home.conn
            .execute(
                "UPDATE automation_psyche_invocations_v1 SET packet=?1",
                [changed.to_string()],
            )
            .unwrap();
        home.conn.execute_batch(SCHEMA).unwrap();
        home.conn
            .execute_batch("DROP TRIGGER automation_attempt_authority_immutable")
            .unwrap();
        assert_eq!(home.conn.execute("UPDATE automation_attempts SET authority_extension_json=json_set(authority_extension_json,'$.executionBinding.runtime.descriptorVersion',?1)", [PAIR_VERSION]).unwrap(),1);
        let lookup = command(json!({
            "action":"coven.automations.psyche.lookup.v1","profile":ORIGINAL,"adoptionKey":KEY
        }));
        for cmd in [lookup, dispatch(ORIGINAL)] {
            let failure = run(cmd, &home.conn, home.path(), |_, _, _| {
                panic!("downgraded attempt reached host")
            })
            .unwrap_err();
            assert_code(failure, ErrorCode::AuthorityRequired);
        }
        assert_eq!(durable(&home), before);
    }

    #[test]
    fn checker_recovery_never_projects_a_substituted_key_or_attempt() {
        let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("public"))));
        let accepted = run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
        let receipt = run(
            settle(OUTCOME, &accepted["result"]),
            &home.conn,
            home.path(),
            pair_host,
        )
        .unwrap();
        let mut changed = accepted["packet"].clone();
        changed["invocation"]["invocationKey"] = json!("foreign:key");
        changed["invocation"]["attemptId"] = json!("foreign-attempt");
        home.conn
            .execute_batch("DROP TRIGGER automation_psyche_invocation_immutable")
            .unwrap();
        home.conn
            .execute(
                "UPDATE automation_psyche_invocations_v1 SET packet=?1",
                [changed.to_string()],
            )
            .unwrap();
        home.conn.execute_batch(SCHEMA).unwrap();
        let inspect = command(json!({
            "action":"coven.automations.psyche.reconcile.v1","profile":OUTCOME,"adoptionKey":KEY
        }));
        let report = run(inspect, &home.conn, home.path(), |_, _, _| {
            panic!("corrupt packet reached host")
        })
        .unwrap();
        assert_eq!(report["invocationKey"], KEY);
        assert_eq!(report["receiptId"], receipt["baseReceipt"]["receiptId"]);
        assert_eq!(report["disposition"], "retained_receipt_unverified");
        assert!(!report.to_string().contains("foreign"));
        for key in [
            "permitDigest",
            "attemptId",
            "stop",
            "result",
            "receipt",
            "signerKeyId",
        ] {
            assert!(report[key].is_null(), "{key}");
        }
    }

    #[test]
    fn checker_replay_reopens_the_grant_after_host_lookup() {
        let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("public"))));
        run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
        let before = durable(&home);
        let failure = run(
            dispatch(OUTCOME),
            &home.conn,
            home.path(),
            |path, packet, operation| {
                assert!(matches!(operation, HostOperation::Lookup));
                let result = pair_host(path, packet, operation)?;
                assert_eq!(
                    home.conn
                        .execute("DELETE FROM automation_owner_grants", [])?,
                    1
                );
                Ok(result)
            },
        )
        .unwrap_err();
        assert_code(failure, ErrorCode::AuthorityRequired);
        assert_eq!(durable(&home), before);
    }

    #[test]
    fn checker_cannot_use_legacy_missing_issuance_or_a_drifted_run() {
        for sql in [
            "UPDATE automation_runs SET automation_revision=automation_revision+1",
            "UPDATE automation_runs SET definition_digest=lower(hex(zeroblob(32)))",
            "DROP TRIGGER automation_psyche_admission_retained; DELETE FROM automation_psyche_admission_v2; CREATE TRIGGER automation_psyche_admission_retained BEFORE DELETE ON automation_psyche_admission_v2 BEGIN SELECT RAISE(ABORT,'retained Psyche admission decision'); END;",
        ] {
            let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("public"))));
            let accepted=run(dispatch(OUTCOME),&home.conn,home.path(),pair_host).unwrap();
            let before=durable(&home);
            home.conn.execute_batch(sql).unwrap();
            assert!(run(dispatch(OUTCOME),&home.conn,home.path(),pair_host).is_err());
            assert!(run(settle(OUTCOME,&accepted["result"]),&home.conn,home.path(),pair_host).is_err());
            assert_eq!(durable(&home),before);
        }
    }

    #[test]
    fn retained_checker_packet_is_authenticated_before_lookup_or_replay() {
        let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("another input"))));
        let run_command = |cmd| run(cmd, &home.conn, home.path(), pair_host);
        let accepted = run_command(dispatch(OUTCOME)).unwrap();
        let receipt = run_command(settle(OUTCOME, &accepted["result"])).unwrap();
        let lookup = || {
            command(json!({
                "action": "coven.automations.psyche.lookup.v1", "profile": OUTCOME, "adoptionKey": KEY
            }))
        };
        assert_eq!(run_command(lookup()).unwrap()["receipt"], receipt);

        // Simulate an inconsistent restore. Keep the original authority, result and
        // schema intact. A valid terminal alone cannot vouch for a different packet.
        let restore = |packet: &Value| {
            home.conn
                .execute_batch("DROP TRIGGER automation_psyche_invocation_immutable")
                .unwrap();
            home.conn
                .execute(
                    "UPDATE automation_psyche_invocations_v1 SET packet=?1 WHERE adoption_key=?2",
                    params![packet.to_string(), KEY],
                )
                .unwrap();
            home.conn.execute_batch(SCHEMA).unwrap();
        };
        for (path, value) in [
            ("/invocation/audience", "other.audience"),
            ("/invocation/authentication/proofRef", "other:proof"),
            ("/invocation/workerEnrollment/verifier/id", "other:verifier"),
            ("/invocation/invocationKey", "other:key"),
            ("/request/expectedDigest", &sha("a second mismatch")),
        ] {
            let mut changed = accepted["packet"].clone();
            *changed.pointer_mut(path).unwrap() = json!(value);
            restore(&changed);
            assert!(run_command(lookup()).is_err(), "accepted altered {path}");
            assert!(run_command(settle(OUTCOME, &accepted["result"])).is_err());
            assert!(run_command(dispatch(OUTCOME)).is_err());
            assert_eq!(durable(&home), settled("failed"));
        }
        for tag in [Some(ORIGINAL), None] {
            let mut changed = accepted["packet"].clone();
            for field in ["request", "invocation"] {
                if let Some(replacement) = tag {
                    changed[field]["profile"] = json!(replacement);
                } else {
                    changed[field].as_object_mut().unwrap().remove("profile");
                }
            }
            changed["executionBinding"]["runtime"]["descriptorVersion"] = json!(PAIR_VERSION);
            restore(&changed);
            assert!(required_packet(&home.conn, KEY).is_err());
            assert!(run_command(dispatch(ORIGINAL)).is_err());
            assert_eq!(durable(&home), settled("failed"));
        }
        restore(&accepted["packet"]);
        assert_eq!(run_command(lookup()).unwrap()["receipt"], receipt);
    }

    #[test]
    fn missing_or_substituted_activation_cannot_settle_an_authentic_observation() {
        let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("public"))));
        let accepted = run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
        let before = durable(&home);
        for mutation in [
            "UPDATE automation_owner_grants SET request_digest = lower(hex(zeroblob(32)))",
            "UPDATE automation_owner_grants SET adoption_key='other:activation'",
            "UPDATE automation_owner_grants SET command='definition.revise.v1'",
            "UPDATE automation_owner_grants SET principal_id = 'principal:other'",
            "DELETE FROM automation_owner_grants",
        ] {
            home.conn
                .execute_batch("SAVEPOINT incomplete_backup")
                .unwrap();
            assert_eq!(home.conn.execute(mutation, []).unwrap(), 1);
            let denied = run(
                settle(OUTCOME, &accepted["result"]),
                &home.conn,
                home.path(),
                |_, _, _| panic!("invalid registration reached the host"),
            );
            assert!(matches!(
                denied.unwrap_err().downcast_ref::<Refused>(),
                Some(Refused(ErrorCode::AuthorityRequired, _))
            ));
            assert_eq!(durable(&home), before);
            let count: i64 = home
                .conn
                .query_row(
                    "SELECT count(*) FROM automation_psyche_results_v1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 0);
            home.conn
                .execute_batch("ROLLBACK TO incomplete_backup; RELEASE incomplete_backup")
                .unwrap();
        }
        run(
            settle(OUTCOME, &accepted["result"]),
            &home.conn,
            home.path(),
            pair_host,
        )
        .unwrap();
        assert_eq!(durable(&home), settled("succeeded"));
    }

    #[test]
    fn retired_checker_signer_preserves_history_and_revocation_keeps_only_the_receipt_id() {
        let (home, _project) = setup(pair_request(OUTCOME, Some(&sha("public"))));
        let run_command = |cmd| run(cmd, &home.conn, home.path(), pair_host);
        let accepted = run_command(dispatch(OUTCOME)).unwrap();
        let receipt = run_command(settle(OUTCOME, &accepted["result"])).unwrap();
        let key_id = accepted["packet"]["invocation"]["authentication"]["keyId"]
            .as_str()
            .unwrap();
        let at = UtcTime::now() + jiff::SignedDuration::from_millis(1);
        authority_keys::rotate_signing_key(
            &home.conn,
            home.path(),
            AuthorityKeyRole::DispatchAuthority,
            at,
        )
        .unwrap();
        let reconcile = || {
            command(json!({
                "action": "coven.automations.psyche.reconcile.v1", "profile": OUTCOME, "adoptionKey": KEY
            }))
        };
        let retired = run_command(reconcile()).unwrap();
        assert_eq!(retired["signerStatus"], "retired");
        assert_eq!(retired["receipt"], receipt);
        authority_keys::revoke_key(
            &home.conn,
            home.path(),
            key_id,
            "compromised",
            at + jiff::SignedDuration::from_millis(1),
        )
        .unwrap();
        let revoked = run(reconcile(), &home.conn, home.path(), |_, _, _| {
            panic!("revoked attempt reached host")
        })
        .unwrap();
        assert_eq!(revoked["signerStatus"], "revoked");
        assert_eq!(revoked["disposition"], "retained_receipt_unverified");
        assert_eq!(revoked["receiptId"], receipt["baseReceipt"]["receiptId"]);
        assert!(revoked["receipt"].is_null() && revoked["result"].is_null());
        assert_eq!(durable(&home), settled("succeeded"));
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

    // One admission per worker assignment (#1882).

    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    const ROLES: [&str; 2] = ["digest", "verifier"];

    /// The request an installed Psyche writes before it enters lane `index`. The assignment
    /// digest is derived here from the signed packet, independently of the producer's reader.
    fn lane_frame(packet: &Value, index: usize) -> Value {
        let honest = aggregate(packet);
        let dependency = (index == 1).then(|| digest(&honest["workers"][0]).unwrap());
        json!({
            "status": "worker_admission_challenge", "nonce": fresh_host_nonce(),
            "executionId": EXECUTION, "role": ROLES[index],
            "assignmentDigest": honest["workers"][index]["assignmentDigest"],
            "dependency": dependency
        })
    }

    /// Asks for the next lane as the verified child does. A released permit marks lane
    /// `index` entered.
    fn ask(
        conn: &Connection,
        home: &Path,
        packet: &Value,
        lanes: &worker::Sequence,
        index: usize,
        frame: &Value,
    ) -> Result<Value> {
        let mut released = None;
        worker::admit(conn, home, packet, lanes, frame, |permit| {
            assert!(
                !conn.is_autocommit(),
                "a lane permit left outside the writer gate"
            );
            assert_eq!(permit["role"], ROLES[index]);
            std::fs::File::create_new(home.join(format!("entered-{}", ROLES[index])))?;
            released = Some(permit.clone());
            Ok(())
        })?;
        Ok(released.expect("an admitted lane releases its permit"))
    }

    fn entered(home: &Path) -> [bool; 2] {
        ROLES.map(|role| home.join(format!("entered-{role}")).exists())
    }

    /// An installed pair that advertises worker admission. It takes the host permit, then
    /// asks before each lane. `before` runs just before lane `index` is requested, and with
    /// 2 after both lanes ran and before the aggregate is retained.
    fn lane_host<'a>(
        permits: &'a RefCell<Vec<Value>>,
        before: &'a dyn Fn(usize, &Value),
    ) -> impl Fn(&Path, &Value, HostOperation) -> Result<Value> + 'a {
        move |home, packet, mode| {
            let file = home.join("observed");
            match mode {
                HostOperation::NegotiatePair(_) => {
                    return Ok(json!({
                        "workerEnrollment": enrollment(), "workerAdmission": WORKER_ADMISSION
                    }));
                }
                HostOperation::Adopt(conn, delivery) => {
                    let lanes = delivery
                        .lanes
                        .as_ref()
                        .expect("negotiated worker admission");
                    let permit =
                        recovery::commit_issuance(conn, home, packet, &fresh_host_nonce())?;
                    recovery::deliver_issued(conn, home, packet, &permit, delivery, || Ok(()))?;
                    for index in 0..2 {
                        before(index, packet);
                        let frame = lane_frame(packet, index);
                        permits
                            .borrow_mut()
                            .push(ask(conn, home, packet, lanes, index, &frame)?);
                    }
                    before(2, packet);
                    std::fs::write(&file, serde_json::to_vec(&aggregate(packet))?)?;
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
    }

    fn reopen(home: &Home) -> Connection {
        crate::store::open_store(&crate::api::store_path(home.path())).unwrap()
    }

    /// An owner stop of the exact attempt, sent on its own connection as the daemon would.
    fn stop(home: &Home, packet: &Value, key: &str) -> (u16, Value) {
        let (code, body) = route_action_with_authority(
            json!({
                "action": "coven.automations.attempt.cancel.v1",
                "attemptId": packet["invocation"]["attemptId"], "adoptionKey": key
            }),
            &reopen(home),
            &NoopSessionRuntime,
            CommandAuthority::OwnerLocal,
        );
        (
            code,
            body.error
                .map_or(Value::Null, |error| error["code"].clone()),
        )
    }

    fn reconcile(conn: &Connection, home: &Path, profile: &str) -> Value {
        run(
            command(json!({
                "action": "coven.automations.psyche.reconcile.v1", "profile": profile,
                "adoptionKey": KEY
            })),
            conn,
            home,
            |home, packet, mode| {
                assert!(matches!(mode, HostOperation::Inspect));
                pair_host(home, packet, mode)
            },
        )
        .unwrap()
    }

    fn outcome_request() -> Value {
        pair_request(OUTCOME, Some(&sha("public")))
    }

    fn finite_setup(expected: &str) -> (Home, tempfile::TempDir, finite::Terms) {
        finite_definition(expected, None)
    }

    fn finite_definition(
        expected: &str,
        reference: Option<&str>,
    ) -> (Home, tempfile::TempDir, finite::Terms) {
        let home = Home::new();
        home.register("register:pair:1");
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(INPUT), "public").unwrap();
        let mut def = digest_definition(project.path(), "ACTIVE");
        let pin = sha("accepted agreement");
        def["authority"]["psycheRequest"] = pair_request(OUTCOME, Some(&sha(expected)));
        def["authority"]["psycheFiniteOutcome"] = json!(reference.unwrap_or(&pin));
        submit_definition(&home, def);
        let now = UtcTime::now().timestamp_millis();
        let familiar = home.head().head;
        let t = finite::Terms {
            registration: None,
            root: "first-run".into(),
            revision: 1,
            previous: None,
            pin,
            automation: "digest".into(),
            definition: definition_at_revision(&home.conn, "digest", 1).unwrap().1,
            principal: crate::automations::owner_grants::read_owner_principal_id(&home.conn)
                .unwrap()
                .unwrap(),
            familiar_revision: familiar.revision_id,
            declaration: familiar.declaration_digest,
            checker: digest(&enrollment()).unwrap(),
            start_ms: now - 1000,
            expiry_ms: now + 300_000,
            freshness_seconds: 120,
            checks: 1,
            repairs: 1,
        };
        (home, project, t)
    }

    #[test]
    fn finite_subject_requires_owner_local_exact_request_and_installed_host() {
        let reference = format!("registration:v1:{}", "d".repeat(64));
        let (home, _project, _) = finite_definition("first-run", Some(&reference));
        let action = "coven.automations.psyche.finite.subject.v1";
        assert!(ACTIONS.contains(&action));
        let body = json!({
            "action": action, "automationId": "digest", "expectedRevision": 1,
            "expectedReference": reference
        });
        let before = home.conn.total_changes();
        assert!(execute(&body, &home.conn, CommandAuthority::Unauthenticated).is_err());
        // No installed producer in this home. The bridge must not guess the workers.
        assert!(execute(&body, &home.conn, CommandAuthority::OwnerLocal).is_err());
        for (key, bad) in [
            ("expectedRevision", json!(1.5)),
            ("expectedReference", Value::Null),
            ("subject", json!({})),
            ("checker", json!(sha("substituted"))),
            ("confirmRegistration", json!(true)),
        ] {
            let mut changed = body.clone();
            changed[key] = bad;
            assert!(execute(&changed, &home.conn, CommandAuthority::OwnerLocal).is_err());
        }
        assert_eq!(before, home.conn.total_changes());
    }

    fn subject_capabilities() -> Value {
        json!({
            "profile":OUTCOME, "workerAdmission":WORKER_ADMISSION,
            "workerEnrollment":enrollment()
        })
    }

    #[test]
    fn finite_subject_returns_only_observed_pins_without_writing_or_issuing() {
        let reference = format!("registration:v1:{}", "c".repeat(64));
        let (home, _project, terms) = finite_definition("corrected", Some(&reference));
        let before = home.conn.total_changes();
        home.conn.pragma_update(None, "query_only", true).unwrap();
        let read = || {
            finite::subject::observe(&home.conn, "digest", 1, &reference, || {
                assert!(home.conn.is_autocommit());
                Ok(subject_capabilities())
            })
            .unwrap()
        };
        let report = read();
        assert_eq!(read(), report);
        let subject = &report["subject"];
        let d = &subject["dispatch"];
        assert_eq!(d["automation"], "digest");
        assert_eq!(d["revision"], 1);
        assert_eq!(d["definition"], format!("sha256:{}", terms.definition));
        assert_eq!(d["principal"], terms.principal);
        assert_eq!(d["identity"], terms.familiar_revision);
        assert_eq!(d["declaration"], format!("sha256:{}", terms.declaration));
        let identity = json!({
            "principalId":terms.principal, "authorizationProofRef":d["proof"],
            "authenticationState":"authenticated"
        });
        assert_eq!(
            report,
            json!({
                "profile": "psyche.finite-subject.v1", "status":"observed",
                "reference":reference, "subject":subject,
                "familiar":digest(&json!(["psyche.finite-subject.v1",subject])).unwrap(),
                "principal":digest(&json!(["psyche.automation.v1",identity])).unwrap(),
                "checker":terms.checker
            })
        );
        assert!(serde_json::to_vec(&report).unwrap().len() <= 8192);
        assert_eq!(home.conn.total_changes(), before);
    }

    #[test]
    fn finite_subject_refuses_stale_or_unregistered_definitions_before_host() {
        let reference = format!("registration:v1:{}", "e".repeat(64));
        let (home, _project, terms) = finite_definition("corrected", Some(&reference));
        let before = home.conn.total_changes();
        let refuse = |id, revision, pin: &str| {
            assert!(finite::subject::observe(&home.conn, id, revision, pin, || {
                panic!("must not negotiate")
            })
            .is_err());
        };
        refuse("other", 1, &reference);
        refuse("digest", 0, &reference);
        refuse("digest", 2, &reference);
        refuse("digest", u64::MAX, &reference);
        refuse("digest", 1, &terms.pin);
        refuse("digest", 1, &format!("registration:v1:{}", "f".repeat(64)));
        assert_eq!(before, home.conn.total_changes());
        let (legacy, _project, _) = finite_setup("corrected");
        assert!(
            finite::subject::observe(&legacy.conn, "digest", 1, &reference, || {
                panic!("direct pins have no registration")
            })
            .is_err()
        );
    }

    #[test]
    fn finite_subject_checks_the_current_pair_before_new_consent() {
        let mut caps = subject_capabilities();
        let checker = digest(&caps["workerEnrollment"]).unwrap();
        let report = json!({"terms":{"checker":checker}});
        finite::subject::check_readback(&report, &caps).unwrap();
        assert!(finite::subject::check_readback(&Value::Null, &caps).is_err());
        caps["workerEnrollment"]["verifier"]["id"] = json!("replacement:verifier");
        Workers::parse(&caps["workerEnrollment"]).unwrap();
        assert!(finite::subject::check_readback(&report, &caps).is_err());
        let mut next = report;
        next["terms"]["checker"] = json!(digest(&caps["workerEnrollment"]).unwrap());
        finite::subject::check_readback(&next, &caps).unwrap();
        caps["workerAdmission"] = Value::Null;
        assert!(finite::subject::check_readback(&next, &caps).is_err());
    }

    #[test]
    fn finite_subject_refuses_changed_familiar_and_invalid_enrollment() {
        let reference = format!("registration:v1:{}", "e".repeat(64));
        let (home, _project, _) = finite_definition("corrected", Some(&reference));
        let before = home.conn.total_changes();
        for (key, value) in [
            ("workerAdmission", Value::Null),
            ("workerAdmission", json!("other")),
            ("profile", json!(ORIGINAL)),
            ("workerEnrollment", Value::Null),
            ("workerEnrollment", json!({})),
        ] {
            let mut caps = subject_capabilities();
            caps[key] = value;
            assert!(
                finite::subject::observe(&home.conn, "digest", 1, &reference, || Ok(caps)).is_err()
            );
        }
        let changed = finite::subject::observe(&home.conn, "digest", 1, &reference, || {
            home.write("sage", "IDENTITY.md", "different declaration");
            Ok(subject_capabilities())
        });
        assert!(changed.is_err());
        assert!(
            finite::subject::observe(&home.conn, "digest", 1, &reference, || {
                panic!("changed files must fail before negotiation")
            })
            .is_err()
        );
        assert_eq!(before, home.conn.total_changes());
    }

    #[test]
    fn finite_subject_refuses_owner_pause_while_negotiating() {
        let reference = format!("registration:v1:{}", "d".repeat(64));
        let (home, _project, _) = finite_definition("corrected", Some(&reference));
        let observed = finite::subject::observe(&home.conn, "digest", 1, &reference, || {
            let (_, response) = route_action_with_authority(
                json!({"action":"coven.automations.definition.pause.v1","id":"digest",
                    "expectedRevision":1,"adoptionKey":"pause:draft:1"}),
                &home.conn,
                &NoopSessionRuntime,
                CommandAuthority::OwnerLocal,
            );
            assert!(response.accepted);
            Ok(subject_capabilities())
        });
        assert!(observed.is_err());
        assert!(
            crate::automations::owner_grants::current_and_active(&home.conn, "digest", 1)
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn finite_registration_rejects_malformed_references_and_other_profiles() {
        let project = tempfile::tempdir().unwrap();
        let mut def = digest_definition(project.path(), "ACTIVE");
        let reference = format!("registration:v1:{}", "a".repeat(64));
        let valid = |d: &Value| {
            let typed: RoutineDefinition = serde_json::from_value(d.clone()).unwrap();
            validate_definition(&typed).is_ok()
        };
        def["authority"]["psycheFiniteOutcome"] = json!(reference);
        assert!(!valid(&def));
        def["authority"]["psycheRequest"] = pair_request(OUTCOME, Some(&sha("expected")));
        assert!(valid(&def));
        for changed in [
            reference.to_uppercase(),
            reference.replace("v1", "v2"),
            reference[..reference.len() - 1].to_owned(),
            format!("{reference}0"),
            "registration:v1:".into(),
        ] {
            def["authority"]["psycheFiniteOutcome"] = json!(changed);
            assert!(!valid(&def));
        }
    }

    mod inspection;

    fn accepted_registration() -> (Home, tempfile::TempDir, finite::Terms, Value) {
        let reference = format!("registration:v1:{}", "b".repeat(64));
        let (home, project, mut t) = finite_definition("corrected", Some(&reference));
        assert!(run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).is_err());
        assert!(packet(&home.conn, KEY).unwrap().is_none());

        let grant = crate::automations::owner_grants::activation_grant(&home.conn, "digest", 1)
            .unwrap()
            .unwrap();
        let ledger = home.head();
        let raw: String = home
            .conn
            .query_row(
                "SELECT definition_json FROM automation_definitions WHERE id='digest'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let definition: Value = serde_json::from_str(&raw).unwrap();
        let subject = digest(&json!(["psyche.finite-subject.v1",{
            "dispatch":{
                "principal":grant.principal_id, "proof":format!("owner-grant:{}",grant.request_digest),
                "audience":"psyche.automation.v1", "automation":"digest","revision":1,
                "definition":digest(&definition).unwrap(), "root":ledger.root.root_id,
                "identity":ledger.head.revision_id, "declaration":format!("sha256:{}",ledger.head.declaration_digest),
                "policy":"familiar-freshness:v1","ceiling":300
            },
            "generation":ledger.root.generation,"bundle":format!("sha256:{}",ledger.head.bundle_digest),
            "restrictions":digest(&definition["authority"]).unwrap()
        }])).unwrap();
        // Synthetic owner acceptance happens after the definition has its final bytes.
        t.pin = digest(&json!(["accepted", subject, t.checker])).unwrap();
        t.registration = Some(finite::Registration {
            reference: reference.clone(),
            automation_revision: 1,
            subject: sha("substitute"),
        });
        let tx = home.conn.unchecked_transaction().unwrap();
        assert!(finite::install(&tx, &t).is_err());
        t.registration.as_mut().unwrap().subject = subject;
        finite::install(&tx, &t).unwrap();
        tx.rollback().unwrap();
        assert!(run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).is_err());
        assert!(packet(&home.conn, KEY).unwrap().is_none());

        let ticket = finite::acceptance::exercise(&home.conn, home.path(), &t).unwrap();
        (home, project, t, ticket)
    }

    #[test]
    fn finite_lifecycle_requires_exact_confirmation_and_preserves_unsettled_charges() {
        let (home, _project, terms, ticket) = accepted_registration();
        let status = json!({
            "action":"coven.automations.psyche.finite.status.v1",
            "ticket":ticket, "expectedFingerprint":terms.pin, "expectedPrincipalId":terms.principal
        });
        let call = |cmd: &Value| execute(cmd, &home.conn, CommandAuthority::OwnerLocal);
        let mut revoke = status.clone();
        revoke["action"] = json!("coven.automations.psyche.finite.revoke.v1");
        let before = home.conn.total_changes();
        assert!(call(&revoke).is_err());
        revoke["confirmRevocation"] = json!(false);
        assert!(call(&revoke).is_err());
        revoke["confirmRevocation"] = json!(true);
        for cmd in [&status, &revoke] {
            assert!(execute(cmd, &home.conn, CommandAuthority::Unauthenticated).is_err());
            for key in ["expectedPrincipalId", "expectedFingerprint", "remaining"] {
                let mut different = cmd.clone();
                different[key] = json!("changed");
                assert!(call(&different).is_err());
            }
            let mut swapped = cmd.clone();
            swapped["ticket"]["actionDigest"] = json!(sha("another request"));
            assert!(call(&swapped).is_err());
        }
        let original = call(&status).unwrap();
        assert_eq!(original["status"], "registered");
        assert_eq!(
            original["checks"],
            json!({"limit":1,"spent":0,"remaining":1})
        );
        assert_eq!(
            original["repairs"],
            json!({"limit":1,"spent":0,"remaining":1})
        );
        assert_eq!(original["checksWithoutSettlement"], 0);
        assert_eq!(home.conn.total_changes(), before);

        let accepted = run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
        let reserved = call(&status).unwrap();
        assert_eq!(
            reserved["checks"],
            json!({"limit":1,"spent":1,"remaining":0})
        );
        assert_eq!(reserved["checksWithoutSettlement"], 1);
        assert_eq!(reserved["status"], "check_budget_exhausted");
        let stopped = execute(&revoke, &reopen(&home), CommandAuthority::OwnerLocal).unwrap();
        assert_eq!(stopped["status"], "revoked");
        assert_eq!(stopped["ticket"], ticket);
        assert_eq!(stopped["fingerprint"], terms.pin);
        assert_eq!(call(&revoke).unwrap(), stopped);
        let tx = home.conn.unchecked_transaction().unwrap();
        assert!(finite::entry(&tx, &accepted["packet"]).is_err());
        tx.rollback().unwrap();
        let after = call(&status).unwrap();
        assert_eq!(after["status"], "revoked");
        assert_eq!(after["checksWithoutSettlement"], 1);
        assert_eq!(after["checks"], reserved["checks"]);
        assert_eq!(after["repairs"], original["repairs"]);
        let lookup = json!({"action":"coven.automations.psyche.finite.lookup.v1","operation":ticket["operation"]});
        assert_eq!(call(&lookup).unwrap()["status"], "registered");
        assert_eq!(
            home.conn
                .query_row(
                    "SELECT COUNT(*) FROM automation_psyche_finite_v1 WHERE kind='revoked'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
    }

    #[test]
    fn finite_lifecycle_stop_wins_before_reservation_and_survives_restart() {
        let (home, _project, terms, ticket) = accepted_registration();
        let revoke = json!({
            "action":"coven.automations.psyche.finite.revoke.v1","ticket":ticket,
            "expectedFingerprint":terms.pin,"expectedPrincipalId":terms.principal,
            "confirmRevocation":true
        });
        home.conn.execute_batch("CREATE TEMP TRIGGER refuse_stop BEFORE INSERT ON automation_psyche_finite_v1 WHEN NEW.kind='revoked' BEGIN SELECT RAISE(ABORT,'stop fault'); END;").unwrap();
        assert!(execute(&revoke, &home.conn, CommandAuthority::OwnerLocal).is_err());
        assert_eq!(
            home.conn
                .query_row(
                    "SELECT COUNT(*) FROM automation_psyche_finite_v1 WHERE kind='revoked'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        home.conn
            .execute_batch("DROP TRIGGER temp.refuse_stop")
            .unwrap();
        let stopped = execute(&revoke, &home.conn, CommandAuthority::OwnerLocal).unwrap();
        let conn = reopen(&home);
        assert_eq!(
            execute(&revoke, &conn, CommandAuthority::OwnerLocal).unwrap(),
            stopped
        );
        assert!(run(dispatch(OUTCOME), &conn, home.path(), pair_host).is_err());
        assert!(packet(&conn, KEY).unwrap().is_none());
        assert!(!home.path().join("observed").exists());
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM automation_psyche_finite_v1 WHERE kind='check'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn finite_registration_binds_the_owner_once_and_charges_only_the_accepted_pin() {
        let (mut home, _project, t, ticket) = accepted_registration();
        let reference = t.registration.as_ref().unwrap().reference.clone();
        let status = json!({"action":"coven.automations.psyche.finite.status.v1","ticket":ticket,"expectedFingerprint":t.pin,"expectedPrincipalId":t.principal});
        let tx = home.conn.unchecked_transaction().unwrap();
        let mut other: finite::Terms = serde_json::from_value(json!(t)).unwrap();
        other.pin = sha("other agreement");
        other.root = "other-root".into();
        assert!(finite::install(&tx, &other).is_err());
        tx.commit().unwrap();
        let accepted = run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
        home.conn = crate::store::open_store(&crate::api::store_path(home.path())).unwrap();
        let replay = run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
        assert_eq!(accepted["packet"], replay["packet"]);
        run(
            settle(OUTCOME, &accepted["result"]),
            &home.conn,
            home.path(),
            pair_host,
        )
        .unwrap();
        let tx = home.conn.unchecked_transaction().unwrap();
        let count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM automation_psyche_finite_v1 WHERE pin=?1 AND kind='check'",
                [&t.pin],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert!(finite::reserve_repair(&tx, home.path(), &reference, KEY).is_err());
        assert!(finite::reserve_repair(&tx, home.path(), &t.pin, KEY).unwrap());
        assert!(!finite::reserve_repair(&tx, home.path(), &t.pin, KEY).unwrap());
        finite::entry(&tx, &accepted["packet"]).unwrap();
        let mut changed = accepted["packet"].clone();
        changed["executionBinding"]["principal"]["authorizationProofRef"] = json!("other");
        assert!(finite::entry(&tx, &changed).is_err());
        finite::revoke(&tx, &t.pin).unwrap();
        assert!(finite::entry(&tx, &accepted["packet"]).is_err());
        tx.rollback().unwrap();
        let rolled_back = execute(&status, &home.conn, CommandAuthority::OwnerLocal).unwrap();
        assert_eq!(rolled_back["repairs"]["spent"], 0);
        let tx = home.conn.unchecked_transaction().unwrap();
        assert!(finite::reserve_repair(&tx, home.path(), &t.pin, KEY).unwrap());
        tx.commit().unwrap();
        let (_, paused) = route_action_with_authority(
            json!({"action":"coven.automations.definition.pause.v1","id":"digest","expectedRevision":1,"adoptionKey":"pause:registered"}),
            &home.conn,
            &NoopSessionRuntime,
            CommandAuthority::OwnerLocal,
        );
        assert!(paused.accepted);
        let snapshot = execute(&status, &home.conn, CommandAuthority::OwnerLocal).unwrap();
        assert_eq!(snapshot["status"], "paused");
        assert_eq!(snapshot["checksWithoutSettlement"], 0);
        assert_eq!(snapshot["checks"]["spent"], 1);
        assert_eq!(
            snapshot["repairs"],
            json!({"limit":1,"spent":1,"remaining":0})
        );
        let tx = home.conn.unchecked_transaction().unwrap();
        assert!(finite::entry(&tx, &accepted["packet"]).is_err());
        assert!(finite::reserve_repair(&tx, home.path(), &t.pin, KEY).is_err());
        tx.rollback().unwrap();
        let mut revoke = status.clone();
        revoke["action"] = json!("coven.automations.psyche.finite.revoke.v1");
        revoke["confirmRevocation"] = json!(true);
        execute(&revoke, &home.conn, CommandAuthority::OwnerLocal).unwrap();
        let stopped = execute(&status, &reopen(&home), CommandAuthority::OwnerLocal).unwrap();
        assert_eq!(stopped["status"], "revoked");
        assert_eq!(stopped["checks"], snapshot["checks"]);
        assert_eq!(stopped["repairs"], snapshot["repairs"]);
    }

    #[test]
    fn finite_changed_enrollment_refuses_before_host_and_preserves_allowance() {
        let (home, _project, t) = finite_setup("public");
        let tx = home.conn.unchecked_transaction().unwrap();
        finite::install(&tx, &t).unwrap();
        tx.commit().unwrap();
        let changed = run(dispatch(OUTCOME), &home.conn, home.path(), |_, _, mode| {
            assert!(matches!(mode, HostOperation::NegotiatePair(_)));
            let mut workers = enrollment();
            workers["verifier"]["executableDigest"] = json!(sha("replacement"));
            Ok(json!({"workerEnrollment":workers}))
        });
        assert_code(changed.unwrap_err(), ErrorCode::AuthorityRequired);
        assert!(packet(&home.conn, KEY).unwrap().is_none());
        run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
    }

    #[test]
    fn finite_reservation_survives_replay_and_only_a_settled_regression_costs_a_repair() {
        for expected in ["public", "corrected"] {
            let (home, project, t) = finite_setup(expected);
            assert!(run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).is_err());
            assert!(!home.path().join("observed").exists());
            assert!(packet(&home.conn, KEY).unwrap().is_none());
            let tx = home.conn.unchecked_transaction().unwrap();
            finite::install(&tx, &t).unwrap();
            tx.commit().unwrap();
            let accepted = run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
            let replay = run(dispatch(OUTCOME), &home.conn, home.path(), pair_host).unwrap();
            assert_eq!(accepted["packet"], replay["packet"]);
            let tx = home.conn.unchecked_transaction().unwrap();
            assert!(finite::reserve_repair(&tx, home.path(), &t.pin, KEY).is_err());
            tx.rollback().unwrap();
            run(
                settle(OUTCOME, &accepted["result"]),
                &home.conn,
                home.path(),
                pair_host,
            )
            .unwrap();
            let second = command(
                json!({"action":"coven.automations.psyche.dispatch.v1","profile":OUTCOME,"automationId":"digest","expectedRevision":1,"adoptionKey":"dispatch:pair:2"}),
            );
            assert!(run(second, &home.conn, home.path(), pair_host).is_err());
            assert!(packet(&home.conn, "dispatch:pair:2").unwrap().is_none());
            let tx = home.conn.unchecked_transaction().unwrap();
            let spend = finite::reserve_repair(&tx, home.path(), &t.pin, KEY);
            if expected == "public" {
                assert!(spend.is_err());
            } else {
                assert!(spend.unwrap());
                assert!(!finite::reserve_repair(&tx, home.path(), &t.pin, KEY).unwrap());
            }
            tx.commit().unwrap();
            std::fs::write(project.path().join(INPUT), "changed").unwrap();
            let tx = home.conn.unchecked_transaction().unwrap();
            assert!(finite::reserve_repair(&tx, home.path(), &t.pin, KEY).is_err());
            finite::revoke(&tx, &t.pin).unwrap();
            assert!(finite::entry(&tx, &accepted["packet"]).is_err());
            tx.commit().unwrap();
            assert!(required_packet(&home.conn, KEY).is_ok());
        }
    }

    #[test]
    fn a_host_that_asks_gets_one_exact_permit_for_each_assignment() {
        for profile in [ORIGINAL, OUTCOME] {
            let request = if profile == OUTCOME {
                outcome_request()
            } else {
                pair_request(ORIGINAL, None)
            };
            let (home, _project) = setup(request);
            let permits = RefCell::new(Vec::new());
            let initial = run(
                dispatch(profile),
                &home.conn,
                home.path(),
                lane_host(&permits, &|_, _| {}),
            )
            .unwrap();
            let (packet, permits) = (&initial["packet"], permits.into_inner());
            let (invocation, honest) = (&packet["invocation"], aggregate(packet));
            assert_eq!(initial["result"], honest);
            assert_eq!(permits.len(), 2);
            for (index, permit) in permits.iter().enumerate() {
                let dependency = (index == 1).then(|| digest(&honest["workers"][0]).unwrap());
                assert_eq!(
                    *permit,
                    json!({
                        "profile": "coven.psyche.worker-admission.v1",
                        "audience": "psyche.automation.v1",
                        "producerInstance": invocation["producerInstance"],
                        "invocationKey": invocation["invocationKey"],
                        "attemptId": invocation["attemptId"],
                        "requestDigest": invocation["requestDigest"],
                        "bindingDigest": invocation["bindingDigest"],
                        "invocationDigest": format!("sha256:{}", invocation["integrity"]["value"].as_str().unwrap()),
                        "executionId": EXECUTION, "role": ROLES[index],
                        "assignmentDigest": honest["workers"][index]["assignmentDigest"],
                        "dependency": dependency,
                        "nonce": permit["nonce"], "issuedAt": permit["issuedAt"],
                        "integrity": permit["integrity"], "authentication": permit["authentication"]
                    })
                );
                assert_eq!(
                    permit["authentication"]["keyId"],
                    invocation["authentication"]["keyId"]
                );
                // The lane permit is no host permit, in name or in signature domain.
                let mut retagged = permit.clone();
                TrustedAuthority::new(&home.conn, home.path(), UtcTime::now())
                    .seal(&mut retagged, b"opencoven:coven-psyche-host-admission:v1")
                    .unwrap();
                assert_ne!(retagged["integrity"], permit["integrity"]);
            }
            assert_ne!(permits[0]["nonce"], permits[1]["nonce"]);
            assert_eq!(entered(home.path()), [true, true]);
            // Nothing new is stored, so an earlier producer still opens this store.
            assert!(!schema::has(&home.conn, schema::Adjunct::Stop).unwrap());
            assert!(matches!(
                schema::generation(&home.conn).unwrap(),
                schema::Generation::Recovery
            ));
            let report = reconcile(&reopen(&home), home.path(), profile);
            assert_eq!(report["disposition"], "result_available");
            assert!(report["stop"].is_null());
            run(settle(profile, &honest), &home.conn, home.path(), pair_host).unwrap();
            assert_eq!(durable(&home), settled("succeeded"));
        }
    }

    #[test]
    fn a_stop_that_commits_while_the_first_worker_runs_withholds_the_verifier() {
        let (home, _project) = setup(outcome_request());
        let permits = RefCell::new(Vec::new());
        let stopped = run(
            dispatch(OUTCOME),
            &home.conn,
            home.path(),
            lane_host(&permits, &|index, packet| {
                if index == 1 {
                    // The digest worker entered. No writer gate is held while it runs, so
                    // the stop commits here on another connection.
                    assert_eq!(entered(home.path()), [true, false]);
                    let (code, error) = stop(&home, packet, "stop:between-lanes");
                    assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
                    assert_eq!(
                        reconcile(&reopen(&home), home.path(), OUTCOME)["stop"]["state"],
                        "requested"
                    );
                }
            }),
        );
        assert_code(stopped.unwrap_err(), ErrorCode::CancelPending);
        assert_eq!(permits.borrow().len(), 1);
        assert_eq!(entered(home.path()), [true, false]);
        assert!(!home.path().join("observed").exists());
        assert_eq!(durable(&home), live());
        no_receipt(&home);

        // After restart the stop still stands, and no process can ask for a lane again.
        let reopened = reopen(&home);
        let packet = required_packet(&reopened, KEY).unwrap();
        let report = reconcile(&reopened, home.path(), OUTCOME);
        assert_eq!(report["stop"]["state"], "requested");
        assert_eq!(report["admission"], "issuance_committed");
        assert_eq!(report["disposition"], "indeterminate");
        assert!(report["receiptId"].is_null());
        // The same delivery reopens the mapping. It is never a fresh dispatch again.
        let replay = run(
            dispatch(OUTCOME),
            &reopened,
            home.path(),
            |home, packet, mode| {
                assert!(matches!(mode, HostOperation::Lookup));
                pair_host(home, packet, mode)
            },
        );
        assert_code(replay.unwrap_err(), ErrorCode::IllegalTransition);
        // Even a process that could ask is refused while the stop stands.
        let frame = lane_frame(&packet, 1);
        let lanes = worker::Sequence::at(worker::Role::Verifier);
        let asked = ask(&reopened, home.path(), &packet, &lanes, 1, &frame);
        assert_code(asked.unwrap_err(), ErrorCode::CancelPending);
        assert_eq!(entered(home.path()), [true, false]);
        // The digest worker entered, so the stop cannot be confirmed as no entry.
        let (code, error) = stop(&home, &packet, "stop:between-lanes");
        assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
        assert_eq!(durable(&home), live());
        no_receipt(&home);
    }

    #[test]
    fn a_stop_before_the_first_assignment_withholds_both_lanes() {
        let (home, _project) = setup(outcome_request());
        let permits = RefCell::new(Vec::new());
        let stopped = run(
            dispatch(OUTCOME),
            &home.conn,
            home.path(),
            lane_host(&permits, &|index, packet| {
                if index == 0 {
                    let (code, error) = stop(&home, packet, "stop:before-lanes");
                    assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
                }
            }),
        );
        assert_code(stopped.unwrap_err(), ErrorCode::CancelPending);
        assert!(permits.borrow().is_empty());
        assert_eq!(entered(home.path()), [false, false]);
        let reopened = reopen(&home);
        let packet = required_packet(&reopened, KEY).unwrap();
        let report = reconcile(&reopened, home.path(), OUTCOME);
        assert_eq!(report["admission"], "issuance_committed");
        assert_eq!(report["stop"]["state"], "requested");
        // The host permit was delivered. Only host-level withholding confirms no entry.
        let (code, error) = stop(&home, &packet, "stop:before-lanes");
        assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
        assert_eq!(entered(home.path()), [false, false]);
        assert_eq!(durable(&home), live());
        no_receipt(&home);
    }

    #[test]
    fn a_completion_that_races_the_stop_keeps_the_one_original_outcome() {
        let (home, _project) = setup(outcome_request());
        let permits = RefCell::new(Vec::new());
        let stop_key = "stop:after-lanes";
        let completed = run(
            dispatch(OUTCOME),
            &home.conn,
            home.path(),
            lane_host(&permits, &|index, packet| {
                if index == 2 {
                    // Both lanes were admitted before the stop committed.
                    let (code, error) = stop(&home, packet, stop_key);
                    assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
                }
            }),
        )
        .unwrap();
        assert_eq!(permits.borrow().len(), 2);
        assert_eq!(entered(home.path()), [true, true]);
        let reopened = reopen(&home);
        let packet = required_packet(&reopened, KEY).unwrap();
        assert_eq!(completed["result"], aggregate(&packet));
        let report = reconcile(&reopened, home.path(), OUTCOME);
        assert_eq!(report["stop"]["state"], "effect_observed");
        assert_eq!(report["disposition"], "result_available");
        // Exact replay returns the same outcome, and it settles once on the original attempt.
        assert_eq!(
            run(dispatch(OUTCOME), &reopened, home.path(), pair_host).unwrap(),
            completed
        );
        let receipt = run(
            settle(OUTCOME, &completed["result"]),
            &reopened,
            home.path(),
            pair_host,
        )
        .unwrap();
        assert_eq!(durable(&home), settled("succeeded"));
        let report = reconcile(&reopened, home.path(), OUTCOME);
        assert_eq!(report["receipt"], receipt);
        assert_eq!(report["stop"]["state"], "effect_observed");
        let (_, late) = stop(&home, &packet, stop_key);
        assert_eq!(late, "ILLEGAL_TRANSITION");
    }

    // Stop of a running worker (#2015, Psyche #99 row 15).

    /// Runs while lane `index`'s worker runs. `Some` is the host's whole answer.
    type During<'a> =
        &'a dyn Fn(usize, &Connection, &Value, &worker::Sequence) -> Option<Result<Value>>;
    type Host<'a> = &'a dyn Fn(&Path, &Value, HostOperation) -> Result<Value>;

    /// An installed pair that asks before each lane, as [`lane_host`], and lets `during`
    /// act while each admitted worker runs. Lookups are answered by `lookup`.
    fn stopping_host<'a>(
        frames: &'a RefCell<Vec<Value>>,
        during: During<'a>,
        lookup: Host<'a>,
    ) -> impl Fn(&Path, &Value, HostOperation) -> Result<Value> + 'a {
        move |home, packet, mode| match mode {
            HostOperation::NegotiatePair(_) => Ok(json!({
                "workerEnrollment": enrollment(), "workerAdmission": WORKER_ADMISSION
            })),
            HostOperation::Adopt(conn, delivery) => {
                let lanes = delivery
                    .lanes
                    .as_ref()
                    .expect("negotiated worker admission");
                let permit = recovery::commit_issuance(conn, home, packet, &fresh_host_nonce())?;
                recovery::deliver_issued(conn, home, packet, &permit, delivery, || Ok(()))?;
                for index in 0..2 {
                    let frame = lane_frame(packet, index);
                    frames.borrow_mut().push(frame.clone());
                    ask(conn, home, packet, lanes, index, &frame)?;
                    if let Some(answer) = during(index, conn, packet, lanes) {
                        return answer;
                    }
                }
                std::fs::write(
                    home.join("observed"),
                    serde_json::to_vec(&aggregate(packet))?,
                )?;
                Ok(aggregate(packet))
            }
            HostOperation::Lookup | HostOperation::Inspect => lookup(home, packet, mode),
            _ => panic!("a pair dispatch reached another host operation"),
        }
    }

    /// Offers the producer the chance to stop the running worker, as the host loop does.
    fn write_stop(
        conn: &Connection,
        home: &Path,
        packet: &Value,
        lanes: &worker::Sequence,
        stops: &RefCell<Vec<Value>>,
    ) -> bool {
        worker::stop_running(conn, home, packet, lanes, |stop| {
            assert!(
                !conn.is_autocommit(),
                "a worker stop left outside the writer gate"
            );
            stops.borrow_mut().push(stop.clone());
            Ok(())
        })
        .unwrap()
    }

    /// The host's exact answer after terminating lane `index`'s worker.
    fn terminated_report(packet: &Value, index: usize) -> Value {
        json!({
            "status": "worker_terminated", "executionId": EXECUTION, "role": ROLES[index],
            "assignmentDigest": aggregate(packet)["workers"][index]["assignmentDigest"]
        })
    }

    fn terminated(report: Value) -> anyhow::Error {
        host::LookupFailure::Terminated(report).into()
    }

    /// An owner stop of the exact attempt, returning the whole answer.
    fn stop_answer(home: &Home, packet: &Value, key: &str) -> (u16, Value) {
        let (code, body) = route_action_with_authority(
            json!({
                "action": "coven.automations.attempt.cancel.v1",
                "attemptId": packet["invocation"]["attemptId"], "adoptionKey": key
            }),
            &reopen(home),
            &NoopSessionRuntime,
            CommandAuthority::OwnerLocal,
        );
        (code, body.result.unwrap_or(Value::Null))
    }

    /// The stop is the admission envelope without the dependency, bound to the stopped
    /// worker's own challenge nonce and sealed in the stop domain only.
    fn check_stop_permit(home: &Home, packet: &Value, permit: &Value, frame: &Value) {
        let invocation = &packet["invocation"];
        assert_eq!(
            *permit,
            json!({
                "profile": "coven.psyche.worker-stop.v1",
                "audience": "psyche.automation.v1",
                "producerInstance": invocation["producerInstance"],
                "invocationKey": invocation["invocationKey"],
                "attemptId": invocation["attemptId"],
                "requestDigest": invocation["requestDigest"],
                "bindingDigest": invocation["bindingDigest"],
                "invocationDigest": format!("sha256:{}", invocation["integrity"]["value"].as_str().unwrap()),
                "executionId": frame["executionId"], "role": frame["role"],
                "assignmentDigest": frame["assignmentDigest"], "nonce": frame["nonce"],
                "issuedAt": permit["issuedAt"],
                "integrity": permit["integrity"], "authentication": permit["authentication"]
            })
        );
        let issued = permit["issuedAt"].as_str().unwrap();
        assert!(issued.len() == 24 && issued.as_bytes()[19] == b'.' && issued.ends_with('Z'));
        assert_eq!(
            permit["authentication"]["keyId"],
            invocation["authentication"]["keyId"]
        );
        let authority = TrustedAuthority::new(&home.conn, home.path(), UtcTime::now());
        let mut resealed = permit.clone();
        authority
            .seal(&mut resealed, b"opencoven:coven-psyche-worker-stop:v1")
            .unwrap();
        assert_eq!(resealed, *permit);
        for domain in [
            &b"opencoven:coven-psyche-worker-admission:v1"[..],
            b"opencoven:coven-psyche-host-admission:v1",
        ] {
            let mut retagged = permit.clone();
            authority.seal(&mut retagged, domain).unwrap();
            assert_ne!(retagged["integrity"], permit["integrity"]);
        }
    }

    fn cancelled() -> (String, Option<String>, String, String, [i64; 3]) {
        (
            "cancelled".into(),
            Some("cancelled".into()),
            "cancelled".into(),
            "cancelled".into(),
            [1, 1, 1],
        )
    }

    fn terminations(home: &Home) -> Vec<(String, String, String, String)> {
        if !schema::has(&home.conn, schema::Adjunct::Termination).unwrap() {
            return Vec::new();
        }
        let mut statement = home
            .conn
            .prepare("SELECT execution_id,role,assignment_digest,stop_permit_digest FROM automation_psyche_terminations_v1")
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn reconcile_with(conn: &Connection, home: &Path, lookup: Host<'_>) -> Value {
        run(
            command(json!({
                "action": "coven.automations.psyche.reconcile.v1", "profile": OUTCOME,
                "adoptionKey": KEY
            })),
            conn,
            home,
            |home, packet, mode| {
                assert!(matches!(mode, HostOperation::Inspect));
                lookup(home, packet, mode)
            },
        )
        .unwrap()
    }

    #[test]
    fn a_committed_stop_terminates_the_running_worker_and_settles_cancelled() {
        for lane in 0..2 {
            let (home, _project) = setup(outcome_request());
            let (frames, stops) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
            let stop_key = "stop:running-worker";
            let answered = |_: &Path, packet: &Value, _: HostOperation| {
                Err(terminated(terminated_report(packet, lane)))
            };
            let dispatched = run(
                dispatch(OUTCOME),
                &home.conn,
                home.path(),
                stopping_host(
                    &frames,
                    &|index, conn, packet, lanes| {
                        // Nothing is written before the owner stop commits.
                        assert!(!write_stop(conn, home.path(), packet, lanes, &stops));
                        if index != lane {
                            return None;
                        }
                        let (code, error) = stop(&home, packet, stop_key);
                        assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
                        assert!(write_stop(conn, home.path(), packet, lanes, &stops));
                        // At most one stop per dispatch.
                        assert!(!write_stop(conn, home.path(), packet, lanes, &stops));
                        Some(Err(terminated(terminated_report(packet, lane))))
                    },
                    &answered,
                ),
            );
            assert_code(dispatched.unwrap_err(), ErrorCode::CancelPending);
            let packet = required_packet(&home.conn, KEY).unwrap();
            let (frames, stops) = (frames.into_inner(), stops.into_inner());
            assert_eq!(frames.len(), lane + 1);
            assert_eq!(stops.len(), 1);
            check_stop_permit(&home, &packet, &stops[0], &frames[lane]);
            assert_eq!(durable(&home), cancelled());
            no_receipt(&home);
            let report = terminated_report(&packet, lane);
            assert_eq!(
                terminations(&home),
                vec![(
                    EXECUTION.to_owned(),
                    ROLES[lane].to_owned(),
                    report["assignmentDigest"].as_str().unwrap().to_owned(),
                    digest(&stops[0]).unwrap()
                )]
            );
            // The retained termination is immutable and never deleted.
            for sql in [
                "UPDATE automation_psyche_terminations_v1 SET role='other'",
                "DELETE FROM automation_psyche_terminations_v1",
            ] {
                assert!(home.conn.execute(sql, []).is_err());
            }

            // The confirmation survives a restart: the stop replays as cancelled, and
            // reconciliation shows the host's own report.
            let reopened = reopen(&home);
            let (code, body) = stop_answer(&home, &packet, stop_key);
            assert_eq!(code, 200, "{body}");
            assert_eq!(body["status"], "cancelled", "{body}");
            let observed = reconcile_with(&reopened, home.path(), &answered);
            assert_eq!(observed["hostStatus"], "worker_terminated");
            assert_eq!(observed["stop"]["state"], "confirmed_terminated");
            assert_eq!(observed["admission"], "issuance_committed");
            assert!(observed["receiptId"].is_null());
            // A replayed dispatch only reads, and changes nothing.
            let replay = run(dispatch(OUTCOME), &reopened, home.path(), &answered);
            assert_code(replay.unwrap_err(), ErrorCode::IllegalTransition);
            assert_eq!(durable(&home), cancelled());
            // A store holding the termination still opens.
            schema::check_existing_schema(&reopened).unwrap();
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Unconfirmed {
        /// The stop committed, but this process wrote none.
        NoStopWritten,
        AmbiguousWrite,
        OtherExecution,
        OtherAssignment,
        OtherRole,
        /// The answer was lost or the host timed out after the stop was written.
        Lost,
        Indeterminate,
    }

    #[test]
    fn only_the_live_answer_to_the_written_stop_confirms_it() {
        for case in [
            Unconfirmed::NoStopWritten,
            Unconfirmed::AmbiguousWrite,
            Unconfirmed::OtherExecution,
            Unconfirmed::OtherAssignment,
            Unconfirmed::OtherRole,
            Unconfirmed::Lost,
            Unconfirmed::Indeterminate,
        ] {
            let (home, _project) = setup(outcome_request());
            let (frames, stops) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
            let stop_key = "stop:unconfirmed";
            let answered = |_: &Path, packet: &Value, _: HostOperation| {
                Err(terminated(terminated_report(packet, 0)))
            };
            let dispatched = run(
                dispatch(OUTCOME),
                &home.conn,
                home.path(),
                stopping_host(
                    &frames,
                    &|_, conn, packet, lanes| {
                        let (code, error) = stop(&home, packet, stop_key);
                        assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
                        if matches!(case, Unconfirmed::AmbiguousWrite) {
                            let failure =
                                worker::stop_running(conn, home.path(), packet, lanes, |permit| {
                                    stops.borrow_mut().push(permit.clone());
                                    Err(anyhow!("pipe failed after partial delivery"))
                                })
                                .unwrap_err();
                            assert!(!write_stop(conn, home.path(), packet, lanes, &stops));
                            return Some(Err(failure));
                        }
                        if !matches!(case, Unconfirmed::NoStopWritten) {
                            assert!(write_stop(conn, home.path(), packet, lanes, &stops));
                        }
                        let mut report = terminated_report(packet, 0);
                        Some(Err(match case {
                            Unconfirmed::AmbiguousWrite => unreachable!(),
                            Unconfirmed::NoStopWritten => terminated(report),
                            Unconfirmed::OtherExecution => {
                                report["executionId"] =
                                    json!("psyche-execution:01M9Z178DEESWCFV26BM0F642H");
                                terminated(report)
                            }
                            Unconfirmed::OtherAssignment => {
                                report["assignmentDigest"] =
                                    json!(format!("sha256:{}", "11".repeat(32)));
                                terminated(report)
                            }
                            Unconfirmed::OtherRole => terminated(terminated_report(packet, 1)),
                            Unconfirmed::Lost => anyhow!("consumer deadline"),
                            Unconfirmed::Indeterminate => host::LookupFailure::Indeterminate.into(),
                        }))
                    },
                    &answered,
                ),
            );
            assert_code(dispatched.unwrap_err(), ErrorCode::IllegalTransition);
            assert_eq!(
                stops.borrow().len(),
                usize::from(!matches!(case, Unconfirmed::NoStopWritten)),
                "{case:?}"
            );
            assert_eq!(durable(&home), live(), "{case:?}");
            no_receipt(&home);
            assert!(terminations(&home).is_empty());
            assert!(!schema::has(&home.conn, schema::Adjunct::Termination).unwrap());
            // A later lookup may show the host's termination. It never settles the stop.
            let reopened = reopen(&home);
            let observed = reconcile_with(&reopened, home.path(), &answered);
            assert_eq!(observed["hostStatus"], "worker_terminated", "{case:?}");
            assert_eq!(observed["stop"]["state"], "requested", "{case:?}");
            assert_eq!(observed["disposition"], "indeterminate", "{case:?}");
            let replay = run(dispatch(OUTCOME), &reopened, home.path(), &answered);
            assert_code(replay.unwrap_err(), ErrorCode::IllegalTransition);
            let (code, error) = stop(&home, &packet_of(&home), stop_key);
            assert_eq!((code, error), (409, json!("CANCEL_PENDING")), "{case:?}");
            assert_eq!(durable(&home), live(), "{case:?}");
        }
    }

    fn packet_of(home: &Home) -> Value {
        required_packet(&home.conn, KEY).unwrap()
    }

    #[test]
    fn a_result_retained_before_the_stop_is_answered_still_wins() {
        let (home, _project) = setup(outcome_request());
        let (frames, stops) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
        let stop_key = "stop:after-result";
        let completed = run(
            dispatch(OUTCOME),
            &home.conn,
            home.path(),
            stopping_host(
                &frames,
                &|index, conn, packet, lanes| {
                    if index == 1 {
                        let (code, error) = stop(&home, packet, stop_key);
                        assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
                        // The stop crosses the pipe, but the worker's result was read first.
                        assert!(write_stop(conn, home.path(), packet, lanes, &stops));
                    }
                    None
                },
                &pair_host,
            ),
        )
        .unwrap();
        let packet = packet_of(&home);
        assert_eq!(completed["result"], aggregate(&packet));
        assert_eq!(stops.borrow().len(), 1);
        assert_eq!(durable(&home), live());
        assert!(terminations(&home).is_empty());
        let reopened = reopen(&home);
        let report = reconcile(&reopened, home.path(), OUTCOME);
        assert_eq!(report["stop"]["state"], "effect_observed");
        assert_eq!(report["disposition"], "result_available");
        run(
            settle(OUTCOME, &completed["result"]),
            &reopened,
            home.path(),
            pair_host,
        )
        .unwrap();
        assert_eq!(durable(&home), settled("succeeded"));
        let (_, late) = stop(&home, &packet, stop_key);
        assert_eq!(late, "ILLEGAL_TRANSITION");
        assert!(terminations(&home).is_empty());
    }

    #[test]
    fn a_stop_that_cannot_be_prepared_leaves_the_worker_to_finish() {
        let (home, _project) = setup(outcome_request());
        let (frames, stops) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()));
        let stop_key = "stop:unprepared";
        let completed = run(
            dispatch(OUTCOME),
            &home.conn,
            home.path(),
            stopping_host(
                &frames,
                &|index, conn, packet, lanes| {
                    if index == 1 {
                        let (code, error) = stop(&home, packet, stop_key);
                        assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
                        // Another writer holds the gate, so the recheck under it fails.
                        let holder = reopen(&home);
                        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
                        conn.busy_timeout(Duration::from_millis(1)).unwrap();
                        assert!(!write_stop(conn, home.path(), packet, lanes, &stops));
                        conn.busy_timeout(Duration::from_secs(5)).unwrap();
                        holder.execute_batch("ROLLBACK").unwrap();
                        assert!(stops.borrow().is_empty());
                    }
                    // The worker's result is read before any later quiet interval.
                    None
                },
                &pair_host,
            ),
        )
        .unwrap();
        let packet = packet_of(&home);
        assert_eq!(completed["result"], aggregate(&packet));
        assert_eq!(frames.borrow().len(), 2);
        assert!(stops.borrow().is_empty());
        assert!(terminations(&home).is_empty());
        assert_eq!(durable(&home), live());
        let reopened = reopen(&home);
        run(
            settle(OUTCOME, &completed["result"]),
            &reopened,
            home.path(),
            pair_host,
        )
        .unwrap();
        assert_eq!(durable(&home), settled("succeeded"));
        let (_, late) = stop(&home, &packet, stop_key);
        assert_eq!(late, "ILLEGAL_TRANSITION");
    }

    /// The live channel itself: a scripted child stands in for the installed pair, so the
    /// producer's own pipe reader, stop poll and exit classification run unchanged.
    #[test]
    fn the_live_channel_carries_one_stop_and_its_exact_answer() {
        for exit in [4, 0] {
            let (home, _project) = setup(outcome_request());
            let root = home.path().to_path_buf();
            let scratch = tempfile::tempdir().unwrap();
            let dir = scratch.path().to_path_buf();
            let frame = RefCell::new(Value::Null);
            let stop_key = "stop:live-channel";
            let dispatched = run(
                dispatch(OUTCOME),
                &home.conn,
                home.path(),
                |home_path: &Path, packet: &Value, mode: HostOperation| match mode {
                    HostOperation::NegotiatePair(_) => Ok(json!({
                        "workerEnrollment": enrollment(), "workerAdmission": WORKER_ADMISSION
                    })),
                    HostOperation::Adopt(..) => {
                        let lane = lane_frame(packet, 0);
                        *frame.borrow_mut() = lane.clone();
                        let challenge =
                            json!({"status": "admission_challenge", "nonce": fresh_host_nonce()});
                        let report = terminated_report(packet, 0);
                        let script = format!(
                            "printf '%s\\n' '{challenge}'\n\
                             IFS= read -r permit || exit 9\n\
                             printf '%s\\n' '{lane}'\n\
                             IFS= read -r admitted || exit 9\n\
                             : > '{dir}/admitted'\n\
                             IFS= read -r stop || exit 9\n\
                             printf '%s\\n' \"$stop\" > '{dir}/stop.json'\n\
                             printf '%s\\n' '{report}'\n\
                             exit {exit}\n",
                            dir = dir.display()
                        );
                        let mut command = std::process::Command::new("/bin/sh");
                        command.arg("-c").arg(script);
                        std::thread::scope(|scope| {
                            scope.spawn(|| {
                                // The owner stops the attempt on its own connection while
                                // the admitted worker runs.
                                let deadline = Instant::now() + Duration::from_secs(8);
                                while !dir.join("admitted").exists() {
                                    if Instant::now() > deadline {
                                        return;
                                    }
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                                let conn = crate::store::open_store(&crate::api::store_path(&root))
                                    .unwrap();
                                let (code, body) = route_action_with_authority(
                                    json!({
                                        "action": "coven.automations.attempt.cancel.v1",
                                        "attemptId": packet["invocation"]["attemptId"],
                                        "adoptionKey": stop_key
                                    }),
                                    &conn,
                                    &NoopSessionRuntime,
                                    CommandAuthority::OwnerLocal,
                                );
                                assert_eq!(code, 409);
                                assert_eq!(body.error.unwrap()["code"], "CANCEL_PENDING");
                            });
                            host::converse(command, home_path, packet, mode)
                        })
                    }
                    _ => panic!("a pair dispatch reached another host operation"),
                },
            );
            let packet = packet_of(&home);
            let written: Value =
                serde_json::from_slice(&std::fs::read(dir.join("stop.json")).unwrap()).unwrap();
            check_stop_permit(&home, &packet, &written, &frame.borrow());
            if exit == 4 {
                assert_code(dispatched.unwrap_err(), ErrorCode::CancelPending);
                assert_eq!(durable(&home), cancelled());
                assert_eq!(terminations(&home).len(), 1);
                let (code, body) = stop_answer(&home, &packet, stop_key);
                assert_eq!(
                    (code, &body["status"]),
                    (200, &json!("cancelled")),
                    "{body}"
                );
            } else {
                // The same report without the host's unavailable exit confirms nothing.
                assert_code(dispatched.unwrap_err(), ErrorCode::IllegalTransition);
                assert_eq!(durable(&home), live());
                assert!(terminations(&home).is_empty());
            }
            no_receipt(&home);
        }
    }

    #[test]
    fn a_lane_is_admitted_only_for_the_exact_signed_assignment() {
        let (home, _project) = setup(outcome_request());
        let refused = RefCell::new(0);
        let outcome = run(
            dispatch(OUTCOME),
            &home.conn,
            home.path(),
            |home, packet, mode| {
                let HostOperation::Adopt(conn, delivery) = mode else {
                    return lane_host(&RefCell::new(Vec::new()), &|_, _| {})(home, packet, mode);
                };
                let honest = [lane_frame(packet, 0), lane_frame(packet, 1)];
                // Each probe gets its own sequence already at that lane, so only the frame decides.
                let refuse = |index: usize, frame: Value| {
                    let lanes = worker::Sequence::at(worker::Role::ORDER[index]);
                    let asked = ask(conn, home, packet, &lanes, index, &frame);
                    assert!(asked.is_err(), "{frame}");
                    assert!(asked.unwrap_err().downcast_ref::<Refused>().is_none());
                    // A refused lane cannot be asked for again, even honestly.
                    assert!(ask(conn, home, packet, &lanes, index, &honest[index]).is_err());
                    *refused.borrow_mut() += 1;
                };
                // No lane is decided before the host permit is durably issued.
                refuse(0, honest[0].clone());
                let permit = recovery::commit_issuance(conn, home, packet, &fresh_host_nonce())?;
                recovery::deliver_issued(conn, home, packet, &permit, delivery, || Ok(()))?;
                let with = |index: usize, field: &str, value: Value| {
                    let mut frame = honest[index].clone();
                    frame[field] = value;
                    frame
                };
                let other = format!("sha256:{}", "c".repeat(64));
                for (index, frame) in [
                    (0, honest[1].clone()),
                    (0, with(1, "role", json!("digest"))),
                    (
                        0,
                        with(0, "assignmentDigest", honest[1]["assignmentDigest"].clone()),
                    ),
                    (0, with(0, "assignmentDigest", json!(other))),
                    (
                        0,
                        with(
                            0,
                            "executionId",
                            json!("psyche-execution:01K6METTTA1HY0JWWPMAT8BPF9"),
                        ),
                    ),
                    (0, with(0, "executionId", json!("execution:1"))),
                    (0, with(0, "dependency", json!(other))),
                    (0, with(0, "nonce", json!("A".repeat(64)))),
                    (0, with(0, "nonce", json!("a".repeat(63)))),
                    (0, with(0, "status", json!("admission_challenge"))),
                    (0, with(0, "role", json!("reviewer"))),
                    (0, with(0, "grant", json!("analysis.write"))),
                    (1, honest[0].clone()),
                    (1, with(1, "dependency", Value::Null)),
                    (1, with(1, "dependency", json!(other))),
                    (
                        1,
                        with(1, "assignmentDigest", honest[0]["assignmentDigest"].clone()),
                    ),
                    (1, with(1, "role", json!("digest"))),
                ] {
                    refuse(index, frame);
                }
                assert_eq!(entered(home), [false, false]);

                // The dispatching process decides each lane once and in order.
                let none = worker::Sequence::default();
                assert!(ask(conn, home, packet, &none, 0, &honest[0]).is_err());
                let early = worker::Sequence::negotiated();
                assert!(ask(conn, home, packet, &early, 1, &honest[1]).is_err());
                assert!(ask(conn, home, packet, &early, 0, &honest[0]).is_err());
                assert_eq!(entered(home), [false, false]);
                let lanes = delivery
                    .lanes
                    .as_ref()
                    .expect("negotiated worker admission");
                ask(conn, home, packet, lanes, 0, &honest[0])?;
                assert!(ask(conn, home, packet, lanes, 0, &lane_frame(packet, 0)).is_err());
                // Asking for the digest lane twice ended the sequence before the verifier.
                assert!(ask(conn, home, packet, lanes, 1, &honest[1]).is_err());
                assert_eq!(entered(home), [true, false]);
                Err(anyhow!("the host asked out of order"))
            },
        );
        assert_code(outcome.unwrap_err(), ErrorCode::IllegalTransition);
        assert_eq!(*refused.borrow(), 18);
        assert_eq!(entered(home.path()), [true, false]);
        assert_eq!(durable(&home), live());
        no_receipt(&home);
    }

    #[test]
    fn withdrawn_authority_between_assignments_withholds_the_verifier() {
        for revoke in [true, false] {
            let (home, _project) = setup(outcome_request());
            let permits = RefCell::new(Vec::new());
            let refused = run(
                dispatch(OUTCOME),
                &home.conn,
                home.path(),
                lane_host(&permits, &|index, packet| {
                    if index != 1 {
                        return;
                    }
                    let conn = reopen(&home);
                    let id = packet["invocation"]["authentication"]["keyId"]
                        .as_str()
                        .unwrap();
                    let at = UtcTime::now() + jiff::SignedDuration::from_millis(1);
                    if revoke {
                        authority_keys::revoke_key(&conn, home.path(), id, "incident", at).unwrap();
                    } else {
                        authority_keys::rotate_signing_key(
                            &conn,
                            home.path(),
                            AuthorityKeyRole::DispatchAuthority,
                            at,
                        )
                        .unwrap();
                    }
                }),
            );
            assert_code(refused.unwrap_err(), ErrorCode::AuthorityRequired);
            assert_eq!(permits.borrow().len(), 1);
            assert_eq!(entered(home.path()), [true, false]);
            let report = reconcile(&reopen(&home), home.path(), OUTCOME);
            assert_eq!(report["disposition"], "indeterminate");
            assert!(report["stop"].is_null());
            no_receipt(&home);
        }
    }

    #[test]
    fn worker_admission_is_negotiated_exactly_and_an_earlier_host_is_unchanged() {
        // An unknown version is refused before anything is reserved.
        let (home, _project) = setup(outcome_request());
        let unknown = run(
            dispatch(OUTCOME),
            &home.conn,
            home.path(),
            |home, packet, mode| match mode {
                HostOperation::NegotiatePair(_) => Ok(json!({
                    "workerEnrollment": enrollment(),
                    "workerAdmission": "coven.psyche.worker-admission.v2"
                })),
                _ => pair_host(home, packet, mode),
            },
        );
        assert_code(unknown.unwrap_err(), ErrorCode::CapabilityUnsupported);
        assert!(packet(&home.conn, KEY).unwrap().is_none());

        // A host that advertises nothing runs the earlier single-permit exchange.
        let earlier = run(
            dispatch(OUTCOME),
            &home.conn,
            home.path(),
            |home, packet, mode| {
                if let HostOperation::Adopt(_, delivery) = mode {
                    assert!(delivery.lanes.is_none());
                }
                pair_host(home, packet, mode)
            },
        )
        .unwrap();
        assert_eq!(earlier["result"], aggregate(&earlier["packet"]));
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

        // One admission per role-catalog assignment (#1882).

        /// The request an installed Psyche writes before it enters role-catalog lane
        /// `index`. Its assignment digest commits the catalog and the admitted set.
        fn role_frame(packet: &Value, index: usize) -> Value {
            let honest = role_aggregate(packet);
            let dependency = (index == 1).then(|| digest(&honest["workers"][0]).unwrap());
            json!({
                "status": "worker_admission_challenge", "nonce": fresh_host_nonce(),
                "executionId": EXECUTION, "role": ROLES[index],
                "assignmentDigest": honest["workers"][index]["assignmentDigest"],
                "dependency": dependency
            })
        }

        /// An installed role-catalog host that advertises worker admission. It takes the
        /// host permit, then asks before each lane with `frame`. `before` runs just before
        /// lane `index` is requested.
        fn asking_host<'a>(
            permits: &'a RefCell<Vec<Value>>,
            before: &'a dyn Fn(usize, &Value),
            frame: &'a dyn Fn(&Value, usize) -> Value,
        ) -> impl Fn(&Path, &Value, HostOperation) -> Result<Value> + 'a {
            move |home, packet, mode| {
                let file = home.join("observed");
                match mode {
                    HostOperation::NegotiatePair(profile) => {
                        assert_eq!(profile, ROLE);
                        return Ok(json!({
                            "workerEnrollment": advertised("owner-advertised"),
                            "supportedCatalogs": [CATALOG], "workerAdmission": WORKER_ADMISSION
                        }));
                    }
                    HostOperation::Adopt(conn, delivery) => {
                        let sequence = delivery
                            .lanes
                            .as_ref()
                            .expect("negotiated worker admission");
                        let permit =
                            recovery::commit_issuance(conn, home, packet, &fresh_host_nonce())?;
                        recovery::deliver_issued(conn, home, packet, &permit, delivery, || Ok(()))?;
                        for index in 0..2 {
                            before(index, packet);
                            let request = frame(packet, index);
                            permits
                                .borrow_mut()
                                .push(ask(conn, home, packet, sequence, index, &request)?);
                        }
                        std::fs::write(&file, serde_json::to_vec(&role_aggregate(packet))?)?;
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
        }

        #[test]
        fn a_role_catalog_host_that_asks_gets_one_permit_for_each_committed_assignment() {
            let (home, _project) = setup(declared());
            let permits = RefCell::new(Vec::new());
            let initial = run(
                dispatch(ROLE),
                &home.conn,
                home.path(),
                asking_host(&permits, &|_, _| {}, &role_frame),
            )
            .unwrap();
            let (packet, permits) = (&initial["packet"], permits.into_inner());
            let honest = role_aggregate(packet);
            assert_eq!(initial["result"], honest);
            assert_eq!(permits.len(), 2);
            for (index, permit) in permits.iter().enumerate() {
                let dependency = (index == 1).then(|| digest(&honest["workers"][0]).unwrap());
                assert_eq!(permit["profile"], "coven.psyche.worker-admission.v1");
                assert_eq!(permit["role"], ROLES[index]);
                assert_eq!(permit["executionId"], EXECUTION);
                assert_eq!(
                    permit["assignmentDigest"],
                    honest["workers"][index]["assignmentDigest"]
                );
                assert_eq!(permit["dependency"], json!(dependency));
            }
            assert_eq!(entered(home.path()), [true, true]);
            run(settle(ROLE, &honest), &home.conn, home.path(), host).unwrap();
            assert_eq!(durable(&home), settled("succeeded"));
        }

        #[test]
        fn a_stop_between_role_catalog_lanes_withholds_the_verifier() {
            let (home, _project) = setup(declared());
            let permits = RefCell::new(Vec::new());
            let stopped = run(
                dispatch(ROLE),
                &home.conn,
                home.path(),
                asking_host(
                    &permits,
                    &|index, packet| {
                        if index == 1 {
                            assert_eq!(entered(home.path()), [true, false]);
                            let (code, error) = stop(&home, packet, "stop:between-role-lanes");
                            assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
                        }
                    },
                    &role_frame,
                ),
            );
            assert_code(stopped.unwrap_err(), ErrorCode::CancelPending);
            assert_eq!(permits.borrow().len(), 1);
            assert_eq!(entered(home.path()), [true, false]);
            assert!(!home.path().join("observed").exists());
            assert_eq!(durable(&home), live());
            no_receipt(&home);
        }

        /// The two-lane preimage for the same lane, which omits the catalog and the
        /// admitted set a role-catalog assignment commits.
        fn uncommitted_frame(packet: &Value, index: usize) -> Value {
            let invocation = &packet["invocation"];
            let mut frame = role_frame(packet, index);
            frame["assignmentDigest"] = json!(digest(&json!({
                "profile": ROLE,
                "executionId": EXECUTION,
                "producerInstance": invocation["producerInstance"],
                "attemptId": invocation["attemptId"],
                "invocationKey": invocation["invocationKey"],
                "requestDigest": invocation["requestDigest"],
                "bindingDigest": invocation["bindingDigest"],
                "invocationDigest": invocation["integrity"]["value"],
                "worker": lanes(invocation)[index],
                "dependency": frame["dependency"]
            }))
            .unwrap());
            frame
        }

        #[test]
        fn a_role_catalog_lane_is_admitted_only_for_its_committed_assignment() {
            // An assignment that leaves out the catalog and the admitted set is another one.
            let (home, _project) = setup(declared());
            let permits = RefCell::new(Vec::new());
            let outcome = run(
                dispatch(ROLE),
                &home.conn,
                home.path(),
                asking_host(&permits, &|_, _| {}, &uncommitted_frame),
            );
            assert!(outcome.is_err());
            assert!(permits.borrow().is_empty());
            assert_eq!(entered(home.path()), [false, false]);
            assert_eq!(durable(&home), live());
            no_receipt(&home);

            // An enrollment Psyche has to deny admits no set, so no lane of it is admitted,
            // even for the assignment an unrestricted enrollment would have had.
            for restrictions in [None, Some(json!({"digest": "unrestricted"}))] {
                let (home, _project) = setup(restrictions);
                let permits = RefCell::new(Vec::new());
                let outcome = run(
                    dispatch(ROLE),
                    &home.conn,
                    home.path(),
                    asking_host(&permits, &|_, _| {}, &role_frame),
                );
                assert!(outcome.is_err());
                assert!(permits.borrow().is_empty());
                assert_eq!(entered(home.path()), [false, false]);
                assert_eq!(durable(&home), live());
                no_receipt(&home);
            }
        }
    }

    // The working roles: an implementer's result settles only with a reviewer's approval
    // from a different enrolled worker (#1996).
    mod role_review {
        use super::*;

        const REVIEW: &str = "coven.psyche.role-catalog.v2";
        const RESULT: &str = "psyche.automation.role-catalog-result.v2";
        const OUTCOME_FRAME: &str = "psyche.automation.review-outcome.v1";
        const CATALOG: &str =
            "sha256:d4a8dc99c987a9fddbc267b1682d3b20c1b0cc0d65b15e877329d89b12acedf1";
        const CATALOG_V1: &str =
            "sha256:82a3236df417fa7dfa109838c7af48ceebe76aaa0528361a09f32b40e637e19e";
        const KEYS: [&str; 2] = ["implementer", "reviewer"];
        /// The request a host writes before it enters one lane.
        type Frame = fn(&Value, usize) -> Value;

        fn advertised(restriction: &str) -> Value {
            json!({
                "catalogDigest": CATALOG,
                "workers": [
                    {"role": "implementer", "id": "worker:implementer",
                     "executableDigest": format!("sha256:{}", "1".repeat(64)),
                     "familiarRestriction": restriction},
                    {"role": "reviewer", "id": "worker:reviewer",
                     "executableDigest": format!("sha256:{}", "2".repeat(64)),
                     "familiarRestriction": restriction}
                ]
            })
        }

        fn request(text: &str) -> Value {
            json!({"profile": REVIEW, "operation": "propose-then-review", "text": text, "catalogDigest": CATALOG})
        }

        fn setup(text: &str, restrictions: Option<Value>) -> (Home, tempfile::TempDir) {
            let home = Home::new();
            home.register("register:pair:1");
            let project = tempfile::tempdir().unwrap();
            std::fs::write(project.path().join(INPUT), text).unwrap();
            let mut definition = digest_definition(project.path(), "ACTIVE");
            definition["authority"]["psycheRequest"] = request(text);
            if let Some(restrictions) = restrictions {
                definition["authority"]["psycheFamiliarRestrictions"] = restrictions;
            }
            submit_definition(&home, definition);
            (home, project)
        }

        fn declared() -> Option<Value> {
            Some(json!({"implementer": "unrestricted", "reviewer": "unrestricted"}))
        }

        fn advert() -> Value {
            json!({
                "workerEnrollment": advertised("owner-advertised"),
                "supportedCatalogs": [CATALOG_V1, CATALOG]
            })
        }

        /// The installed Psyche, which retains what an honest implementer and reviewer
        /// produce for the signed request.
        fn host(home: &Path, packet: &Value, mode: HostOperation) -> Result<Value> {
            let file = home.join("observed");
            match mode {
                HostOperation::NegotiatePair(profile) => {
                    assert_eq!(profile, REVIEW);
                    return Ok(advert());
                }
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
                            std::fs::write(&file, serde_json::to_vec(&review_aggregate(packet))?)?;
                            Ok(())
                        },
                    )?;
                }
                HostOperation::Lookup | HostOperation::Inspect => {}
                _ => panic!("a working-role dispatch reached another host operation"),
            }
            let result: Value = serde_json::from_slice(&std::fs::read(file)?)?;
            if matches!(mode, HostOperation::Inspect) {
                return Ok(json!({"result": result, "receiptId": null}));
            }
            Ok(result)
        }

        /// Catalog v2's admitted set for the signed enrollment, written out from Psyche's
        /// pins independently of the producer.
        fn admitted(invocation: &Value) -> String {
            let id = |index: usize| invocation["workerEnrollment"]["workers"][index]["id"].clone();
            digest(&json!({
                "schema_version": "psyche.experimental.role_assignment.v1",
                "catalog_digest": CATALOG,
                "assignments": [
                    {"role": "implementer", "role_version": 1,
                     "role_digest": "sha256:a26367d4acffe61019221a89b7fc149a0cba1fd7e812a53b30cc48fd901c1d09",
                     "enrollment": id(0),
                     "effective_grant": {"capabilities": ["analysis.read"], "scope": "signed_input_read"}},
                    {"role": "reviewer", "role_version": 1,
                     "role_digest": "sha256:232266dbd48771a7920d0e872548663faf5c4ffbd032b904295d7478fea931f0",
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
                    "role": "implementer", "enrollment": enrollment(0),
                    "capabilities": ["analysis.read"],
                    "scopes": [{"kind": "filesystem", "root": "project", "path": INPUT, "access": "read", "recursive": false}]
                }),
                json!({"role": "reviewer", "enrollment": enrollment(1), "capabilities": [], "scopes": []}),
            ]
        }

        /// What an honest installed Psyche retains for a working-role packet: the
        /// proposal is the signed text, and the reviewer approves it unless it is empty.
        fn review_aggregate(packet: &Value) -> Value {
            let invocation = &packet["invocation"];
            let text = packet["request"]["text"].as_str().unwrap();
            let proposal = sha(text);
            let lanes = lanes(invocation);
            let admitted = admitted(invocation);
            let assignment = |index: usize, dependency: Option<&str>| {
                digest(&json!({
                    "profile": REVIEW,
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
            let implementer = json!({
                "profile": OUTCOME_FRAME, "outcome": "succeeded", "role": "implementer",
                "assignmentDigest": assignment(0, None),
                "outputDigest": proposal, "entryDigest": entry("a")
            });
            let review = assignment(1, Some(&digest(&implementer).unwrap()));
            let mut aggregate = json!({
                "profile": RESULT,
                "producerInstance": invocation["producerInstance"],
                "invocationKey": invocation["invocationKey"],
                "attemptId": invocation["attemptId"],
                "requestDigest": invocation["requestDigest"],
                "executionId": EXECUTION,
                "outputDigest": proposal,
                "catalogDigest": CATALOG,
                "admittedDigest": admitted
            });
            let reviewer = if text.is_empty() {
                aggregate["outcome"] = json!("failed");
                aggregate["failedDependency"] =
                    json!({"role": "reviewer", "assignmentDigest": review});
                json!({
                    "profile": OUTCOME_FRAME, "outcome": "failed", "role": "reviewer",
                    "assignmentDigest": review, "predecessorDigest": proposal,
                    "failure": {"code": "review_rejected", "proposalDigest": proposal},
                    "entryDigest": entry("b")
                })
            } else {
                aggregate["outcome"] = json!("succeeded");
                json!({
                    "profile": OUTCOME_FRAME, "outcome": "succeeded", "role": "reviewer",
                    "assignmentDigest": review, "predecessorDigest": proposal,
                    "outputDigest": proposal, "entryDigest": entry("b")
                })
            };
            aggregate["workers"] = json!([implementer, reviewer]);
            aggregate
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
        fn coven_signs_the_working_roles_and_settles_only_the_reviewers_approval() {
            let (home, _project) = setup("public", declared());
            let run_command = |cmd| run(cmd, &home.conn, home.path(), host);
            let initial = run_command(dispatch(REVIEW)).unwrap();
            let (packet, result) = (&initial["packet"], &initial["result"]);
            let invocation = &packet["invocation"];
            assert_eq!(invocation["profile"], REVIEW);
            assert_eq!(packet["request"], request("public"));
            assert_eq!(
                invocation["requestDigest"],
                digest(&request("public")).unwrap()
            );
            // The owner's advertised workers, with the definition's restriction.
            assert_eq!(invocation["workerEnrollment"], advertised("unrestricted"));
            let [first, second] = lanes(invocation);
            let descriptor = json!({
                "profile": REVIEW, "runtime": "psyche", "operation": "propose-then-review",
                "maxTextBytes": 4096, "catalogDigest": CATALOG, "workers": [first, second]
            });
            let runtime = &packet["executionBinding"]["runtime"];
            assert_eq!(runtime["descriptorVersion"], "role-catalog.2");
            assert_eq!(
                runtime["descriptorDigest"]["value"],
                digest(&descriptor).unwrap()[7..]
            );
            // The binding grants no more than the two-lane pair's.
            assert_eq!(
                packet["executionBinding"]["capabilities"]["granted"],
                json!(["analysis.read"])
            );
            let honest = review_aggregate(packet);
            assert_eq!(*result, honest);
            assert_eq!(honest["outcome"], "succeeded");
            assert_eq!(honest["workers"][1]["role"], "reviewer");
            assert_ne!(
                invocation["workerEnrollment"]["workers"][0]["id"],
                invocation["workerEnrollment"]["workers"][1]["id"]
            );

            // The result belongs to its own profile's command only.
            for other in [ORIGINAL, OUTCOME, "coven.psyche.role-catalog.v1"] {
                assert_code(
                    run_command(settle(other, result)).unwrap_err(),
                    ErrorCode::AdoptionReplayMismatch,
                );
            }
            assert_eq!(durable(&home), live());
            let receipt = run_command(settle(REVIEW, result)).unwrap();
            assert_eq!(
                receipt["baseReceipt"]["outcome"],
                json!({"disposition": "succeeded", "recoveryDisposition": "not_required"})
            );
            assert_eq!(receipt["result"], *result);
            assert_eq!(durable(&home), settled("succeeded"));
        }

        #[test]
        fn a_rejected_proposal_settles_only_as_review_rejected() {
            let (home, _project) = setup("", declared());
            let run_command = |cmd| run(cmd, &home.conn, home.path(), host);
            let initial = run_command(dispatch(REVIEW)).unwrap();
            let (packet, result) = (&initial["packet"], &initial["result"]);
            assert_eq!(*result, review_aggregate(packet));
            assert_eq!(result["outcome"], "failed");
            assert_eq!(result["failedDependency"]["role"], "reviewer");
            assert_eq!(
                result["workers"][1]["failure"],
                json!({"code": "review_rejected", "proposalDigest": sha("")})
            );

            // The implementer's own success is not the result.
            let mut approved = result.clone();
            approved["outcome"] = json!("succeeded");
            approved.as_object_mut().unwrap().remove("failedDependency");
            approved["workers"][1] = json!({
                "profile": OUTCOME_FRAME, "outcome": "succeeded", "role": "reviewer",
                "assignmentDigest": result["workers"][1]["assignmentDigest"],
                "predecessorDigest": sha(""), "outputDigest": sha(""),
                "entryDigest": result["workers"][1]["entryDigest"]
            });
            let mut other_code = result.clone();
            other_code["workers"][1]["failure"]["code"] = json!("expectation_mismatch");
            let mut other_step = result.clone();
            other_step["failedDependency"]["role"] = json!("implementer");
            for (name, changed) in [
                ("approved", approved),
                ("other code", other_code),
                ("other step", other_step),
            ] {
                assert!(run_command(settle(REVIEW, &changed)).is_err(), "{name}");
                assert_eq!(durable(&home), live(), "{name}");
                no_receipt(&home);
            }

            let receipt = run_command(settle(REVIEW, result)).unwrap();
            assert_eq!(
                receipt["baseReceipt"]["outcome"],
                json!({
                    "disposition": "failed",
                    "partialFailures": [
                        {"step": "reviewer", "reason": "review_rejected", "recovered": false}
                    ],
                    "recoveryDisposition": "not_required"
                })
            );
            assert_eq!(receipt["result"], *result);
            assert_eq!(
                receipt["baseReceipt"]["resultDigest"]["value"],
                digest(result).unwrap()[7..]
            );
            assert_eq!(durable(&home), settled("failed"));
        }

        #[test]
        fn an_implementer_result_without_the_matching_review_never_settles() {
            let cases: [(&str, Forge); 12] = [
                ("no reviewer", |r| {
                    r["workers"].as_array_mut().unwrap().pop();
                }),
                ("the implementer twice", |r| {
                    r["workers"][1] = r["workers"][0].clone();
                }),
                ("a self-approval", |r| {
                    r["workers"][1]["role"] = json!("implementer");
                }),
                ("a review of another proposal", |r| {
                    r["workers"][1]["predecessorDigest"] =
                        json!(format!("sha256:{}", "c".repeat(64)));
                }),
                ("another proposal approved", |r| {
                    r["workers"][1]["outputDigest"] = json!(format!("sha256:{}", "c".repeat(64)));
                }),
                ("the implementer's assignment", |r| {
                    r["workers"][1]["assignmentDigest"] =
                        r["workers"][0]["assignmentDigest"].clone();
                }),
                ("a forged rejection", |r| {
                    r["outcome"] = json!("failed");
                    r["workers"][1]["outcome"] = json!("failed");
                }),
                ("another admitted set", |r| {
                    r["admittedDigest"] = json!(format!("sha256:{}", "c".repeat(64)))
                }),
                ("catalog v1", |r| r["catalogDigest"] = json!(CATALOG_V1)),
                ("the catalog v1 result profile", |r| {
                    r["profile"] = json!("psyche.automation.role-catalog-result.v1")
                }),
                ("no outcome", |r| {
                    r.as_object_mut().unwrap().remove("outcome");
                }),
                ("a verdict member", |r| {
                    r["workers"][1]["verdict"] = json!("approved")
                }),
            ];
            for (name, change) in cases {
                let (home, _project) = setup("public", declared());
                let host = forged(change);
                for _ in 0..2 {
                    assert_code(
                        run(dispatch(REVIEW), &home.conn, home.path(), &host).unwrap_err(),
                        ErrorCode::AdoptionReplayMismatch,
                    );
                }
                let packet = required_packet(&home.conn, KEY).unwrap();
                let mut result = review_aggregate(&packet);
                change(&mut result);
                assert_code(
                    run(settle(REVIEW, &result), &home.conn, home.path(), &host).unwrap_err(),
                    ErrorCode::AdoptionReplayMismatch,
                );
                assert_eq!(durable(&home), live(), "{name}");
                no_receipt(&home);
            }
        }

        #[test]
        fn a_self_review_an_unknown_role_and_a_widened_grant_are_refused_before_any_attempt() {
            let mut self_review = advert();
            self_review["workerEnrollment"]["workers"][1]["id"] = json!("worker:implementer");
            let mut one_executable = advert();
            one_executable["workerEnrollment"]["workers"][1]["executableDigest"] =
                advert()["workerEnrollment"]["workers"][0]["executableDigest"].clone();
            let mut two_implementers = advert();
            two_implementers["workerEnrollment"]["workers"][1]["role"] = json!("implementer");
            let mut unknown_role = advert();
            unknown_role["workerEnrollment"]["workers"][1]["role"] = json!("approver");
            let mut v1_role = advert();
            v1_role["workerEnrollment"]["workers"][1]["role"] = json!("verifier");
            let mut widened = advert();
            widened["workerEnrollment"]["workers"][1]["capabilities"] = json!(["analysis.read"]);
            let mut no_reviewer = advert();
            no_reviewer["workerEnrollment"]["workers"]
                .as_array_mut()
                .unwrap()
                .pop();
            let mut other_catalog = advert();
            other_catalog["workerEnrollment"]["catalogDigest"] = json!(CATALOG_V1);
            let adverts = [
                ("a self-review", self_review),
                ("one executable in both roles", one_executable),
                ("two implementers", two_implementers),
                ("an unknown role", unknown_role),
                ("a catalog v1 role", v1_role),
                ("a widened grant", widened),
                ("no reviewer", no_reviewer),
                ("a catalog v1 enrollment", other_catalog),
                (
                    "a host that supports only catalog v1",
                    json!({"workerEnrollment": advertised("unrestricted"), "supportedCatalogs": [CATALOG_V1]}),
                ),
                (
                    "no supported catalogs",
                    json!({"workerEnrollment": advertised("unrestricted")}),
                ),
                (
                    "a two-lane enrollment",
                    json!({"workerEnrollment": enrollment(), "supportedCatalogs": [CATALOG]}),
                ),
            ];
            for (name, advert) in adverts {
                let (home, _project) = setup("public", declared());
                let refusing = |_: &Path, _: &Value, mode: HostOperation| -> Result<Value> {
                    match mode {
                        HostOperation::NegotiatePair(_) => Ok(advert.clone()),
                        _ => panic!("no attempt may reach the host"),
                    }
                };
                assert_code(
                    run(dispatch(REVIEW), &home.conn, home.path(), refusing).unwrap_err(),
                    ErrorCode::CapabilityUnsupported,
                );
                let attempts: i64 = home
                    .conn
                    .query_row("SELECT count(*) FROM automation_attempts", [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(attempts, 0, "{name}");
            }
        }

        #[test]
        fn an_undeclared_or_other_restriction_is_never_admitted_and_no_result_settles() {
            for restrictions in [
                None,
                Some(json!({"implementer": "unrestricted"})),
                Some(json!({"implementer": "unrestricted", "reviewer": "read-only"})),
            ] {
                let (home, _project) = setup("public", restrictions.clone());
                for _ in 0..2 {
                    assert_code(
                        run(dispatch(REVIEW), &home.conn, home.path(), host).unwrap_err(),
                        ErrorCode::AdoptionReplayMismatch,
                    );
                }
                let packet = required_packet(&home.conn, KEY).unwrap();
                assert_code(
                    run(
                        settle(REVIEW, &review_aggregate(&packet)),
                        &home.conn,
                        home.path(),
                        host,
                    )
                    .unwrap_err(),
                    ErrorCode::AdoptionReplayMismatch,
                );
                assert_eq!(durable(&home), live(), "{restrictions:?}");
                no_receipt(&home);
            }
        }

        #[test]
        fn each_catalog_s_definition_declares_only_its_own_roles() {
            let v1 = json!({"profile": "coven.psyche.role-catalog.v1", "operation": "sha256-then-verify", "text": "public", "catalogDigest": CATALOG_V1});
            let create = |request: &Value, restrictions: &Value| {
                let home = Home::new();
                let project = tempfile::tempdir().unwrap();
                let mut definition = digest_definition(project.path(), "ACTIVE");
                definition["authority"]["psycheRequest"] = request.clone();
                definition["authority"]["psycheFamiliarRestrictions"] = restrictions.clone();
                let (_, outcome) = route_action_with_authority(
                    json!({"action": "coven.automations.definition.create.v1", "definition": definition, "adoptionKey": "setup:digest:1"}),
                    &home.conn,
                    &NoopSessionRuntime,
                    CommandAuthority::OwnerLocal,
                );
                outcome.accepted
            };
            assert!(create(&request("public"), &declared().unwrap()));
            assert!(create(
                &request("public"),
                &json!({"reviewer": "unrestricted"})
            ));
            for (request, restrictions) in [
                (request("public"), json!({"verifier": "unrestricted"})),
                (
                    request("public"),
                    json!({"digest": "unrestricted", "verifier": "unrestricted"}),
                ),
                (request("public"), json!({"approver": "unrestricted"})),
                (request("public"), json!({})),
                (request("public"), json!({"reviewer": "un restricted"})),
                (v1.clone(), declared().unwrap()),
                (v1.clone(), json!({"reviewer": "unrestricted"})),
                (pair_request(ORIGINAL, None), declared().unwrap()),
            ] {
                assert!(!create(&request, &restrictions), "{restrictions}");
            }
            // A request for another profile's operation or catalog is no definition at all.
            let mut crossed = request("public");
            crossed["operation"] = json!("sha256-then-verify");
            let mut v1_catalog = request("public");
            v1_catalog["catalogDigest"] = json!(CATALOG_V1);
            let mut v1_review = v1;
            v1_review["operation"] = json!("propose-then-review");
            for request in [crossed, v1_catalog, v1_review] {
                assert!(!create(&request, &json!(null)), "{request}");
            }
        }

        // One admission per working-role assignment.

        fn review_frame(packet: &Value, index: usize) -> Value {
            let honest = review_aggregate(packet);
            let dependency = (index == 1).then(|| digest(&honest["workers"][0]).unwrap());
            json!({
                "status": "worker_admission_challenge", "nonce": fresh_host_nonce(),
                "executionId": EXECUTION, "role": KEYS[index],
                "assignmentDigest": honest["workers"][index]["assignmentDigest"],
                "dependency": dependency
            })
        }

        fn asking_host<'a>(
            permits: &'a RefCell<Vec<Value>>,
            before: &'a dyn Fn(usize, &Value),
            frame: &'a dyn Fn(&Value, usize) -> Value,
        ) -> impl Fn(&Path, &Value, HostOperation) -> Result<Value> + 'a {
            move |home, packet, mode| {
                let file = home.join("observed");
                match mode {
                    HostOperation::NegotiatePair(profile) => {
                        assert_eq!(profile, REVIEW);
                        let mut advert = advert();
                        advert["workerAdmission"] = json!(WORKER_ADMISSION);
                        return Ok(advert);
                    }
                    HostOperation::Adopt(conn, delivery) => {
                        let sequence = delivery
                            .lanes
                            .as_ref()
                            .expect("negotiated worker admission");
                        let permit =
                            recovery::commit_issuance(conn, home, packet, &fresh_host_nonce())?;
                        recovery::deliver_issued(conn, home, packet, &permit, delivery, || Ok(()))?;
                        for (index, role) in KEYS.iter().enumerate() {
                            before(index, packet);
                            let request = frame(packet, index);
                            let mut released = None;
                            worker::admit(conn, home, packet, sequence, &request, |permit| {
                                assert!(!conn.is_autocommit());
                                std::fs::File::create_new(home.join(format!("entered-{role}")))?;
                                released = Some(permit.clone());
                                Ok(())
                            })?;
                            permits.borrow_mut().push(released.unwrap());
                        }
                        std::fs::write(&file, serde_json::to_vec(&review_aggregate(packet))?)?;
                    }
                    HostOperation::Lookup | HostOperation::Inspect => {}
                    _ => panic!("a working-role dispatch reached another host operation"),
                }
                let result: Value = serde_json::from_slice(&std::fs::read(file)?)?;
                if matches!(mode, HostOperation::Inspect) {
                    return Ok(json!({"result": result, "receiptId": null}));
                }
                Ok(result)
            }
        }

        fn entered(home: &Path) -> [bool; 2] {
            KEYS.map(|role| home.join(format!("entered-{role}")).exists())
        }

        #[test]
        fn each_working_lane_gets_one_permit_for_its_own_role_and_assignment() {
            let (home, _project) = setup("public", declared());
            let permits = RefCell::new(Vec::new());
            let initial = run(
                dispatch(REVIEW),
                &home.conn,
                home.path(),
                asking_host(&permits, &|_, _| {}, &review_frame),
            )
            .unwrap();
            let (packet, permits) = (&initial["packet"], permits.into_inner());
            let honest = review_aggregate(packet);
            assert_eq!(initial["result"], honest);
            assert_eq!(permits.len(), 2);
            for (index, permit) in permits.iter().enumerate() {
                let dependency = (index == 1).then(|| digest(&honest["workers"][0]).unwrap());
                assert_eq!(permit["profile"], "coven.psyche.worker-admission.v1");
                assert_eq!(permit["role"], KEYS[index]);
                assert_eq!(permit["executionId"], EXECUTION);
                assert_eq!(
                    permit["assignmentDigest"],
                    honest["workers"][index]["assignmentDigest"]
                );
                assert_eq!(permit["dependency"], json!(dependency));
            }
            assert_eq!(entered(home.path()), [true, true]);
            run(settle(REVIEW, &honest), &home.conn, home.path(), host).unwrap();
            assert_eq!(durable(&home), settled("succeeded"));
        }

        #[test]
        fn a_reviewer_lane_is_never_admitted_under_another_role_or_assignment() {
            fn as_implementer(packet: &Value, index: usize) -> Value {
                let mut frame = review_frame(packet, index);
                if index == 1 {
                    frame["role"] = json!("implementer");
                }
                frame
            }
            fn as_verifier(packet: &Value, index: usize) -> Value {
                let mut frame = review_frame(packet, index);
                if index == 1 {
                    frame["role"] = json!("verifier");
                }
                frame
            }
            fn implementers_assignment(packet: &Value, index: usize) -> Value {
                let mut frame = review_frame(packet, index);
                if index == 1 {
                    frame["assignmentDigest"] =
                        review_aggregate(packet)["workers"][0]["assignmentDigest"].clone();
                }
                frame
            }
            fn unbound(packet: &Value, index: usize) -> Value {
                let mut frame = review_frame(packet, index);
                if index == 1 {
                    frame["dependency"] = json!(null);
                }
                frame
            }
            let frames: [(&str, Frame); 4] = [
                ("the implementer's role", as_implementer),
                ("a catalog v1 role", as_verifier),
                ("the implementer's assignment", implementers_assignment),
                ("no dependency", unbound),
            ];
            for (name, frame) in frames {
                let (home, _project) = setup("public", declared());
                let permits = RefCell::new(Vec::new());
                let outcome = run(
                    dispatch(REVIEW),
                    &home.conn,
                    home.path(),
                    asking_host(&permits, &|_, _| {}, &frame),
                );
                assert!(outcome.is_err(), "{name}");
                assert_eq!(permits.borrow().len(), 1, "{name}");
                assert_eq!(entered(home.path()), [true, false], "{name}");
                assert!(!home.path().join("observed").exists(), "{name}");
                assert_eq!(durable(&home), live(), "{name}");
                no_receipt(&home);
            }
            // A catalog v1 role key is no first lane of this profile either.
            fn digest_role(packet: &Value, index: usize) -> Value {
                let mut frame = review_frame(packet, index);
                frame["role"] = json!(["digest", "verifier"][index]);
                frame
            }
            let (home, _project) = setup("public", declared());
            let permits = RefCell::new(Vec::new());
            let outcome = run(
                dispatch(REVIEW),
                &home.conn,
                home.path(),
                asking_host(&permits, &|_, _| {}, &digest_role),
            );
            assert!(outcome.is_err());
            assert!(permits.borrow().is_empty());
            assert_eq!(entered(home.path()), [false, false]);
            assert_eq!(durable(&home), live());
        }

        #[test]
        fn a_stop_between_the_working_lanes_withholds_the_reviewer() {
            let (home, _project) = setup("public", declared());
            let permits = RefCell::new(Vec::new());
            let stopped = run(
                dispatch(REVIEW),
                &home.conn,
                home.path(),
                asking_host(
                    &permits,
                    &|index, packet| {
                        if index == 1 {
                            assert_eq!(entered(home.path()), [true, false]);
                            let (code, error) = stop(&home, packet, "stop:between-review-lanes");
                            assert_eq!((code, error), (409, json!("CANCEL_PENDING")));
                        }
                    },
                    &review_frame,
                ),
            );
            assert_code(stopped.unwrap_err(), ErrorCode::CancelPending);
            assert_eq!(permits.borrow().len(), 1);
            assert_eq!(entered(home.path()), [true, false]);
            assert!(!home.path().join("observed").exists());
            assert_eq!(durable(&home), live());
            no_receipt(&home);
        }
    }
}
