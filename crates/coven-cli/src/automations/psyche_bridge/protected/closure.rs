//! A separate owner-private journal fences issued signatures across database restore.
use super::*;
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
};
pub(crate) const CLOSE: &str = "coven.psyche.protected-close.v1";
const ISSUE: &str = "coven.psyche.protected-issuance.v1";
const RECEIPT: &str = "coven.psyche.protected-close-receipt.v1";
const CLOSE_DOMAIN: &[u8] = b"opencoven:coven-psyche-protected-close:v1";
const ISSUE_DOMAIN: &[u8] = b"opencoven:coven-psyche-protected-issuance:v1";
const RECEIPT_DOMAIN: &[u8] = b"opencoven:coven-psyche-protected-close-receipt:v1";
const FIELDS: [&str; 10] = [
    "producerInstance",
    "invocationId",
    "attemptId",
    "graphId",
    "laneId",
    "stepId",
    "operation",
    "scopeDigest",
    "requestDigest",
    "approvalRef",
];
pub(in super::super) const DDL:&str="
CREATE TABLE IF NOT EXISTS automation_psyche_protected_decisions_v2(adoption_key TEXT PRIMARY KEY NOT NULL REFERENCES automation_psyche_protected_requests_v1(adoption_key), packet TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS automation_psyche_protected_receipts_v2(parent_key TEXT PRIMARY KEY NOT NULL REFERENCES automation_psyche_invocations_v1(adoption_key), extension TEXT NOT NULL);
CREATE TRIGGER IF NOT EXISTS immutable_protected_decisions_v2 BEFORE UPDATE ON automation_psyche_protected_decisions_v2 BEGIN SELECT RAISE(ABORT,'immutable protected decision'); END;
CREATE TRIGGER IF NOT EXISTS retain_protected_decisions_v2 BEFORE DELETE ON automation_psyche_protected_decisions_v2 BEGIN SELECT RAISE(ABORT,'retained protected decision'); END;
CREATE TRIGGER IF NOT EXISTS immutable_protected_receipts_v2 BEFORE UPDATE ON automation_psyche_protected_receipts_v2 BEGIN SELECT RAISE(ABORT,'immutable protected receipt'); END;
CREATE TRIGGER IF NOT EXISTS retain_protected_receipts_v2 BEFORE DELETE ON automation_psyche_protected_receipts_v2 BEGIN SELECT RAISE(ABORT,'retained protected receipt'); END;";
fn ambiguous() -> anyhow::Error {
    refused(
        ErrorCode::AmbiguousRetryForbidden,
        "Protected decision continuity is unavailable.",
    )
}
fn directory(home: &Path, pending: &Value) -> Result<PathBuf> {
    Ok(home.join("protected-continuity-v1").join(
        digest(pending)?
            .strip_prefix("sha256:")
            .ok_or_else(mismatch)?,
    ))
}
#[cfg(unix)]
fn identity(conn: &Connection) -> Result<Value> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(conn.path().ok_or_else(ambiguous)?)?;
    Ok(json!([m.dev(), m.ino()]))
}
#[cfg(not(unix))]
fn identity(_: &Connection) -> Result<Value> {
    Err(ambiguous())
}
fn write_state(dir: &Path, value: &Value, initial: bool) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, value)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    if initial {
        tmp.persist_noclobber(dir.join("state"))
            .map_err(|_| ambiguous())?;
    } else {
        tmp.persist(dir.join("state")).map_err(|_| ambiguous())?;
    }
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}
fn anchor(dir: &Path, name: &str) -> Result<Value> {
    let f = fs::File::open(dir.join(name)).map_err(|_| ambiguous())?;
    ensure!(
        f.metadata()?.len() <= 262144,
        "oversize continuity evidence"
    );
    Ok(serde_json::from_reader(f.take(262145))?)
}
pub(super) fn enroll(conn: &Connection, home: &Path, pending: &Value) -> Result<()> {
    let dir = directory(home, pending)?;
    let root = dir.parent().ok_or_else(ambiguous)?;
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::DirBuilderExt;
        let mut permissions = fs::DirBuilder::new();
        permissions.mode(0o700);
        permissions
    };
    #[cfg(not(unix))]
    let permissions = fs::DirBuilder::new();
    if !root.exists() {
        permissions.create(root)?;
        fs::File::open(home)?.sync_all()?;
    }
    permissions.create(&dir)?;
    fs::File::open(root)?.sync_all()?;
    write_state(
        &dir,
        &json!({"pendingDigest":digest(pending)?,"database":identity(conn)?,"decision":null,"issued":false}),
        true,
    )
}
fn live_state(conn: &Connection, home: &Path, pending: &Value) -> Result<(PathBuf, Value)> {
    let dir = directory(home, pending)?;
    let state = anchor(&dir, "state")?;
    if state.as_object().is_none_or(|o| o.len() != 4)
        || state["pendingDigest"] != digest(pending)?
        || state["database"] != identity(conn)?
        || !(state["decision"].is_object() || state.get("decision") == Some(&Value::Null))
        || !(state["issued"] == false || state["issued"].is_object())
    {
        return Err(ambiguous());
    }
    Ok((dir, state))
}
/// Only an original, positively enrolled, unspent request may be projected as pending.
/// A restored SQL snapshot must not conceal a decision in the independent journal.
pub(super) fn require_unspent(conn: &Connection, home: &Path, pending: &Value) -> Result<()> {
    let (_, state) = live_state(conn, home, pending).map_err(|_| ambiguous())?;
    if state.get("decision") != Some(&Value::Null) || state["issued"] != false {
        return Err(ambiguous());
    }
    Ok(())
}
// Commit the complete signed consent and its exact reservation in the same
// filesystem transition. No reservation may reach the worker from this path.
pub(super) fn commit_approval(
    conn: &Connection,
    home: &Path,
    key: &str,
    row: &Record,
    approval: &Value,
    bundle: &Value,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    let pending = &row.response["packet"];
    let (dir, mut state) = live_state(conn, home, pending)?;
    if state.get("decision") != Some(&Value::Null)
        || state["issued"] != false
        || retained(conn, key, row)?.is_some()
    {
        return Err(ambiguous());
    }
    let reservation = sign_decision(conn, home, row, "reserved", now)?;
    if reservation["reservedAt"] != approval["issuedAt"]
        || bundle["approval"]["issued_at"] != approval["issuedAt"]
    {
        return Err(mismatch());
    }
    state["decision"] = reservation.clone();
    state["issued"] = json!({"packet":approval,"bundle":bundle});
    write_state(&dir, &state, false)?;
    insert(conn, key, &reservation)
}
fn insert(conn: &Connection, key: &str, packet: &Value) -> Result<()> {
    conn.execute(
        "INSERT INTO automation_psyche_protected_decisions_v2 VALUES(?1,?2)",
        params![key, packet.to_string()],
    )?;
    Ok(())
}
fn signature_kind(kind: &str) -> Result<(&'static str, &'static [u8], &'static str)> {
    match kind {
        "reserved" => Ok((ISSUE, ISSUE_DOMAIN, "reservedAt")),
        "withdrawn" | "expired" => Ok((CLOSE, CLOSE_DOMAIN, "closedAt")),
        _ => Err(mismatch()),
    }
}
fn stamp(value: &Value, k: &str) -> Result<chrono::DateTime<Utc>> {
    Ok(text(value, k)?.parse()?)
}
fn verify(conn: &Connection, row: &Record, packet: &Value, kind: &str) -> Result<()> {
    let pending = &row.response["packet"];
    let (profile, domain, time) = signature_kind(kind)?;
    let when = stamp(packet, time)?;
    if pending["profile"] != RECOVERABLE_PROFILE
        || packet["profile"] != profile
        || packet["pendingDigest"] != digest(pending)?
        || FIELDS.iter().any(|f| packet[*f] != pending[*f])
        || packet["authentication"]["keyId"] != pending["authentication"]["keyId"]
        || packet["authentication"]["proofRef"] != pending["authentication"]["proofRef"]
        || when < stamp(pending, "issuedAt")?
        || when > Utc::now()
        || (kind == "expired" && when < stamp(pending, "expiresAt")?)
        || (kind == "reserved" && when >= stamp(pending, "expiresAt")?)
        || (kind != "reserved" && packet["outcome"] != kind)
        || packet
            .as_object()
            .is_none_or(|o| o.len() != if kind == "reserved" { 15 } else { 16 })
    {
        return Err(mismatch());
    }
    let parent = required_packet(conn, row.parent.as_deref().ok_or_else(mismatch)?)?;
    verify_signed(conn, packet, &parent, domain, time)
}
pub(super) fn retained(conn: &Connection, key: &str, row: &Record) -> Result<Option<Value>> {
    if row.response["packet"]["profile"] != RECOVERABLE_PROFILE {
        return Ok(None);
    }
    let stored = conn
        .query_row(
            "SELECT packet FROM automation_psyche_protected_decisions_v2 WHERE adoption_key=?1",
            [key],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    stored
        .map(|s| {
            let p: Value = serde_json::from_str(&s)?;
            let kind = if p["profile"] == ISSUE {
                "reserved"
            } else {
                text(&p, "outcome")?
            };
            verify(conn, row, &p, kind)?;
            Ok(p)
        })
        .transpose()
}
// A decision signature may leave the process only after this journal is durable.
// An interrupted transaction can recover only the exact journaled signature.
fn sign_decision(
    conn: &Connection,
    home: &Path,
    row: &Record,
    kind: &str,
    now: chrono::DateTime<Utc>,
) -> Result<Value> {
    let pending = &row.response["packet"];
    let (profile, domain, time) = signature_kind(kind)?;
    let mut packet = json!({"profile":profile,"pendingDigest":digest(pending)?});
    for f in FIELDS {
        packet[f] = pending[f].clone();
    }
    packet[time] = json!(now.millis_z());
    if kind != "reserved" {
        packet["outcome"] = json!(kind);
    }
    TrustedAuthority::new(conn, home, now).seal(&mut packet, domain)?;
    verify(conn, row, &packet, kind)?;
    Ok(packet)
}
fn decide(conn: &Connection, home: &Path, key: &str, row: &Record, kind: &str) -> Result<Value> {
    let pending = &row.response["packet"];
    let (dir, mut state) = live_state(conn, home, pending)?;
    if state["issued"] != false {
        return Err(ambiguous());
    }
    let packet = if state["decision"].is_object() {
        state["decision"].clone()
    } else {
        let packet = sign_decision(conn, home, row, kind, Utc::now())?;
        state["decision"] = packet.clone();
        write_state(&dir, &state, false)?;
        packet
    };
    verify(conn, row, &packet, kind)?;
    insert(conn, key, &packet)?;
    Ok(packet)
}
pub(super) fn reserve(
    conn: &Connection,
    home: &Path,
    key: &str,
    row: &Record,
    approval: &Value,
    endpoint: &host::Installed,
) -> Result<()> {
    let packet = retained(conn, key, row)?.ok_or_else(ambiguous)?;
    verify(conn, row, &packet, "reserved")?;
    if packet["reservedAt"] != approval["issuedAt"]
        || approved_packet(conn, key)?.as_ref() != Some(approval)
    {
        return Err(ambiguous());
    }
    confirm_before_expiry(
        &packet,
        approval,
        || endpoint.exchange(home, &packet, HostOperation::ProtectedReserve),
        Utc::now,
    )
}

// Read the clock after the synchronous acknowledgement. The worker may have
// reserved the request while the signed authorization expired in transit.
fn confirm_before_expiry(
    reservation: &Value,
    approval: &Value,
    receive: impl FnOnce() -> Result<Value>,
    clock: impl FnOnce() -> chrono::DateTime<Utc>,
) -> Result<()> {
    let observed = receive().map_err(|_| ambiguous())?;
    if observed["status"] != "reserved"
        || !same_step(reservation, &observed)
        || observed.get("decisionRef") != Some(&Value::Null)
    {
        return Err(ambiguous());
    }
    if clock() >= stamp(approval, "expiresAt")? {
        return Err(denied());
    }
    Ok(())
}
pub(super) fn close(
    conn: &Connection,
    home: &Path,
    key: &str,
    kind: &str,
    approval: &str,
    scope: &str,
    attempt: &str,
) -> Result<Value> {
    let row = record(conn, key)?.ok_or_else(missing)?;
    let pending = &row.response["packet"];
    if pending["profile"] != RECOVERABLE_PROFILE
        || pending["approvalRef"] != approval
        || pending["scopeDigest"] != scope
        || pending["attemptId"] != attempt
    {
        return Err(mismatch());
    }
    if approved_packet(conn, key)?.is_some() || threads_decisions::consumed(conn, &row.decision_id)?
    {
        return Err(ambiguous());
    }
    if let Some(packet) = retained(conn, key, &row)? {
        verify(conn, &row, &packet, kind)?;
        return Ok(packet);
    }
    let parent = original(conn, home, row.parent.as_deref().ok_or_else(denied)?)?;
    if parent["result"]["executionId"] != pending["graphId"]
        || parent["result"]["workers"][1]["assignmentDigest"] != pending["laneId"]
    {
        return Err(mismatch());
    }
    if kind == "withdrawn" {
        let (definition, digest) = definition_at_revision(conn, &row.routine, row.revision)?;
        let binding = &parent["packet"]["executionBinding"];
        parent_context(conn, home, binding, &definition)?;
        let current = owner_grants::authorize_scheduled_dispatch(
            conn,
            &row.routine,
            row.revision,
            Utc::now(),
            TimeDelta::minutes(5),
        )?
        .map_err(|_| denied())?;
        let d = threads_decisions::recorded(conn, &row.decision_id)?.map_err(|_| denied())?;
        check_owner(
            &d.request,
            &binding["principal"]["principalId"],
            &current.principal_id,
            &current.grant.request_digest,
            &digest,
        )?;
    }
    let observed =
        host::Installed::prepare(home)?.exchange(home, pending, HostOperation::ProtectedLookup)?;
    if observed["status"] != "pending"
        || !same_step(pending, &observed)
        || observed.get("decisionRef") != Some(&Value::Null)
    {
        return Err(ambiguous());
    }
    decide(conn, home, key, &row, kind)
}
fn check_owner(
    request: &Value,
    parent_principal: &Value,
    principal: &str,
    grant_digest: &str,
    definition_digest: &str,
) -> Result<()> {
    if request["principal"]["authorization_proof_ref"] != format!("owner-grant:{grant_digest}")
        || request["principal"]["id"] != principal
        || parent_principal != principal
        || request["automation"]["definition_digest"] != format!("sha256:{definition_digest}")
    {
        return Err(denied());
    }
    Ok(())
}
pub(super) fn check_ack(packet: &Value, observed: &Value) -> Result<()> {
    if observed["status"] != "closed"
        || !same_step(packet, observed)
        || observed["closureDigest"] != digest(packet)?
        || observed["outcome"] != packet["outcome"]
        || observed["closedAt"] != packet["closedAt"]
        || observed.get("decisionRef") != Some(&Value::Null)
    {
        return Err(ambiguous());
    }
    Ok(())
}
pub(in super::super) fn attach(
    conn: &Connection,
    home: &Path,
    key: &str,
    base: &Value,
    closure: &Value,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    let mut extension = json!({"profile":RECEIPT,"producerInstance":closure["producerInstance"],"receiptId":base["baseReceipt"]["receiptId"],"receiptDigest":digest(base)?,"closureDigest":digest(closure)?});
    TrustedAuthority::new(conn, home, now).seal(&mut extension, RECEIPT_DOMAIN)?;
    conn.execute(
        "INSERT INTO automation_psyche_protected_receipts_v2 VALUES(?1,?2)",
        params![key, extension.to_string()],
    )?;
    Ok(())
}
pub(in super::super) fn restore_receipt(
    conn: &Connection,
    home: &Path,
    key: &str,
    base: &mut Value,
) -> Result<()> {
    if schema::generation(conn)? != schema::Generation::Recoverable {
        return Ok(());
    }
    let entry = conn
        .query_row(
            "SELECT adoption_key FROM automation_psyche_protected_requests_v1 WHERE parent_key=?1",
            [key],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let ext = conn
        .query_row(
            "SELECT extension FROM automation_psyche_protected_receipts_v2 WHERE parent_key=?1",
            [key],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let Some(entry) = entry else {
        ensure!(ext.is_none(), "orphaned closure receipt");
        return Ok(());
    };
    let row = record(conn, &entry)?.ok_or_else(missing)?;
    if row.response["packet"]["profile"] != RECOVERABLE_PROFILE {
        ensure!(ext.is_none(), "unexpected closure receipt");
        return Ok(());
    }
    let decision = retained(conn, &entry, &row)?.ok_or_else(ambiguous)?;
    if decision["profile"] == ISSUE {
        ensure!(
            ext.is_none() && approved_packet(conn, &entry)?.is_some(),
            "incomplete approved receipt"
        );
        return Ok(());
    }
    if approved_packet(conn, &entry)?.is_some()
        || threads_decisions::consumed(conn, &row.decision_id)?
    {
        return Err(ambiguous());
    }
    let observed = host::Installed::prepare(home)?.exchange(
        home,
        &row.response["packet"],
        HostOperation::ProtectedLookup,
    )?;
    check_ack(&decision, &observed)?;
    let extension: Value = serde_json::from_str(&ext.ok_or_else(ambiguous)?)?;
    if extension.as_object().is_none_or(|o| o.len() != 7)
        || extension["profile"] != RECEIPT
        || extension["producerInstance"] != decision["producerInstance"]
        || extension["receiptId"] != base["baseReceipt"]["receiptId"]
        || extension["closureDigest"] != digest(&decision)?
        || extension["receiptDigest"] != digest(base)?
        || extension["authentication"]["keyId"] != decision["authentication"]["keyId"]
        || extension["authentication"]["proofRef"] != decision["authentication"]["proofRef"]
    {
        return Err(mismatch());
    }
    let auth: AuthorityAuthentication =
        serde_json::from_value(extension["authentication"].clone())?;
    validate_integrity(
        &extension,
        &serde_json::from_value(extension["integrity"].clone())?,
        &auth,
        RECEIPT_DOMAIN,
    )?;
    super::super::super::ed25519_trust::authenticate_authority_object(
        &authority_keys::trusted_keys(conn, AuthorityKeyRole::DispatchAuthority)?,
        &auth,
        &serde_json::from_value(base["packet"]["executionBinding"]["producer"].clone())?,
        &serde_json::from_value(base["baseReceipt"]["producedAt"].clone())?,
    )?;
    base["protectedClosure"] = extension;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn withdrawal_requires_original_owner_grant_for_the_same_definition() {
        let request = json!({"principal":{"id":"owner","authorization_proof_ref":"owner-grant:original"},"automation":{"definition_digest":"sha256:definition"}});
        assert!(check_owner(&request, &json!("owner"), "owner", "original", "definition").is_ok());
        assert!(check_owner(
            &request,
            &json!("owner"),
            "owner",
            "replacement",
            "definition"
        )
        .is_err());
        assert!(check_owner(&request, &json!("other"), "owner", "original", "definition").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn copied_database_and_missing_journal_cannot_reenroll() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE evidence (id INTEGER PRIMARY KEY)")
            .unwrap();
        let pending = json!({"profile":RECOVERABLE_PROFILE,"test":"original"});
        enroll(&conn, home.path(), &pending).unwrap();
        let (dir, mut state) = live_state(&conn, home.path(), &pending).unwrap();
        assert_eq!(state["issued"], false);
        assert!(require_unspent(&conn, home.path(), &pending).is_ok());
        let copy = home.path().join("copy");
        fs::copy(&path, &copy).unwrap();
        assert!(live_state(&Connection::open(copy).unwrap(), home.path(), &pending).is_err());
        state["decision"] = json!({"profile":ISSUE});
        state["issued"] = json!({"packet":{"phase":"approved"},"bundle":{"approval":{}}});
        write_state(&dir, &state, false).unwrap();
        // Reopen the original store after an in-place rollback of its contents.
        let prior = fs::read(&path).unwrap();
        conn.execute("INSERT INTO evidence VALUES(1)", []).unwrap();
        drop(conn);
        fs::write(&path, prior).unwrap();
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM evidence", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(live_state(&conn, home.path(), &pending).unwrap().1, state);
        assert!(require_unspent(&conn, home.path(), &pending).is_err());
        fs::remove_file(dir.join("state")).unwrap();
        assert!(live_state(&conn, home.path(), &pending).is_err());
        assert!(enroll(&conn, home.path(), &pending).is_err());
    }

    #[test]
    fn delayed_reservation_acknowledgement_cannot_deliver_expired_approval() {
        let before = "2026-01-02T00:00:00Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        let deadline = before + TimeDelta::seconds(5);
        let clock = std::cell::Cell::new(before);
        let packet = json!({"attemptId":"attempt","graphId":"graph","laneId":"lane","stepId":"step","approvalRef":"approval"});
        let mut approval = packet.clone();
        approval["issuedAt"] = json!(before.millis_z());
        approval["expiresAt"] = json!(deadline.millis_z());
        let mut ack = packet.clone();
        ack["status"] = json!("reserved");
        ack["decisionRef"] = Value::Null;
        assert!(
            confirm_before_expiry(&packet, &approval, || Ok(ack.clone()), || clock.get()).is_ok()
        );
        let mut deliveries = 0;
        let refused = confirm_before_expiry(
            &packet,
            &approval,
            || {
                clock.set(deadline);
                Ok(ack)
            },
            || clock.get(),
        )
        .map(|()| deliveries += 1);
        assert!(refused.is_err());
        assert_eq!(deliveries, 0);
    }
    #[test]
    fn closure_acknowledges_exact_signed_packet_and_outcome() {
        let packet = json!({"attemptId":"attempt","graphId":"graph","laneId":"lane","stepId":"step","approvalRef":"approval","closedAt":"2026-01-01T01:00:00Z","outcome":"expired"});
        let mut ack = packet.clone();
        ack["closureDigest"] = json!(digest(&packet).unwrap());
        ack["status"] = json!("closed");
        ack["decisionRef"] = Value::Null;
        assert!(check_ack(&packet, &ack).is_ok());
        for field in [
            "decisionRef",
            "closedAt",
            "closureDigest",
            "outcome",
            "attemptId",
        ] {
            let mut incomplete = ack.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(check_ack(&packet, &incomplete).is_err());
        }
    }
}
