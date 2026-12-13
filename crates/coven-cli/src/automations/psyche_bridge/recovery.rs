//! Issuance is committed before an admission permit may cross the child pipe.
//! A stored preparation alone cannot prove continuity across a restored backup.
use super::super::authority_keys::AuthorityKeyRecord;
use super::*;
use crate::timestamp::UtcTime;

pub(super) const SCHEMA: &str = "
CREATE TABLE automation_psyche_admission_v2 (
    adoption_key TEXT PRIMARY KEY NOT NULL REFERENCES automation_psyche_invocations_v1(adoption_key),
    stage TEXT NOT NULL CHECK(stage IN ('prepared','withheld','issuance_committed')),
    permit TEXT,
    CHECK ((stage = 'issuance_committed') = (permit IS NOT NULL))
);
CREATE TRIGGER automation_psyche_admission_transition BEFORE UPDATE ON automation_psyche_admission_v2
WHEN OLD.stage != 'prepared' OR NEW.stage = 'prepared' OR NEW.adoption_key != OLD.adoption_key
BEGIN SELECT RAISE(ABORT,'immutable Psyche admission decision'); END;
CREATE TRIGGER automation_psyche_admission_retained BEFORE DELETE ON automation_psyche_admission_v2
BEGIN SELECT RAISE(ABORT,'retained Psyche admission decision'); END;
CREATE TRIGGER automation_psyche_admission_unique BEFORE INSERT ON automation_psyche_admission_v2
WHEN NEW.stage != 'prepared' OR EXISTS(SELECT 1 FROM automation_psyche_admission_v2 WHERE adoption_key=NEW.adoption_key)
BEGIN SELECT RAISE(ABORT,'invalid Psyche admission preparation'); END;
";

pub(super) fn named_record(conn: &Connection, id: &str) -> Result<AuthorityKeyRecord> {
    authority_keys::inspect_record(conn, id)?
        .filter(|r| r.role == AuthorityKeyRole::DispatchAuthority)
        .ok_or_else(|| refused(ErrorCode::NotFound, "Unknown producer dispatch key."))
}
pub(super) fn public_pin(k: &AuthorityKeyRecord) -> Value {
    json!({"producerInstance":k.producer_instance_id,"role":k.role.as_str(),"keyId":k.key_id,"proofRef":k.proof_ref,"publicKeyDerHex":k.public_key_der_hex,"validFrom":k.valid_from.millis_z(),"validUntil":k.valid_until.map(|t|t.millis_z()),"revokedAt":k.revoked_at.map(|t|t.millis_z())})
}
fn signer_id(packet: &Value) -> Result<&str> {
    packet["invocation"]["authentication"]["keyId"]
        .as_str()
        .context("missing packet signer")
}
fn key(packet: &Value) -> Result<&str> {
    packet["invocation"]["invocationKey"]
        .as_str()
        .context("missing invocation key")
}

pub(super) fn require_original_signer(
    conn: &Connection,
    home: &Path,
    packet: &Value,
) -> Result<()> {
    let unavailable = || {
        refused(ErrorCode::AuthorityRequired, "Original dispatch signer is unavailable. Preserve the attempt and inspect its historical pin.")
    };
    let original = named_record(conn, signer_id(packet)?).map_err(|_| unavailable())?;
    if original.revoked_at.is_some()
        || original.valid_until.is_some()
        || original.valid_from > UtcTime::now()
    {
        return Err(unavailable());
    }
    let signing_key =
        authority_keys::existing_signing_key(conn, home, AuthorityKeyRole::DispatchAuthority)
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
    if signing_key.record().key_id != original.key_id {
        return Err(unavailable());
    }
    Ok(())
}

enum Admission {
    Unknown,
    Unreadable,
    Prepared,
    Withheld,
    Issued(Value),
}
fn admission(conn: &Connection, packet: &Value) -> Result<Admission> {
    if !matches!(
        schema::generation(conn)?,
        schema::Generation::Recovery
            | schema::Generation::Protected
            | schema::Generation::Recoverable
    ) {
        return Ok(Admission::Unknown);
    }
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT stage,permit FROM automation_psyche_admission_v2 WHERE adoption_key=?1",
            [key(packet)?],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match row {
        None => Ok(Admission::Unknown),
        Some((stage, None)) if stage == "prepared" => Ok(Admission::Prepared),
        Some((stage, None)) if stage == "withheld" => Ok(Admission::Withheld),
        Some((stage, Some(raw))) if stage == "issuance_committed" => Ok(serde_json::from_str(&raw)
            .map(Admission::Issued)
            .unwrap_or(Admission::Unreadable)),
        _ => Ok(Admission::Unreadable),
    }
}

/// Whether the host permit was durably issued. No worker is admitted before it.
pub(super) fn is_issued(conn: &Connection, packet: &Value) -> Result<bool> {
    Ok(matches!(admission(conn, packet)?, Admission::Issued(_)))
}

pub(super) fn is_withheld(conn: &Connection, packet: &Value) -> Result<bool> {
    Ok(matches!(admission(conn, packet)?, Admission::Withheld))
}

pub(super) fn record_withholding(conn: &Connection, packet: &Value) -> Result<()> {
    // Only the fresh issuer calls this after its child exits or is reaped. If
    // issuance committed, even a failed pipe write can no longer prove non-entry.
    crate::store::durable_transaction(conn, || {
        ensure_same(&required_packet(conn, key(packet)?)?, packet)?;
        let withheld=conn.execute("UPDATE automation_psyche_admission_v2 SET stage='withheld' WHERE adoption_key=?1 AND stage='prepared'", [key(packet)?])?;
        if withheld == 1 {
            super::stop::acknowledge_withheld(conn, packet)?;
        }
        Ok(())
    })
}

pub(super) fn commit_issuance(
    conn: &Connection,
    home: &Path,
    packet: &Value,
    nonce: &str,
) -> Result<Value> {
    ensure!(
        conn.is_autocommit(),
        "admission issuance needs an independent durable commit"
    );
    let permit = crate::store::durable_transaction(conn, || {
        let permit = host_admission(conn, home, packet, nonce)?;
        ensure!(conn.execute("UPDATE automation_psyche_admission_v2 SET stage='issuance_committed',permit=?2 WHERE adoption_key=?1 AND stage='prepared'",
            params![key(packet)?,serde_json::to_string(&permit)?])? == 1, "admission issuance already fenced");
        Ok(permit)
    })?;
    crate::store::durable_barrier(conn)?;
    Ok(permit)
}

pub(super) fn deliver_issued<T>(
    conn: &Connection,
    home: &Path,
    packet: &Value,
    permit: &Value,
    delivery: &Delivery,
    deliver: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let gate = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    ensure!(
        matches!(admission(&gate, packet)?,Admission::Issued(saved) if &saved == permit),
        "issuance evidence unavailable"
    );
    super::stop::check(&gate, packet)?;
    authorize_host_entry(&gate, packet)?;
    require_original_signer(&gate, home, packet)?;
    let issued = permit["issuedAt"]
        .as_str()
        .context("missing permit time")?
        .parse::<UtcTime>()?;
    let until = packet["executionBinding"]["authorization"]["validUntil"]
        .as_str()
        .context("missing grant expiry")?
        .parse::<UtcTime>()?;
    let now = UtcTime::now();
    ensure!(
        issued <= now && now < issued + jiff::SignedDuration::from_secs(10) && now < until,
        "admission expired"
    );
    // Keep process-local knowledge across a lost response or externally restored image.
    delivery.started.set(true);
    let response = deliver()?;
    gate.commit()?;
    Ok(response)
}

fn verify_issuance(conn: &Connection, packet: &Value, permit: &Value) -> Result<()> {
    let inv = &packet["invocation"];
    let auth: AuthorityAuthentication = serde_json::from_value(permit["authentication"].clone())?;
    ensure!(
        permit["profile"] == HOST_ADMISSION
            && permit["audience"] == "psyche.automation.v1"
            && [
                "producerInstance",
                "invocationKey",
                "attemptId",
                "requestDigest",
                "bindingDigest"
            ]
            .iter()
            .all(|&field| permit[field] == inv[field])
            && permit["invocationDigest"]
                == format!(
                    "sha256:{}",
                    inv["integrity"]["value"]
                        .as_str()
                        .context("missing invocation digest")?
                )
            && auth.key_id.as_str() == signer_id(packet)?
            && permit["authentication"]["proofRef"] == inv["authentication"]["proofRef"],
        "admission correlation mismatch"
    );
    validate_integrity(
        permit,
        &serde_json::from_value(permit["integrity"].clone())?,
        &auth,
        b"opencoven:coven-psyche-host-admission:v1",
    )?;
    super::super::ed25519_trust::authenticate_authority_object(
        &authority_keys::trusted_keys(conn, AuthorityKeyRole::DispatchAuthority)?,
        &auth,
        &serde_json::from_value(packet["executionBinding"]["producer"].clone())?,
        &serde_json::from_value(permit["issuedAt"].clone())?,
    )?;
    Ok(())
}

pub(super) fn check_observation(conn: &Connection, packet: &Value) -> Result<()> {
    match admission(conn, packet)? {
        Admission::Unreadable | Admission::Prepared | Admission::Withheld => Err(refused(
            ErrorCode::IllegalTransition,
            "Host observation disagrees with producer issuance. Preserve both stores.",
        )),
        Admission::Issued(permit) => verify_issuance(conn, packet, &permit).map_err(|_| {
            refused(
                ErrorCode::AuthorityRequired,
                "Retained host admission cannot be authenticated.",
            )
        }),
        Admission::Unknown if packet["invocation"]["profile"] == OUTCOME_PAIR_PROFILE => {
            Err(refused(
                ErrorCode::AuthorityRequired,
                "Missing original checker admission.",
            ))
        }
        Admission::Unknown => Ok(()), // Legacy packets can be settled only with the independently observed result.
    }
}

pub(super) fn reconcile(
    conn: &Connection,
    home: &Path,
    adoption_key: &str,
    profile: &str,
    mut exchange: impl FnMut(&Path, &Value, HostOperation<'_>) -> Result<Value>,
) -> Result<Value> {
    let packet = stored_packet(conn, adoption_key)?
        .ok_or_else(|| refused(ErrorCode::NotFound, "Unknown Psyche invocation."))?;
    check_packet_profile(&packet, profile)?;
    let registered = checker::verify(conn, adoption_key, &packet);
    let observed = registered
        .as_ref()
        .ok()
        .map(|()| exchange(home, &packet, HostOperation::Inspect));
    let tx = conn.unchecked_transaction()?;
    ensure!(
        stored_packet(&tx, adoption_key)?.as_ref() == Some(&packet),
        "producer packet changed"
    );
    let receipt_id: Option<String> = tx
        .query_row(
            "SELECT receipt_id FROM automation_psyche_results_v1 WHERE adoption_key=?1",
            [adoption_key],
            |row| row.get(0),
        )
        .optional()?;
    // Never use an unverified packet to select another invocation's admission,
    // signer or stop metadata. Report only the requested key and retained ID.
    if registered.is_err() || checker::verify(&tx, adoption_key, &packet).is_err() {
        let revoked: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM automation_attempts a
             JOIN automation_authority_keys k ON k.key_id=json_extract(a.authority_extension_json,'$.executionBinding.authentication.keyId')
             WHERE a.adoption_key=?1 AND k.revoked_at IS NOT NULL)",
            [adoption_key], |row| row.get(0))?;
        tx.commit()?;
        return Ok(json!({
            "profile":"coven.psyche.recovery.v1", "invocationKey":adoption_key,
            "disposition":if receipt_id.is_some() {"retained_receipt_unverified"} else {"indeterminate"},
            "admission":"unknown", "permitVerification":"unverified", "permitDigest":null,
            "attemptId":null, "signerStatus":if revoked {"revoked"} else {"unknown"},
            "signerKeyId":null, "hostStatus":"unavailable", "hostReceiptId":null,
            "receiptId":receipt_id, "receipt":null, "result":null, "stop":null
        }));
    }
    let observed = if profile == OUTCOME_PAIR_PROFILE {
        check_observation(&tx, &packet)
            .and_then(|()| observed.context("missing checker exchange")?)
    } else {
        observed.context("missing checker exchange")?
    };
    let admission = admission(&tx, &packet)?;
    let signer = named_record(&tx, signer_id(&packet)?).ok();
    let signer_status = match &signer {
        None => "unknown",
        Some(r) if r.revoked_at.is_some() => "revoked",
        Some(r) if r.valid_until.is_some() => "retired",
        Some(_) => "current",
    };
    let receipt = read_receipt(&tx, home, &packet, adoption_key);
    let (stage, commitment) = match &admission {
        Admission::Unknown => ("unknown", None),
        Admission::Unreadable => ("unreadable", None),
        Admission::Prepared => ("prepared", None),
        Admission::Withheld => ("withheld", None),
        Admission::Issued(permit) => ("issuance_committed", Some(digest(permit)?)),
    };
    let permit_status = match &admission {
        Admission::Issued(permit) if verify_issuance(&tx, &packet, permit).is_ok() => {
            "authenticated"
        }
        Admission::Issued(_) | Admission::Unreadable => "unverified",
        _ => "not_recorded",
    };
    let (host_status, result, host_receipt) = match observed {
        Ok(observation) if validate_result(&packet, &observation["result"]).is_ok() => (
            "result_available",
            Some(observation["result"].clone()),
            observation["receiptId"].as_str().map(str::to_owned),
        ),
        Ok(_) => ("conflict", None, None),
        Err(e) => (
            match e.downcast_ref::<host::LookupFailure>() {
                Some(host::LookupFailure::NotFound) => "not_found",
                Some(host::LookupFailure::Indeterminate) => "indeterminate",
                // Reported, never settled from here: only the live answer confirms a stop.
                Some(host::LookupFailure::Terminated(_)) => "worker_terminated",
                None => "unavailable",
            },
            None,
            None,
        ),
    };
    let conflict = host_status == "conflict"
        || (host_receipt.is_some() && host_receipt != receipt_id)
        || ((result.is_some() || receipt_id.is_some())
            && matches!(admission, Admission::Prepared | Admission::Withheld))
        || receipt
            .as_ref()
            .ok()
            .and_then(|v| v.as_ref())
            .is_some_and(|r| result.as_ref().is_some_and(|value| value != &r["result"]));
    let disposition = if conflict {
        "evidence_conflict"
    } else if receipt.as_ref().is_ok_and(|r| r.is_some()) {
        "verified_receipt"
    } else if receipt_id.is_some() {
        "retained_receipt_unverified"
    } else if permit_status == "unverified" && signer_status == "current" {
        "issuance_unverified"
    } else if result.is_some() && signer_status == "current" {
        "result_available"
    } else if result.is_some() {
        "original_signer_unavailable"
    } else if matches!(admission, Admission::Withheld) {
        "permit_withheld"
    } else {
        "indeterminate"
    };
    let verified_effect = result.is_some() || receipt.as_ref().is_ok_and(|r| r.is_some());
    let stop = super::stop::projection(&tx, &packet, conflict, verified_effect)?;
    tx.commit()?;
    Ok(
        json!({"profile":"coven.psyche.recovery.v1","stop":stop,"disposition":disposition,"admission":stage,"permitDigest":commitment,"permitVerification":permit_status,"attemptId":packet["invocation"]["attemptId"],"invocationKey":adoption_key,"signerStatus":signer_status,"signerKeyId":signer_id(&packet)?,"hostStatus":host_status,"hostReceiptId":host_receipt,"receiptId":receipt_id,"receipt":receipt.ok().flatten(),"result":result}),
    )
}
