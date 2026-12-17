//! Versioned owner-local proposal and single-use marker admission.
use super::*;
use crate::automations::{owner_grants, threads_decisions};
use crate::timestamp::UtcTime;

pub(super) mod closure;
const DOMAIN: &[u8] = b"opencoven:coven-psyche-protected-step:v1";
pub(super) const DDL: &str = "
CREATE TABLE IF NOT EXISTS automation_psyche_protected_identity_v1 (binding_digest TEXT PRIMARY KEY NOT NULL, binding TEXT NOT NULL);
CREATE TRIGGER IF NOT EXISTS immutable_protected_identity BEFORE UPDATE ON automation_psyche_protected_identity_v1 BEGIN SELECT RAISE(ABORT,'immutable historical identity'); END;
CREATE TRIGGER IF NOT EXISTS retain_protected_identity BEFORE DELETE ON automation_psyche_protected_identity_v1 BEGIN SELECT RAISE(ABORT,'retained historical identity'); END;
CREATE TABLE IF NOT EXISTS automation_psyche_protected_requests_v1 (
    adoption_key TEXT PRIMARY KEY NOT NULL, routine TEXT NOT NULL, revision INTEGER NOT NULL,
    parent_key TEXT UNIQUE, decision_id TEXT NOT NULL UNIQUE REFERENCES automation_threads_decisions(decision_id),
    response TEXT NOT NULL, event TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS automation_psyche_protected_approvals_v1 (
    adoption_key TEXT PRIMARY KEY NOT NULL REFERENCES automation_psyche_protected_requests_v1(adoption_key),
    approval_id TEXT UNIQUE NOT NULL, bundle TEXT NOT NULL, packet TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS immutable_protected_requests BEFORE UPDATE ON automation_psyche_protected_requests_v1 BEGIN SELECT RAISE(ABORT,'immutable protected request'); END;
CREATE TRIGGER IF NOT EXISTS retain_protected_requests BEFORE DELETE ON automation_psyche_protected_requests_v1 BEGIN SELECT RAISE(ABORT,'retained protected request'); END;
CREATE TRIGGER IF NOT EXISTS immutable_protected_approvals BEFORE UPDATE ON automation_psyche_protected_approvals_v1 BEGIN SELECT RAISE(ABORT,'immutable protected approval'); END;
CREATE TRIGGER IF NOT EXISTS retain_protected_approvals BEFORE DELETE ON automation_psyche_protected_approvals_v1 BEGIN SELECT RAISE(ABORT,'retained protected approval'); END;";

#[derive(Deserialize)]
#[serde(tag = "action", deny_unknown_fields, rename_all_fields = "camelCase")]
enum Request {
    #[serde(rename = "coven.automations.psyche.protected.prepare.v1")]
    Prepare {
        profile: String,
        automation_id: String,
        expected_revision: u64,
        adoption_key: AdoptionKey,
    },
    #[serde(rename = "coven.automations.psyche.protected.approve.v1")]
    Approve {
        profile: String,
        adoption_key: AdoptionKey,
        approval_ref: String,
        scope_digest: String,
        attempt_id: String,
    },
    #[serde(rename = "coven.automations.psyche.protected.expire.v1")]
    Expire {
        profile: String,
        adoption_key: AdoptionKey,
        approval_ref: String,
        scope_digest: String,
        attempt_id: String,
    },
    #[serde(rename = "coven.automations.psyche.protected.withdraw.v1")]
    Withdraw {
        profile: String,
        adoption_key: AdoptionKey,
        approval_ref: String,
        scope_digest: String,
        attempt_id: String,
    },
    #[serde(rename = "coven.automations.psyche.protected.reconcile.v1")]
    Reconcile {
        profile: String,
        adoption_key: AdoptionKey,
    },
    #[serde(rename = "coven.automations.psyche.protected.lookup.v1")]
    Lookup {
        profile: String,
        adoption_key: AdoptionKey,
    },
}

fn mismatch() -> anyhow::Error {
    refused(
        ErrorCode::AdoptionReplayMismatch,
        "Protected request correlation differs.",
    )
}
fn denied() -> anyhow::Error {
    refused(
        ErrorCode::AuthorityRequired,
        "Current protected authority refused.",
    )
}
fn missing() -> anyhow::Error {
    refused(ErrorCode::NotFound, "Unknown protected request.")
}
fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().ok_or_else(mismatch)
}

struct Record {
    routine: String,
    revision: u64,
    parent: Option<String>,
    decision_id: String,
    response: Value,
    event: Value,
}
impl Record {
    fn verify(&self, conn: &Connection, key: &str) -> Result<()> {
        let d = threads_decisions::recorded(conn, &self.decision_id)?.map_err(|_| denied())?;
        if d.request["replay"]["adoption_key"] != key
            || d.request["automation"]["id"] != self.routine
            || d.request["automation"]["definition_revision"] != self.revision
            || d.decision["decision_id"] != self.decision_id
            || self.response.as_object().is_none_or(|o| o.len() != 2)
        {
            return Err(mismatch());
        }
        let Some(parent) = &self.parent else {
            if self.response["status"] != "proposal_only" || !self.event.is_null() {
                return Err(mismatch());
            }
            return threads_decisions::protected::check_proposal(
                conn,
                &d,
                &self.response["proposal"],
            )
            .map_err(|_| denied());
        };
        let packet = &self.response["packet"];
        let parent = required_packet(conn, parent)?;
        let inv = &parent["invocation"];
        if d.outcome != "requires_approval"
            || self.response["status"] != "pending"
            || packet["phase"] != "pending"
            || (packet["profile"] != PROTECTED_PROFILE && packet["profile"] != RECOVERABLE_PROFILE)
            || packet["profile"] != d.request["versions"]["manifest"]
            || packet["operation"] != "record-fixture-marker"
            || packet["invocationId"] != inv["invocationKey"]
            || packet["attemptId"] != inv["attemptId"]
            || packet["producerInstance"] != inv["producerInstance"]
            || packet["authentication"]["keyId"] != inv["authentication"]["keyId"]
            || packet["authentication"]["proofRef"] != inv["authentication"]["proofRef"]
            || packet["requestDigest"]
                != d.request_digest
                    .strip_prefix("sha256:")
                    .ok_or_else(mismatch)?
            || packet["approvalRef"] != self.event["approval_id"]
            || self.event["decision_digest"] != d.decision_digest
            || packet.get("decisionRef") != Some(&Value::Null)
        {
            return Err(mismatch());
        }
        verify_signature(conn, packet, &parent)?;
        Ok(())
    }
}
fn verify_signature(conn: &Connection, packet: &Value, parent: &Value) -> Result<()> {
    verify_signed(conn, packet, parent, step_domain(packet)?, "issuedAt")
}
fn step_domain(packet: &Value) -> Result<&'static [u8]> {
    match packet["profile"].as_str() {
        Some(PROTECTED_PROFILE) => Ok(DOMAIN),
        Some(RECOVERABLE_PROFILE) => Ok(b"opencoven:coven-psyche-protected-step:v2"),
        _ => Err(mismatch()),
    }
}
fn verify_signed(
    conn: &Connection,
    packet: &Value,
    parent: &Value,
    domain: &[u8],
    time: &str,
) -> Result<()> {
    let auth: AuthorityAuthentication = serde_json::from_value(packet["authentication"].clone())?;
    validate_integrity(
        packet,
        &serde_json::from_value(packet["integrity"].clone())?,
        &auth,
        domain,
    )?;
    super::super::ed25519_trust::authenticate_authority_object(
        &authority_keys::trusted_keys(conn, AuthorityKeyRole::DispatchAuthority)?,
        &auth,
        &serde_json::from_value(parent["executionBinding"]["producer"].clone())?,
        &serde_json::from_value(packet[time].clone())?,
    )?;
    Ok(())
}

fn approved_packet(conn: &Connection, key: &str) -> Result<Option<Value>> {
    let row=conn.query_row("SELECT approval_id,bundle,packet FROM automation_psyche_protected_approvals_v1 WHERE adoption_key=?1",[key],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).optional()?;
    let Some((approval, bundle, packet)) = row else {
        return Ok(None);
    };
    let retained = record(conn, key)?.ok_or_else(missing)?;
    let packet: Value = serde_json::from_str(&packet)?;
    let bundle: Value = serde_json::from_str(&bundle)?;
    let pending = &retained.response["packet"];
    let parent = required_packet(conn, retained.parent.as_deref().ok_or_else(mismatch)?)?;
    let hash = coven_threads_core::automation_authority::canonical_digest(
        &bundle["approval"],
        coven_threads_core::automation_authority::Domain::Approval.as_str(),
    )?;
    let decided =
        threads_decisions::recorded(conn, &retained.decision_id)?.map_err(|_| denied())?;
    threads_decisions::protected::check_consumed_bundle(
        conn,
        &decided,
        &retained.event,
        &bundle,
        text(&packet, "issuedAt")?,
    )
    .map_err(|_| denied())?;
    if packet["phase"] != "approved"
        || packet["decisionRef"] != format!("sha256:{hash}")
        || bundle["approval"]["approval_id"] != approval
        || pending["approvalRef"] != approval
        || bundle["decision"]["decision_id"] != retained.decision_id
        || packet["authentication"]["keyId"] != pending["authentication"]["keyId"]
        || packet["authentication"]["proofRef"] != pending["authentication"]["proofRef"]
        || [
            "profile",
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
            "expiresAt",
        ]
        .iter()
        .any(|field| packet[field] != pending[field])
    {
        return Err(mismatch());
    }
    verify_signature(conn, &packet, &parent)?;
    Ok(Some(packet))
}

fn record(conn: &Connection, key: &str) -> Result<Option<Record>> {
    let row=conn.query_row("SELECT routine,revision,parent_key,decision_id,response,event FROM automation_psyche_protected_requests_v1 WHERE adoption_key=?1",[key],|r|
        Ok((r.get(0)?,r.get::<_,i64>(1)?,r.get(2)?,r.get(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?))).optional()?;
    row.map(
        |(routine, revision, parent, decision_id, response, event)| {
            let row = Record {
                routine,
                revision: u64::try_from(revision)?,
                parent,
                decision_id,
                response: serde_json::from_str(&response)?,
                event: serde_json::from_str(&event)?,
            };
            row.verify(conn, key)?;
            Ok(row)
        },
    )
    .transpose()
}

#[cfg(all(test, unix))]
pub(super) fn check_proposal_row_shapes(conn: &Connection, key: &str) {
    for response in [
        json!({"status":"unknown","proposal":{}}),
        json!({"status":"pending","packet":{}}),
    ] {
        let mut restored = record(conn, key).unwrap().unwrap();
        restored.response = response;
        assert!(restored.verify(conn, key).is_err());
    }
    let mut restored = record(conn, key).unwrap().unwrap();
    restored.routine = "another".to_owned();
    assert!(restored.verify(conn, key).is_err());
}

fn original(conn: &Connection, home: &Path, parent: &str) -> Result<Value> {
    let packet = required_packet(conn, parent)?;
    check_packet_profile(&packet, PAIR_PROFILE)?;
    recovery::require_original_signer(conn, home, &packet)?;
    let terminal = || {
        refused(
            ErrorCode::IllegalTransition,
            "Protected steps require a live two-worker attempt before aggregate settlement.",
        )
    };
    if read_receipt(conn, home, &packet, parent)?.is_some() {
        return Err(terminal());
    }
    recovery::check_observation(conn, &packet)?;
    let observed =
        host::Installed::prepare(home)?.exchange(home, &packet, HostOperation::Inspect)?;
    if !observed["receiptId"].is_null() {
        return Err(terminal());
    }
    validate_result(&packet, &observed["result"])?;
    Ok(json!({"packet":packet,"result":observed["result"]}))
}

fn fresh_host(home: &Path) -> Result<()> {
    host::Installed::prepare(home)?
        .exchange(home, &Value::Null, HostOperation::NegotiateProtected)
        .map_err(|_| {
            refused(
                ErrorCode::CapabilityUnsupported,
                "Fresh protected host admission is unavailable.",
            )
        })?;
    Ok(())
}

pub(super) fn parent_context(
    conn: &Connection,
    home: &Path,
    binding: &Value,
    definition: &RoutineDefinition,
) -> Result<()> {
    let familiar = crate::familiar_ledger::live_head(
        conn,
        definition.familiar_id.as_deref().ok_or_else(denied)?,
    )?
    .ok_or_else(denied)?;
    let cwd = definition.cwd.as_deref().ok_or_else(denied)?;
    let owner = owner_grants::authorize_scheduled_dispatch(
        conn,
        text(&binding["base"], "automationId")?,
        binding["base"]["automationRevision"]
            .as_u64()
            .ok_or_else(denied)?,
        UtcTime::now(),
        jiff::SignedDuration::from_mins(5),
    )?
    .map_err(|_| denied())?;
    if binding["contextProjection"]["projectId"]
        != super::super::trusted_authority::opaque_id("project", cwd)
        || binding["contextProjection"]["workspaceId"]
            != super::super::trusted_authority::opaque_id("workspace", cwd)
        || binding["principal"]["principalId"] != owner.principal_id
        || binding["familiar"]["familiarRootId"] != familiar.root.root_id
        || familiar.head.status != "active"
        || binding["familiar"]["identityRevisionId"] != familiar.head.revision_id
        || !crate::familiar_ledger::head_is_current(home, &familiar)?
    {
        return Err(denied());
    }
    Ok(())
}

fn prepare(
    conn: &Connection,
    home: &Path,
    key: &str,
    id: &str,
    revision: u64,
    profile: &str,
) -> Result<Value> {
    if let Some(existing) = record(conn, key)? {
        if existing.routine != id
            || existing.revision != revision
            || (existing.parent.is_some() && existing.response["packet"]["profile"] != profile)
        {
            return Err(mismatch());
        }
        return Ok(existing.response);
    }
    check_unclaimed_key(conn, key)?;
    let (definition, definition_digest) = definition_at_revision(conn, id, revision)?;
    let Some(PsycheRequest::Protected(request)) = definition
        .authority
        .as_ref()
        .and_then(|a| a.psyche_request.as_ref())
    else {
        return Err(denied());
    };
    if request.profile() != profile || (profile == RECOVERABLE_PROFILE && request.parent.is_none())
    {
        return Err(denied());
    }
    let parent_key = request.parent.as_ref().map(AdoptionKey::as_str);
    let parent = parent_key
        .map(|parent| original(conn, home, parent))
        .transpose()?;
    if let Some(p) = &parent {
        parent_context(conn, home, &p["packet"]["executionBinding"], &definition)?;
        if profile == RECOVERABLE_PROFILE {
            let host = host::Installed::prepare(home)?.exchange(
                home,
                &Value::Null,
                HostOperation::NegotiateProtected,
            )?;
            if host["closeProfile"] != closure::CLOSE {
                return Err(denied());
            }
        } else {
            fresh_host(home)?;
        }
    }
    let inv = parent.as_ref().map(|p| &p["packet"]["invocation"]);
    let uid = Uuid::new_v4().simple().to_string();
    let original_id = |field: &str| -> Result<String> {
        inv.map(|i| text(i, field).map(str::to_owned))
            .transpose()
            .map(|x| x.unwrap_or_else(|| format!("proposal-{field}-{uid}")))
    };
    let attempt = original_id("attemptId")?;
    let request = AutomationAuthorityRequest {
        automation_id: id.to_owned(),
        automation_revision: revision,
        definition_digest,
        occurrence_id: original_id("occurrenceId")?,
        occurrence_key: key.to_owned(),
        occurrence_fence_generation: inv.map_or(Ok(1), |i| {
            i["occurrenceFenceGeneration"].as_u64().ok_or_else(mismatch)
        })?,
        run_id: original_id("runId")?,
        attempt_id: attempt.clone(),
        attempt_number: inv.map_or(Ok(1), |i| i["attemptNumber"].as_u64().ok_or_else(mismatch))?,
        adoption_key: key.to_owned(),
        runtime_id: RUNTIME.to_owned(),
    };
    let now = UtcTime::now();
    let authority = TrustedAuthority::new(conn, home, now);
    let binding = parent.as_ref().map(|p| &p["packet"]["executionBinding"]);
    let decided = authority
        .protected_decision(&definition, &request, binding)
        .map_err(|_| denied())?;
    let (response, event) = if let Some(p) = parent {
        let binding = &p["packet"]["executionBinding"];
        if decided.request["familiar"]["id"] != binding["familiar"]["familiarRootId"] {
            return Err(denied());
        }
        let result = &p["result"];
        let graph = text(result, "executionId")?;
        let lane = text(&result["workers"][1], "assignmentDigest")?;
        let step = format!("step:{uid}");
        let scope = super::super::contract::canonical_json::sha256_digest(
            &json!({"profile":profile,"operation":"record-fixture-marker",
            "attemptId":attempt,"graphId":graph,"laneId":lane,"stepId":step,"scopes":decided.request["scopes"]}),
        )?;
        let approval = format!("approval:{uid}");
        let event = threads_decisions::protected::request_event(conn, home, &decided, &approval)?;
        let mut packet = json!({"profile":profile,"phase":"pending","producerInstance":p["packet"]["invocation"]["producerInstance"],
            "invocationId":parent_key,"attemptId":attempt,"graphId":graph,"laneId":lane,"stepId":step,"operation":"record-fixture-marker",
            "scopeDigest":scope,"requestDigest":decided.request_digest.strip_prefix("sha256:").ok_or_else(mismatch)?,
            "approvalRef":approval,"decisionRef":null,"issuedAt":decided.decision["issued_at"],"expiresAt":decided.request["replay"]["expires_at"]});
        let domain = step_domain(&packet)?;
        authority.seal(&mut packet, domain)?;
        if profile == RECOVERABLE_PROFILE {
            closure::enroll(conn, home, &packet)?;
        }
        (json!({"status":"pending","packet":packet}), event)
    } else {
        let proposal = threads_decisions::protected::proposal(conn, home, &decided)?;
        (
            json!({"status":"proposal_only","proposal":proposal}),
            Value::Null,
        )
    };
    conn.execute(
        "INSERT INTO automation_psyche_protected_requests_v1 VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            key,
            id,
            i64::try_from(revision)?,
            parent_key,
            text(&decided.decision, "decision_id")?,
            response.to_string(),
            event.to_string()
        ],
    )?;
    Ok(response)
}

fn same_step(packet: &Value, observed: &Value) -> bool {
    ["attemptId", "graphId", "laneId", "stepId", "approvalRef"]
        .iter()
        .all(|field| packet[field].is_string() && packet[field] == observed[field])
}

fn approve(
    conn: &Connection,
    home: &Path,
    key: &str,
    approval: &str,
    scope: &str,
    attempt: &str,
    profile: &str,
) -> Result<Value> {
    let row = record(conn, key)?.ok_or_else(missing)?;
    let mut packet = row.response["packet"].clone();
    if packet["profile"] != profile
        || packet["approvalRef"] != approval
        || packet["scopeDigest"] != scope
        || packet["attemptId"] != attempt
    {
        return Err(mismatch());
    }
    let now = UtcTime::now();
    let parent = original(conn, home, row.parent.as_deref().ok_or_else(denied)?)?;
    let decided =
        threads_decisions::valid_at(conn, &row.decision_id, now)?.map_err(|_| denied())?;
    let (definition, digest) = definition_at_revision(conn, &row.routine, row.revision)?;
    parent_context(
        conn,
        home,
        &parent["packet"]["executionBinding"],
        &definition,
    )?;
    fresh_host(home)?;
    let grant = owner_grants::authorize_scheduled_dispatch(
        conn,
        &row.routine,
        row.revision,
        now,
        jiff::SignedDuration::from_mins(5),
    )?
    .map_err(|_| denied())?;
    if decided.request["automation"]["definition_digest"] != format!("sha256:{digest}")
        || (profile == RECOVERABLE_PROFILE
            && decided.request["principal"]["authorization_proof_ref"]
                != format!("owner-grant:{}", grant.grant.request_digest))
        || decided.request["principal"]["id"] != grant.principal_id
        || parent["packet"]["executionBinding"]["principal"]["principalId"] != grant.principal_id
        || parent["result"]["executionId"] != packet["graphId"]
        || parent["result"]["workers"][1]["assignmentDigest"] != packet["laneId"]
        || parent["packet"]["invocation"]["attemptId"] != packet["attemptId"]
        || definition.familiar_id.is_none()
        || threads_decisions::consumed(conn, &row.decision_id)?
    {
        return Err(denied());
    }
    let observed = host::Installed::prepare(home)?
        .exchange(home, &packet, HostOperation::ProtectedLookup)
        .map_err(|_| {
            refused(
                ErrorCode::AmbiguousRetryForbidden,
                "The worker has not confirmed the pending protected request.",
            )
        })?;
    if !same_step(&packet, &observed)
        || observed["status"] != "pending"
        || observed.get("decisionRef") != Some(&Value::Null)
    {
        return Err(mismatch());
    }
    // Recheck the signed window after all installed preflight reads.
    let now = UtcTime::now();
    let decided =
        threads_decisions::valid_at(conn, &row.decision_id, now)?.map_err(|_| denied())?;
    let bundle = threads_decisions::protected::consent(conn, home, &decided, &row.event, now)
        .map_err(|_| denied())?;
    packet["phase"] = json!("approved");
    packet["decisionRef"] = json!(format!(
        "sha256:{}",
        coven_threads_core::automation_authority::canonical_digest(
            &bundle["approval"],
            coven_threads_core::automation_authority::Domain::Approval.as_str()
        )?
    ));
    packet["issuedAt"] = json!(now.millis_z());
    let domain = step_domain(&packet)?;
    TrustedAuthority::new(conn, home, now).seal(&mut packet, domain)?;
    if packet["authentication"]["keyId"] != row.response["packet"]["authentication"]["keyId"] {
        return Err(denied());
    }
    if profile == RECOVERABLE_PROFILE {
        closure::commit_approval(conn, home, key, &row, &packet, &bundle, now)?;
    }
    conn.execute(
        "INSERT INTO automation_psyche_protected_approvals_v1 VALUES (?1,?2,?3,?4)",
        params![key, approval, bundle.to_string(), packet.to_string()],
    )?;
    Ok(json!({"status":"approved","packet":packet}))
}

/// No new consent is issued here. Keep withdrawal serialized through delivery
/// of the exact previously committed packet for both first use and recovery.
fn deliver_consent(
    conn: &Connection,
    home: &Path,
    endpoint: &host::Installed,
    key: &str,
    packet: &Value,
) -> Result<Value> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let row = record(&tx, key)?.ok_or_else(missing)?;
    if approved_packet(&tx, key)?.as_ref() != Some(packet) {
        return Err(mismatch());
    }
    let original = original(&tx, home, row.parent.as_deref().ok_or_else(denied)?)?;
    let now = UtcTime::now();
    let signed = threads_decisions::valid_at(&tx, &row.decision_id, now)?.map_err(|_| denied())?;
    let (definition, digest) = definition_at_revision(&tx, &row.routine, row.revision)?;
    let owner = owner_grants::authorize_scheduled_dispatch(
        &tx,
        &row.routine,
        row.revision,
        now,
        jiff::SignedDuration::from_mins(5),
    )?
    .map_err(|_| denied())?;
    parent_context(
        &tx,
        home,
        &original["packet"]["executionBinding"],
        &definition,
    )?;
    if (packet["profile"] == RECOVERABLE_PROFILE
        && signed.request["principal"]["authorization_proof_ref"]
            != format!("owner-grant:{}", owner.grant.request_digest))
        || signed.request["principal"]["id"] != owner.principal_id
        || signed.request["automation"]["definition_digest"] != format!("sha256:{digest}")
        || original["result"]["executionId"] != packet["graphId"]
        || original["result"]["workers"][1]["assignmentDigest"] != packet["laneId"]
    {
        return Err(denied());
    }
    fresh_host(home)?;
    if packet["profile"] == RECOVERABLE_PROFILE {
        closure::reserve(&tx, home, key, &row, packet, endpoint)?;
        // A delayed reservation acknowledgement never extends the original grant.
        threads_decisions::valid_at(&tx, &row.decision_id, UtcTime::now())?
            .map_err(|_| denied())?;
    }
    let observed = endpoint.exchange(home, packet, HostOperation::ProtectedStep)?;
    tx.commit()?;
    Ok(observed)
}

/// Runs inside the same writer transaction that creates the aggregate receipt.
pub(super) fn allow_settlement(
    conn: &Connection,
    home: &Path,
    parent: &str,
    host_digest: Option<&Value>,
) -> Result<Option<Value>> {
    let ordinary = || {
        if host_digest.is_none() {
            Ok(None)
        } else {
            Err(refused(
                ErrorCode::AmbiguousRetryForbidden,
                "The host retains a protected request absent from this producer.",
            ))
        }
    };
    if !matches!(
        schema::generation(conn)?,
        schema::Generation::Protected | schema::Generation::Recoverable
    ) {
        return ordinary();
    }
    let key = conn
        .query_row(
            "SELECT adoption_key FROM automation_psyche_protected_requests_v1 WHERE parent_key=?1",
            [parent],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let Some(key) = key else {
        return ordinary();
    };
    let wait = || {
        refused(
            ErrorCode::ApprovalRequired,
            "An owner-authorized protected step is still pending on this pair.",
        )
    };
    let row = record(conn, &key)?.ok_or_else(wait)?;
    let pending = &row.response;
    if host_digest.and_then(Value::as_str) != Some(digest(&pending["packet"])?.as_str()) {
        return Err(mismatch());
    }
    let decision = closure::retained(conn, &key, &row)?;
    if let Some(packet) = decision.as_ref().filter(|d| d["profile"] == closure::CLOSE) {
        if approved_packet(conn, &key)?.is_some()
            || threads_decisions::consumed(conn, &row.decision_id)?
        {
            return Err(mismatch());
        }
        let observed = host::Installed::prepare(home)?.exchange(
            home,
            &pending["packet"],
            HostOperation::ProtectedLookup,
        )?;
        closure::check_ack(packet, &observed)?;
        return Ok(Some(packet.clone()));
    }
    if pending["packet"]["profile"] == RECOVERABLE_PROFILE && decision.is_none() {
        closure::require_unspent(conn, home, &pending["packet"])?;
        return Err(wait());
    }
    let approved = approved_packet(conn, &key)?.ok_or_else(wait)?;
    let observed = host::Installed::prepare(home)?
        .exchange(home, &pending["packet"], HostOperation::ProtectedLookup)
        .map_err(|_| wait())?;
    if observed["status"] != "applied"
        || !same_step(&approved, &observed)
        || !approved["decisionRef"].is_string()
        || approved["decisionRef"] != observed["decisionRef"]
    {
        return Err(wait());
    }
    Ok(None)
}

pub(super) fn execute(raw: &Value, conn: &Connection) -> Result<Value> {
    let cmd: Request = serde_json::from_value(raw.clone()).map_err(|_| {
        refused(
            ErrorCode::ValidationFailed,
            "Invalid protected step command.",
        )
    })?;
    let recoverable = raw["profile"] == RECOVERABLE_PROFILE;
    let decision = recoverable
        && matches!(
            cmd,
            Request::Approve { .. } | Request::Withdraw { .. } | Request::Expire { .. }
        );
    execute_request(cmd, conn, recoverable).map_err(|error| {
        // A competing writer may already be committing the opposite decision.
        // Never infer a winner or invite a second consent attempt.
        if decision
            && matches!(
                error
                    .downcast_ref::<rusqlite::Error>()
                    .and_then(rusqlite::Error::sqlite_error_code),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            )
        {
            closure::ambiguous()
        } else {
            error
        }
    })
}

fn execute_request(cmd: Request, conn: &Connection, recoverable: bool) -> Result<Value> {
    let home = authority_keys::store_home(conn).ok_or_else(denied)?;
    authority_keys::ensure_role_keys(conn, &home, UtcTime::now())?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    ensure_schema(&tx)?;
    tx.execute_batch(DDL)?;
    if recoverable {
        tx.execute_batch(closure::DDL)?;
    }
    ensure!(
        matches!(
            schema::generation(&tx)?,
            schema::Generation::Protected | schema::Generation::Recoverable
        ),
        "protected schema unavailable"
    );
    let closing = match &cmd {
        Request::Expire {
            profile,
            adoption_key,
            approval_ref,
            scope_digest,
            attempt_id,
        } => Some((
            "expired",
            profile,
            adoption_key,
            approval_ref,
            scope_digest,
            attempt_id,
        )),
        Request::Withdraw {
            profile,
            adoption_key,
            approval_ref,
            scope_digest,
            attempt_id,
        } => Some((
            "withdrawn",
            profile,
            adoption_key,
            approval_ref,
            scope_digest,
            attempt_id,
        )),
        _ => None,
    };
    if let Some((kind, profile, key, approval, scope, attempt)) = closing {
        if profile != RECOVERABLE_PROFILE {
            return Err(denied());
        }
        let packet = closure::close(&tx, &home, key.as_str(), kind, approval, scope, attempt)?;
        tx.commit()?;
        crate::store::durable_barrier(conn)?;
        let observed = host::Installed::prepare(&home)?.exchange(
            &home,
            &packet,
            HostOperation::ProtectedClose,
        )?;
        closure::check_ack(&packet, &observed)?;
        return Ok(json!({"status":"closed","packet":packet,"host":observed}));
    }
    let (key, reconcile) = match &cmd {
        Request::Expire { .. } | Request::Withdraw { .. } => unreachable!(),
        Request::Reconcile { adoption_key, .. } => (adoption_key.as_str().to_owned(), true),
        Request::Prepare { adoption_key, .. }
        | Request::Approve { adoption_key, .. }
        | Request::Lookup { adoption_key, .. } => (adoption_key.as_str().to_owned(), false),
    };
    let (profile, mut response, mut lookup) = match cmd {
        Request::Expire { .. } | Request::Withdraw { .. } => unreachable!(),
        Request::Prepare {
            profile,
            adoption_key,
            automation_id,
            expected_revision,
        } => (
            profile.clone(),
            prepare(
                &tx,
                &home,
                adoption_key.as_str(),
                &automation_id,
                expected_revision,
                &profile,
            )?,
            false,
        ),
        Request::Approve {
            profile,
            adoption_key,
            approval_ref,
            scope_digest,
            attempt_id,
        } => (
            profile.clone(),
            approve(
                &tx,
                &home,
                adoption_key.as_str(),
                &approval_ref,
                &scope_digest,
                &attempt_id,
                &profile,
            )?,
            false,
        ),
        Request::Reconcile {
            profile,
            adoption_key,
        }
        | Request::Lookup {
            profile,
            adoption_key,
        } => (
            profile,
            record(&tx, adoption_key.as_str())?
                .ok_or_else(missing)?
                .response,
            true,
        ),
    };
    if (profile != PROTECTED_PROFILE && profile != RECOVERABLE_PROFILE)
        || (profile == RECOVERABLE_PROFILE && response["status"] == "proposal_only")
        || (response["packet"].is_object() && response["packet"]["profile"] != profile)
    {
        return Err(denied());
    }
    let row = record(&tx, &key)?.ok_or_else(missing)?;
    let decision = closure::retained(&tx, &key, &row)?;
    if profile == RECOVERABLE_PROFILE && decision.is_none() {
        closure::require_unspent(&tx, &home, &row.response["packet"])?;
    }
    let approved = approved_packet(&tx, &key)?;
    if profile == RECOVERABLE_PROFILE && approved.is_some() && decision.is_none() {
        return Err(mismatch());
    }
    if let Some(packet) = decision.as_ref().filter(|d| d["profile"] == closure::CLOSE) {
        if approved.is_some() || threads_decisions::consumed(&tx, &row.decision_id)? {
            return Err(mismatch());
        }
        tx.commit()?;
        let endpoint = host::Installed::prepare(&home)?;
        let observed = if reconcile {
            endpoint.exchange(&home, packet, HostOperation::ProtectedClose)?
        } else {
            endpoint.exchange(
                &home,
                &row.response["packet"],
                HostOperation::ProtectedLookup,
            )?
        };
        closure::check_ack(packet, &observed)?;
        return Ok(json!({"status":"closed","packet":packet,"host":observed}));
    }
    if approved.is_some() && response["status"] == "pending" {
        lookup = true;
    }
    tx.commit()?;
    crate::store::durable_barrier(conn)?;
    if let Some(packet) = response.get("packet") {
        let endpoint = host::Installed::prepare(&home)?;
        let mut observed = if lookup {
            endpoint.exchange(&home, packet, HostOperation::ProtectedLookup)?
        } else if packet["phase"] == "approved" {
            deliver_consent(conn, &home, &endpoint, &key, packet)?
        } else {
            endpoint.exchange(&home, packet, HostOperation::ProtectedStep)?
        };
        let verify = |observed: &Value| -> Result<()> {
            if !same_step(packet, observed) {
                return Err(mismatch());
            }
            match observed["status"].as_str() {
                Some("reserved")
                    if decision.is_some() && observed.get("decisionRef") == Some(&Value::Null) =>
                {
                    Ok(())
                }
                Some("pending") if observed.get("decisionRef") == Some(&Value::Null) => Ok(()),
                Some("applied")
                    if approved.as_ref().is_some_and(|a| {
                        a["decisionRef"].is_string() && observed["decisionRef"] == a["decisionRef"]
                    }) =>
                {
                    Ok(())
                }
                _ => Err(mismatch()),
            }
        };
        verify(&observed)?;
        if reconcile && (observed["status"] == "pending" || observed["status"] == "reserved") {
            if let Some(consent) = &approved {
                observed = deliver_consent(conn, &home, &endpoint, &key, consent).or_else(
                    |delivery_error| {
                        let retained =
                            endpoint.exchange(&home, packet, HostOperation::ProtectedLookup)?;
                        if retained["status"] == "applied" {
                            Ok(retained)
                        } else {
                            Err(delivery_error)
                        }
                    },
                )?;
                verify(&observed)?;
            }
        }
        if !lookup
            && ((packet["phase"] == "pending" && observed["status"] != "pending")
                || (packet["phase"] == "approved" && observed["status"] != "applied"))
        {
            return Err(mismatch());
        }
        if lookup {
            response["status"] = observed["status"].clone();
        }
        response["host"] = observed;
    }
    Ok(response)
}
