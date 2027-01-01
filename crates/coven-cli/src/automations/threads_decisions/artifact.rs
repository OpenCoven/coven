//! Single-use local state application for a disposable rehearsal project.
//!
//! The coordinator must load Selection from trusted, current supervisor state.
//! It is deliberately not deserializable from an IPC request. No fixture marker,
//! recurring grant, worker output or standalone digest can enter as authority.
//! The target is an append-only local state slot, never an OS path.
//!
//! Revision zero is empty. Only prepare can install the separate tables.
//! Never repair a partial store or overwrite a previous version. After lost
//! acknowledgement, reopen the original ticket. Any verification failure
//! requires reconciliation, never a replacement decision. To roll back,
//! disable the caller and retain all rows for an aware reader. This does
//! not authorize a filesystem write or an unenrolled runtime.
use super::*;
use crate::automations::contract::canonical_json::{canonicalize, sha256_hex};
use anyhow::ensure;
use owner_grants::CommandAuthority;
use uuid::Uuid;

mod history;
mod readback;
pub(in crate::automations) use readback::lookup;
pub(in crate::automations) const LOOKUP: &str = "coven.automations.psyche.rehearsal.lookup.v1";

pub(super) const PROFILE: &str = "coven.rehearsal.local-state.v1";
const TARGET: &str = "disposable/rehearsal-state";
const DDL: &str = "
CREATE TABLE IF NOT EXISTS rehearsal_requests_v1(
 operation TEXT PRIMARY KEY NOT NULL, action TEXT NOT NULL, decision TEXT NOT NULL UNIQUE REFERENCES automation_threads_decisions(decision_id),
 approval TEXT NOT NULL UNIQUE, event TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS rehearsal_withdrawals_v1(
 operation TEXT PRIMARY KEY NOT NULL REFERENCES rehearsal_requests_v1(operation)
) STRICT;
CREATE TABLE IF NOT EXISTS rehearsal_state_v1(
 operation TEXT PRIMARY KEY NOT NULL REFERENCES rehearsal_requests_v1(operation),
 slot TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision>0),
 artifact BLOB NOT NULL CHECK(length(artifact)<=4096), binding TEXT NOT NULL,
 bundle TEXT NOT NULL, applied TEXT NOT NULL, UNIQUE(slot,revision)
) STRICT;
CREATE TRIGGER IF NOT EXISTS rehearsal_no_change BEFORE UPDATE ON rehearsal_state_v1 BEGIN SELECT RAISE(ABORT,'immutable rehearsal state'); END;
CREATE TRIGGER IF NOT EXISTS rehearsal_no_delete BEFORE DELETE ON rehearsal_state_v1 BEGIN SELECT RAISE(ABORT,'retained rehearsal state'); END;
CREATE TRIGGER IF NOT EXISTS rehearsal_request_no_change BEFORE UPDATE ON rehearsal_requests_v1 BEGIN SELECT RAISE(ABORT,'immutable rehearsal request'); END;
CREATE TRIGGER IF NOT EXISTS rehearsal_request_no_delete BEFORE DELETE ON rehearsal_requests_v1 BEGIN SELECT RAISE(ABORT,'retained rehearsal request'); END;
CREATE TRIGGER IF NOT EXISTS rehearsal_closed_no_change BEFORE UPDATE ON rehearsal_withdrawals_v1 BEGIN SELECT RAISE(ABORT,'immutable withdrawal'); END;
CREATE TRIGGER IF NOT EXISTS rehearsal_closed_no_delete BEFORE DELETE ON rehearsal_withdrawals_v1 BEGIN SELECT RAISE(ABORT,'retained withdrawal'); END;";

// Compare SQLite's normalized declarations before opening an existing store.
// A missing withdrawal table must not make an old ticket active again.
fn schema(conn: &Connection, initialize: bool) -> Result<()> {
    fn forms(conn: &Connection) -> Result<Vec<(String, Option<String>)>> {
        let mut stmt = conn.prepare(
            "SELECT name,sql FROM main.sqlite_schema
             WHERE lower(name) GLOB 'rehearsal_*' OR lower(tbl_name) GLOB 'rehearsal_*'
             ORDER BY name",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    let mut existing = forms(conn)?;
    if initialize && existing.is_empty() {
        let prior: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM automation_threads_decisions WHERE adoption_key GLOB 'rehearsal:*')",
            [], |row| row.get(0),
        )?;
        ensure!(!prior, "missing rehearsal history");
        conn.execute_batch(DDL)?;
        existing = forms(conn)?;
    }
    let reference = Connection::open_in_memory()?;
    reference.execute_batch(DDL)?;
    ensure!(
        existing == forms(&reference)?,
        "unsupported rehearsal schema"
    );
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Selection {
    pub principal: String,
    pub familiar: String,
    pub embodiment: String,
    pub project: String,
    pub workspace: String,
    pub operation: Uuid,
    pub agreement: String,
    pub criteria: String,
    pub candidate: String,
    pub comparison: String,
    pub inputs: String,
    pub verifier: String,
    pub evidence: String,
    pub runtime: String,
    pub revision: i64,
    pub previous: String,
    pub bytes: Vec<u8>,
    pub expires: UtcTime,
}

/// Owner confirmation must echo every field of this specific pending request.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Ticket {
    pub operation: Uuid,
    pub action: String,
    pub approval_id: String,
    pub decision_id: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Receipt {
    pub operation: Uuid,
    pub artifact: String,
    pub revision: i64,
    pub decision_id: String,
}

fn hash(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}
fn digest(value: &Value) -> Result<String> {
    Ok(hash(&canonicalize(value)?))
}
fn id(operation: Uuid) -> String {
    operation.to_string()
}

impl Selection {
    fn slot(&self) -> Result<String> {
        digest(&json!([PROFILE, self.project, self.workspace, TARGET]))
    }
    fn binding(&self) -> Result<Value> {
        ensure!(
            self.bytes.len() <= 4096
                && !self.operation.is_nil()
                && (0..9_007_199_254_740_991).contains(&self.revision),
            "invalid local state operation"
        );
        for pin in [
            &self.embodiment,
            &self.agreement,
            &self.criteria,
            &self.candidate,
            &self.comparison,
            &self.inputs,
            &self.verifier,
            &self.evidence,
            &self.runtime,
            &self.previous,
        ] {
            ensure!(
                pin.strip_prefix("sha256:").is_some_and(|s| s.len() == 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
                "invalid commitment"
            );
        }
        Ok(
            json!({"profile":PROFILE,"operation":self.operation,"principal":self.principal,
        "familiar":self.familiar,"embodiment":self.embodiment,"agreement":self.agreement,
        "criteria":self.criteria,"implementation":self.candidate,"comparison":self.comparison,
        "dependencies":self.inputs,"verifier":self.verifier,"evidence":self.evidence,
        "runtime":self.runtime,"slot":self.slot()?,"revision":self.revision,
        "previous":self.previous,"artifact":hash(&self.bytes),"expires":timestamp(self.expires),
        "effect":"state.migrate","target":TARGET,"use":"single_use"}),
        )
    }
    fn check(&self, conn: &Connection) -> Result<UtcTime> {
        let slot = self.slot()?;
        history::require_accounted_decisions(conn, &slot)?;
        let (revision, previous) = history::head(conn, &slot, i64::MAX)?;
        ensure!(
            revision == self.revision && self.previous == previous,
            "target changed"
        );
        // Read the clock after checking historical signatures. A long chain
        // must never let a stale approval pass on its original start time.
        let now = UtcTime::now();
        ensure!(
            owner_grants::read_owner_principal_id(conn)?.as_ref() == Some(&self.principal)
                && self.expires > now
                && self.expires <= now + jiff::SignedDuration::from_secs(300),
            "inactive owner or window"
        );
        Ok(now)
    }
}

/// The coordinator resolves the selection only after acquiring the writer.
/// Any reservations it records here roll back with a refused request.
pub(crate) fn prepare(
    conn: &Connection,
    home: &Path,
    resolve: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<Selection>,
) -> Result<Ticket> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let prior: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE
          lower(tbl_name) IN ('automation_threads_decisions','automation_threads_store_events')
          OR lower(tbl_name) GLOB 'rehearsal_*')",
        [],
        |row| row.get(0),
    )?;
    if prior {
        require_threads_schema(&tx)?;
    } else {
        ensure_threads_decisions_schema(&tx)?;
    }
    schema(&tx, true)?;
    let s = resolve(&tx)?;
    let now = s.check(&tx)?;
    let action = digest(&s.binding()?)?;
    let operation = s.operation;
    let manifest = digest(&json!([PROFILE, TARGET, "state.mutate"]))?;
    let policy_digest = digest(&json!([PROFILE, "R3", "human_per_run", "single_use"]))?;
    let draft = json!({
        "schema_version":"opencoven.automation-authorization-request/v1",
        "request_id":format!("request:{operation}"),
        "principal":{"id":s.principal,"authorization_proof_ref":format!("comparison:{}",s.comparison)},
        "replay":{"nonce":format!("nonce:{}",Uuid::new_v4()),"adoption_key":format!("rehearsal:{operation}"),"issued_at":timestamp(now),"expires_at":timestamp(s.expires)},
        "familiar":{"id":s.familiar,"embodiment_digest":s.embodiment},
        "automation":{"id":format!("automation:{operation}"),"definition_revision":1,"definition_digest":action},
        "execution":{"occurrence_id":format!("occ:{operation}"),"run_id":format!("run:{operation}"),"attempt":1,"fence_generation":1},
        "action":{"type":"state.migrate","digest":action,"risk_class":"R3","proposal_safe":false},
        "requested_capabilities":["state.mutate"],
        "scopes":[{"kind":"filesystem","root":"workspace","path":TARGET,"access":"write","recursive":false}],
        "context":{"project_id":s.project,"workspace_id":s.workspace,"runtime":{"id":"runtime:rehearsal-local","descriptor_digest":s.runtime,"capabilities":["state.mutate"]}},
        "versions":{"profile":"1.0.0","policy":PROFILE,"policy_digest":policy_digest,"manifest":PROFILE,"manifest_digest":manifest},
        "previous_approval_digest":null,"conditions":["deterministic_validation","rollback_plan"],
        "data":{"sensitivity":"internal","retention":"authority_evidence_90d"}
    });
    let policy = json!({"now":timestamp(now),"policy":PROFILE,"policy_digest":policy_digest,"manifest":PROFILE,"manifest_digest":manifest,
        "recurring_grants":[],"protected_owner_approval":false,"recurring_approval_allowed":false});
    let d = decide_in(&tx, home, &draft, &policy, now)?
        .map_err(|e| anyhow::anyhow!("request refused: {e:?}"))?;
    ensure!(
        d.outcome == "requires_approval"
            && d.decision["approval_requirement"]["profile"] == "human_per_run"
            && d.decision["approval_requirement"]["recurring_allowed"] == false,
        "human approval required"
    );
    let approval_id = format!("approval:{operation}");
    let decision_id = d.decision["decision_id"]
        .as_str()
        .context("missing decision")?
        .to_owned();
    let event = protected::request_event(&tx, home, &d, &approval_id)?;
    tx.execute(
        "INSERT INTO rehearsal_requests_v1(operation,action,decision,approval,event)
         VALUES (?1,?2,?3,?4,?5)",
        params![
            id(operation),
            action,
            decision_id,
            approval_id,
            event.to_string()
        ],
    )?;
    tx.commit()?;
    Ok(Ticket {
        operation,
        action,
        approval_id,
        decision_id,
    })
}

fn request(conn: &Connection, t: &Ticket) -> Result<Value> {
    require_threads_schema(conn)?;
    schema(conn, false)?;
    retained_event(conn, t)
}

fn retained_event(conn: &Connection, t: &Ticket) -> Result<Value> {
    let event: String = conn.query_row(
        "SELECT event FROM rehearsal_requests_v1
         WHERE operation=?1 AND action=?2 AND approval=?3 AND decision=?4
         AND NOT EXISTS(SELECT 1 FROM rehearsal_withdrawals_v1 WHERE operation=?1)",
        params![id(t.operation), t.action, t.approval_id, t.decision_id],
        |r| r.get(0),
    )?;
    Ok(serde_json::from_str(&event)?)
}

pub(crate) fn withdraw(conn: &Connection, authority: CommandAuthority, t: &Ticket) -> Result<()> {
    ensure!(authority == CommandAuthority::OwnerLocal, "owner required");
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let event = request(&tx, t)?;
    let applied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM rehearsal_state_v1 WHERE operation=?1)",
        [id(t.operation)],
        |row| row.get(0),
    )?;
    ensure!(
        !applied && !consumed(&tx, &t.decision_id)?,
        "already applied"
    );
    let d =
        recorded_existing(&tx, &t.decision_id)?.map_err(|_| anyhow::anyhow!("unknown decision"))?;
    history::exact_adoption(&tx, t, &d)?;
    let owner = owner_grants::read_owner_principal_id(&tx)?.context("missing owner")?;
    let ring = keyring_at(&tx, &owner, d.decided_at)?;
    let requested = coven_threads_core::automation_authority::apply_lifecycle_event(
        None, &event, None, &ring, &Ed25519,
    )?;
    ensure!(
        d.request["principal"]["id"] == owner
            && requested.state == "requested"
            && requested.approval_id == t.approval_id
            && requested.request_digest == d.request_digest
            && requested.decision_digest == d.decision_digest,
        "unrelated withdrawal"
    );
    tx.execute(
        "INSERT INTO rehearsal_withdrawals_v1(operation) VALUES (?1)",
        [id(t.operation)],
    )?;
    tx.commit()?;
    Ok(())
}

struct Applied {
    at: String,
    slot: String,
    previous: String,
    receipt: Receipt,
}

fn receipt(conn: &Connection, t: &Ticket, event: &Value) -> Result<Option<Applied>> {
    let mut stmt = conn.prepare(
        "SELECT slot,revision,artifact,binding,bundle,applied
         FROM rehearsal_state_v1 WHERE operation=?1",
    )?;
    let mut rows = stmt.query([id(t.operation)])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let slot: String = row.get(0)?;
    let revision: i64 = row.get(1)?;
    let bytes: Vec<u8> = row.get(2)?;
    let binding: Value = serde_json::from_str(&row.get::<_, String>(3)?)?;
    let bundle: Value = serde_json::from_str(&row.get::<_, String>(4)?)?;
    let at: String = row.get(5)?;
    let d = recorded_existing(conn, &t.decision_id)?
        .map_err(|_| anyhow::anyhow!("unavailable decision"))?;
    history::exact_adoption(conn, t, &d)?;
    let owner = owner_grants::read_owner_principal_id(conn)?.context("missing owner")?;
    let expected = history::signed_slot(&d)?;
    let artifact = hash(&bytes);
    ensure!(
        d.request["principal"]["id"] == owner
            && binding["principal"] == owner
            && binding["slot"] == slot
            && expected == slot
            && binding["effect"] == "state.migrate"
            && binding["target"] == TARGET
            && binding["use"] == "single_use"
            && bytes.len() <= 4096
            && binding["operation"] == id(t.operation)
            && binding["artifact"] == artifact
            && binding["revision"].as_i64().and_then(|v| v.checked_add(1)) == Some(revision)
            && binding["profile"] == PROFILE
            && digest(&binding)? == t.action
            && event["approval_id"] == t.approval_id
            && bundle["approval"]["approval_id"] == t.approval_id,
        "receipt mismatch"
    );
    protected::check_consumed_bundle(conn, &d, event, &bundle, &at)?;
    Ok(Some(Applied {
        at,
        slot,
        previous: binding["previous"]
            .as_str()
            .context("missing predecessor")?
            .to_owned(),
        receipt: Receipt {
            operation: t.operation,
            revision,
            artifact,
            decision_id: t.decision_id.clone(),
        },
    }))
}

/// Entry only from a fresh authenticated owner confirmation of this exact ticket.
/// The trusted coordinator resolves the live selection under the same write lock.
/// A missing or withdrawn selection must return an error, never a cached fallback.
pub(crate) fn apply(
    conn: &Connection,
    home: &Path,
    authority: CommandAuthority,
    t: &Ticket,
    resolve: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<Selection>,
) -> Result<Receipt> {
    ensure!(authority == CommandAuthority::OwnerLocal, "owner required");
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let event = request(&tx, t)?;
    if let Some(existing) = receipt(&tx, t, &event)? {
        history::verify_prefix(&tx, &existing)?;
        return Ok(existing.receipt);
    }
    ensure!(!consumed(&tx, &t.decision_id)?, "missing consumed receipt");
    let s = resolve(&tx)?;
    let binding = s.binding()?;
    ensure!(
        s.operation == t.operation && digest(&binding)? == t.action,
        "selection changed"
    );
    let now = s.check(&tx)?;
    let d =
        valid_at(&tx, &t.decision_id, now)?.map_err(|_| anyhow::anyhow!("inactive decision"))?;
    ensure!(
        d.request["principal"]["id"] == s.principal
            && event["approval_id"] == t.approval_id
            && !consumed(&tx, &t.decision_id)?,
        "approval unavailable"
    );
    history::exact_adoption(&tx, t, &d)?;
    let bundle = protected::artifact_consent(&tx, home, &d, &event, now)?;
    tx.execute(
        "INSERT INTO rehearsal_state_v1(operation,slot,revision,artifact,binding,bundle,applied)
         VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            id(t.operation),
            s.slot()?,
            s.revision + 1,
            s.bytes,
            binding.to_string(),
            bundle.to_string(),
            timestamp(now)
        ],
    )?;
    let result = receipt(&tx, t, &event)?.context("missing application receipt")?;
    ensure!(
        valid_at(&tx, &t.decision_id, UtcTime::now())?.is_ok(),
        "approval expired"
    );
    tx.commit()?;
    Ok(result.receipt)
}

#[cfg(test)]
mod tests;
