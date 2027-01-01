//! Register restrictions only. The historical reader cannot grant authority.
//! A signed decision and explicit single-use owner confirmation bind the full
//! projection. Registration and consumption commit together or both roll back.
mod inspection;
mod lifecycle;
mod samples;
use super::*;
use crate::automations::{owner_grants, threads_decisions as threads};
use threads::protected::{self, FINITE_PROFILE as PROFILE};

pub(in crate::automations::psyche_bridge) const SCHEMA: &str = "
CREATE TABLE automation_psyche_acceptance_v1(
 operation TEXT NOT NULL, phase TEXT NOT NULL CHECK(phase IN ('pending','terminal')),
 action TEXT NOT NULL, decision TEXT NOT NULL REFERENCES automation_threads_decisions(decision_id),
 pin TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY(operation,phase), UNIQUE(decision,phase)
);
CREATE INDEX finite_acceptance_pin ON automation_psyche_acceptance_v1(pin,phase);
CREATE TRIGGER retain_finite_acceptance BEFORE DELETE ON automation_psyche_acceptance_v1
 BEGIN SELECT RAISE(ABORT,'retained acceptance'); END;
CREATE TRIGGER immutable_finite_acceptance BEFORE UPDATE ON automation_psyche_acceptance_v1
 BEGIN SELECT RAISE(ABORT,'immutable acceptance'); END;";

#[derive(serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Candidate {
    operation: Uuid,
    automation_id: String,
    expected_revision: u64,
    chain: Vec<Link>,
}
#[derive(serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Link {
    intent: String,
    fingerprint: String,
}
#[derive(serde::Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Ticket {
    operation: Uuid,
    approval_id: String,
    decision_id: String,
    action_digest: String,
}

#[derive(Deserialize)]
#[serde(tag = "action", deny_unknown_fields, rename_all_fields = "camelCase")]
enum Command {
    #[serde(rename = "coven.automations.psyche.finite.subject.v1")]
    Subject {
        automation_id: String,
        expected_revision: u64,
        expected_reference: String,
    },
    #[serde(rename = "coven.automations.psyche.finite.prepare.v1")]
    Prepare { candidate: Candidate },
    #[serde(rename = "coven.automations.psyche.finite.approve.v1")]
    Approve {
        ticket: Ticket,
        confirm_registration: bool,
    },
    #[serde(rename = "coven.automations.psyche.finite.withdraw.v1")]
    Withdraw { ticket: Ticket },
    #[serde(rename = "coven.automations.psyche.finite.lookup.v1")]
    Lookup { operation: Uuid },
    #[serde(rename = "coven.automations.psyche.finite.inspect.v1")]
    Inspect {
        automation_id: String,
        expected_revision: u64,
        #[serde(default, deserialize_with = "inspection::supplied_revision")]
        agreement_revision: Option<u8>,
    },
    #[serde(rename = "coven.automations.psyche.finite.samples.v1")]
    Samples {
        automation_id: String,
        expected_revision: u64,
        agreement_revision: u8,
        expected_fingerprint: String,
    },
    #[serde(rename = "coven.automations.psyche.finite.status.v1")]
    Status {
        ticket: Ticket,
        expected_principal_id: String,
        expected_fingerprint: String,
    },
    #[serde(rename = "coven.automations.psyche.finite.revoke.v1")]
    Revoke {
        ticket: Ticket,
        expected_principal_id: String,
        expected_fingerprint: String,
        confirm_revocation: bool,
    },
}

fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().context("missing commitment")
}
fn pin(v: &Value, k: &str) -> Result<String> {
    let s = text(v, k)?;
    ensure!(
        s.strip_prefix("sha256:").is_some_and(valid),
        "invalid commitment"
    );
    Ok(s.to_owned())
}
fn time(v: &Value, k: &str) -> Result<i64> {
    let t = crate::timestamp::parse_rfc3339(text(v, k)?)?;
    ensure!(
        t.timestamp_subsec_nanos().is_multiple_of(1_000_000),
        "submillisecond agreement"
    );
    Ok(t.timestamp_millis())
}
fn number(v: &Value, k: &str) -> Result<u32> {
    Ok(v[k].as_u64().context("missing limit")?.try_into()?)
}

impl Candidate {
    fn read(&self, home: &Path) -> Result<Value> {
        ensure!(
            !self.operation.is_nil() && (1..=32).contains(&self.chain.len()),
            "invalid registration"
        );
        let input = json!({"profile":"psyche.finite-readback.v1","chain":self.chain});
        ensure!(
            serde_json::to_vec(&input)?.len() <= 16384,
            "finite input too large"
        );
        let installed = host::Installed::prepare(home)?;
        let report = installed.exchange(home, &input, HostOperation::FiniteRead)?;
        subject::check_readback(&report, &subject::negotiate(&installed, home)?)?;
        Ok(report)
    }

    fn bind(&self, conn: &Connection, report: &Value) -> Result<(Terms, Value)> {
        let v = &report["terms"];
        let last = self.chain.last().context("empty chain")?;
        let previous = self
            .chain
            .iter()
            .rev()
            .nth(1)
            .map(|l| l.fingerprint.clone());
        ensure!(
            report["profile"] == "psyche.finite-readback.v1"
                && report["status"] == "historical"
                && report["fingerprint"] == last.fingerprint
                && report.as_object().is_some_and(|o| o.len() == 4)
                && v["root"] == self.chain[0].intent
                && v["revision"] == self.chain.len() as u64
                && v.get("previous") == Some(&json!(previous))
                && v.as_object().is_some_and(|o| o.len() == 15)
                && matches!(
                    text(v, "response")?,
                    "Observe" | "Propose" | "RequestAuthorization"
                )
                && (v["response"] != "Observe" || v["repairs"] == 0),
            "different readback"
        );
        for key in ["criteria", "scope", "triggers"] {
            pin(v, key)?;
        }
        let (def, definition) =
            definition_at_revision(conn, &self.automation_id, self.expected_revision)?;
        if super::super::report::enabled(&def) {
            ensure!(
                v["response"] == "Observe"
                    && v["repairs"] == 0
                    && (1..=super::super::report::MAX_CHECKS).contains(&number(v, "checks")?),
                "disposable reports are observation only"
            );
            super::super::report::project(
                &authority_keys::store_home(conn).context("missing home")?,
                &def,
            )?;
        }
        let familiar = def.familiar_id.context("missing familiar")?;
        let live =
            crate::familiar_ledger::live_head(conn, &familiar)?.context("missing identity")?;
        let reference = def
            .authority
            .and_then(|a| a.psyche_finite_outcome)
            .context("registration required")?;
        let reg = Registration {
            reference,
            automation_revision: self.expected_revision,
            subject: pin(v, "familiar")?,
        };
        let t = Terms {
            root: text(v, "root")?.into(),
            revision: self.chain.len().try_into()?,
            previous,
            pin: pin(report, "fingerprint")?,
            automation: self.automation_id.clone(),
            definition,
            principal: owner_grants::read_owner_principal_id(conn)?.context("owner required")?,
            familiar_revision: live.head.revision_id,
            declaration: live.head.declaration_digest,
            checker: pin(v, "checker")?,
            start_ms: time(v, "start")?,
            expiry_ms: time(v, "expiry")?,
            freshness_seconds: number(v, "freshness_seconds")?,
            checks: number(v, "checks")?,
            repairs: number(v, "repairs")?,
            registration: Some(reg),
        };
        let reg = t.registration.as_ref().context("missing registration")?;
        let subject = reg.owner_subject(conn, &t, None)?;
        ensure!(
            digest(&json!(["psyche.finite-subject.v1", subject]))? == reg.subject
                && registration::principal_pin(&subject)? == pin(v, "principal")?,
            "owner mismatch"
        );
        let now = UtcTime::now().timestamp_millis();
        ensure!(
            t.checks > 0 && t.freshness_seconds > 0 && (t.start_ms..t.expiry_ms).contains(&now),
            "inactive terms"
        );
        let cwd = def.cwd.context("missing project")?;
        use crate::automations::trusted_authority::opaque_id;
        let binding = json!({"profile":PROFILE,"project":opaque_id("project",&cwd),"workspace":opaque_id("workspace",&cwd),"candidate":self,"readback":report,"subject":subject,"projection":t,"use":"single_use"});
        Ok((t, binding))
    }
}

// Each pending and terminal row is append-only. The signed action covers
// all of the displayed terms, chain, current grant and identity.
fn insert(
    tx: &Transaction<'_>,
    ticket: &Ticket,
    phase: &str,
    pin: &str,
    body: &Value,
) -> Result<()> {
    tx.execute(
        "INSERT INTO automation_psyche_acceptance_v1 VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            ticket.operation.to_string(),
            phase,
            ticket.action_digest,
            ticket.decision_id,
            pin,
            body.to_string()
        ],
    )?;
    Ok(())
}

fn pending(conn: &Connection, op: Uuid) -> Result<(Ticket, Value)> {
    ensure!(
        schema::has(conn, Adjunct::Acceptance)?,
        "no registration history"
    );
    let (body,action,id,pin):(String,String,String,String)=conn.query_row(
 "SELECT body,action,decision,pin FROM automation_psyche_acceptance_v1 WHERE operation=?1 AND phase='pending'",
 [op.to_string()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    let proposal: Value = serde_json::from_str(&body)?;
    let ticket: Ticket = serde_json::from_value(proposal["ticket"].clone())?;
    let d = threads::recorded_existing(conn, &id)?.map_err(|_| anyhow!("invalid decision"))?;
    ensure!(
        ticket.operation == op
            && ticket.decision_id == id
            && ticket.action_digest == action
            && proposal["binding"]["candidate"]["operation"] == op.to_string()
            && proposal["binding"]["projection"]["pin"] == pin
            && proposal["event"]["approval_id"] == ticket.approval_id
            && d.outcome == "requires_approval"
            && d.request["versions"]["manifest"] == PROFILE
            && d.request["action"]["digest"] == action
            && digest(&proposal["binding"])? == action
            && d.request["replay"]["expires_at"] == proposal["expiresAt"],
        "registration proof differs"
    );
    Ok((ticket, proposal))
}

fn terminal(conn: &Connection, t: &Ticket, proposal: &Value) -> Result<Option<Value>> {
    let row: Option<(String, String, String, String)> = conn
        .query_row(
            "SELECT body,action,decision,pin FROM automation_psyche_acceptance_v1
             WHERE operation=?1 AND phase='terminal'",
            [t.operation.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((raw, action, decision, pin)) = row else {
        return Ok(None);
    };
    ensure!(
        t.action_digest == action
            && t.decision_id == decision
            && proposal["binding"]["projection"]["pin"] == pin,
        "terminal identity mismatch"
    );
    let row: Value = serde_json::from_str(&raw)?;
    ensure!(row["ticket"] == json!(t), "terminal mismatch");
    if row["status"] == "withdrawn" {
        return Ok(Some(row));
    }
    let d = threads::recorded_existing(conn, &t.decision_id)?
        .map_err(|_| anyhow!("invalid decision"))?;
    protected::check_consumed_bundle(
        conn,
        &d,
        &proposal["event"],
        &row["bundle"],
        text(&row, "at")?,
    )?;
    let receipt = json!({"ticket":t,"status":"registered","fingerprint":proposal["binding"]["projection"]["pin"],"at":row["at"]});
    ensure!(
        row["status"] == "registered" && row["fingerprint"] == receipt["fingerprint"],
        "receipt mismatch"
    );
    Ok(Some(receipt))
}

pub(super) fn verify_registration(conn: &Connection, t: &Terms) -> Result<(Value, Value)> {
    ensure!(
        schema::has(conn, Adjunct::Acceptance)?,
        "missing acceptance evidence"
    );
    let mut stmt = conn.prepare(
        "SELECT operation FROM automation_psyche_acceptance_v1
         WHERE pin=?1 AND phase='terminal' AND json_extract(body,'$.status')='registered'
         LIMIT 2",
    )?;
    let mut rows = stmt.query([&t.pin])?;
    let operation: String = rows.next()?.context("missing confirmation")?.get(0)?;
    ensure!(rows.next()?.is_none(), "ambiguous registration");
    let (ticket, proposal) = pending(conn, Uuid::parse_str(&operation)?)?;
    let receipt = terminal(conn, &ticket, &proposal)?.context("missing signed confirmation")?;
    ensure!(
        receipt["status"] == "registered" && proposal["binding"]["projection"] == json!(t),
        "accepted limits differ"
    );
    Ok((proposal, receipt))
}

fn prepare(conn: &Connection, home: &Path, c: Candidate, report: Value) -> Result<Value> {
    authority_keys::ensure_role_keys(conn, home, UtcTime::now())?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let (t, binding) = c.bind(&tx, &report)?;
    threads::ensure_threads_decisions_schema(&tx)?;
    ensure_schema(&tx)?;
    tx.execute_batch(super::super::protected::DDL)?;
    schema::ensure_adjunct(&tx, Adjunct::Acceptance)?;
    let action = digest(&binding)?;
    let op = c.operation;
    let now = UtcTime::now();
    let expires = (now + jiff::SignedDuration::from_secs(300))
        .min(UtcTime::from_timestamp_millis(t.expiry_ms).context("expiry")?)
        .millis_z();
    let manifest = digest(&json!([PROFILE, "state.mutate", "finite-registration"]))?;
    let policy_digest = digest(&json!([PROFILE, "R3", "human_per_run", "single_use"]))?;
    let subject = &binding["subject"];
    use crate::familiar_issuer::{self, BindingPurpose, BindingRequest, TargetType};
    let def = definition_at_revision(&tx, &t.automation, c.expected_revision)?.0;
    let evidence = familiar_issuer::issue_in(
        &tx,
        home,
        &BindingRequest {
            familiar_id: def.familiar_id.as_deref().context("missing familiar")?,
            purpose: BindingPurpose::HistoricalVerification,
            target_type: TargetType::AutomationAttempt,
            target_id: &format!("finite:{op}"),
            principal_id: &t.principal,
        },
        now,
    )?
    .map_err(|_| anyhow!("missing current identity"))?;
    ensure!(
        subject["dispatch"]["root"] == evidence.authority.familiar_root_id.as_str(),
        "familiar changed"
    );
    let request = json!({
      "schema_version":"opencoven.automation-authorization-request/v1","request_id":format!("request:{op}"),
      "principal":{"id":t.principal,"authorization_proof_ref":subject["dispatch"]["proof"]},
      "replay":{"nonce":format!("nonce:{}",Uuid::new_v4()),"adoption_key":format!("finite:{op}"),"issued_at":now.millis_z(),"expires_at":expires},
      "familiar":{"id":subject["dispatch"]["root"],"embodiment_digest":format!("sha256:{}",evidence.binding_digest)},
      "automation":{"id":t.automation,"definition_revision":c.expected_revision,"definition_digest":subject["dispatch"]["definition"]},
      "execution":{"occurrence_id":format!("occ:{op}"),"run_id":format!("run:{op}"),"attempt":1,"fence_generation":1},
      "action":{"type":"state.migrate","digest":action,"risk_class":"R3","proposal_safe":false},
      "requested_capabilities":["state.mutate"],
      "scopes":[{"kind":"filesystem","root":"workspace","path":"finite-registration","access":"write","recursive":false}],
      "context":{"project_id":binding["project"],"workspace_id":binding["workspace"],"runtime":{"id":"runtime:finite-registration","descriptor_digest":manifest,"capabilities":["state.mutate"]}},
      "versions":{"profile":"1.0.0","policy":PROFILE,"policy_digest":policy_digest,"manifest":PROFILE,"manifest_digest":manifest},
      "previous_approval_digest":null,"conditions":["deterministic_validation","rollback_plan"],
      "data":{"sensitivity":"internal","retention":"authority_evidence_90d"}
    });
    let policy = json!({"now":now.millis_z(),"policy":PROFILE,"policy_digest":policy_digest,"manifest":PROFILE,"manifest_digest":manifest,
 "recurring_grants":[],"protected_owner_approval":false,"recurring_approval_allowed":false});
    let d = threads::decide_in(&tx, home, &request, &policy, now)?
        .map_err(|e| anyhow!("registration refused: {e:?}"))?;
    ensure!(
        d.outcome == "requires_approval"
            && d.decision["approval_requirement"]["profile"] == "human_per_run"
            && d.decision["approval_requirement"]["recurring_allowed"] == false
            && d.request["principal"]["id"] == t.principal,
        "single owner approval required"
    );
    let ticket = Ticket {
        operation: op,
        approval_id: format!("approval:{op}"),
        decision_id: text(&d.decision, "decision_id")?.into(),
        action_digest: action,
    };
    let event = protected::request_event(&tx, home, &d, &ticket.approval_id)?;
    let proposal = json!({"status":"pending","ticket":ticket,"binding":binding,"expiresAt":expires,"event":event});
    insert(&tx, &ticket, "pending", &t.pin, &proposal)?;
    tx.commit()?;
    Ok(proposal)
}

fn resolve(
    conn: &Connection,
    home: &Path,
    t: Ticket,
    read: impl FnOnce(&Candidate) -> Result<Value>,
) -> Result<Value> {
    let (expected, proposal) = pending(conn, t.operation)?;
    ensure!(expected == t, "confirmation differs");
    if let Some(receipt) = terminal(conn, &t, &proposal)? {
        return Ok(receipt);
    }
    let c: Candidate = serde_json::from_value(proposal["binding"]["candidate"].clone())?;
    // Do not hold a writer lock while talking to the installed local reader.
    let report = read(&c)?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let (expected, fresh) = pending(&tx, t.operation)?;
    ensure!(expected == t && fresh == proposal, "request changed");
    if let Some(receipt) = terminal(&tx, &t, &proposal)? {
        return Ok(receipt);
    }
    let (terms, binding) = c.bind(&tx, &report)?;
    ensure!(binding == proposal["binding"], "agreement changed");
    let now = UtcTime::now();
    let d =
        threads::valid_at(&tx, &t.decision_id, now)?.map_err(|_| anyhow!("expired decision"))?;
    ensure!(!threads::consumed(&tx, &t.decision_id)?, "already consumed");
    let bundle = protected::finite_consent(&tx, home, &d, &proposal["event"], now)?;
    install(&tx, &terms)?;
    insert(
        &tx,
        &t,
        "terminal",
        &terms.pin,
        &json!({"ticket":t,"fingerprint":terms.pin,"status":"registered","bundle":bundle,"at":now.millis_z()}),
    )?;
    let receipt = terminal(&tx, &t, &proposal)?.context("missing receipt")?;
    current(&tx, &terms.pin)?;
    verify_registration(&tx, &terms)?;
    ensure!(
        threads::valid_at(&tx, &t.decision_id, UtcTime::now())?.is_ok(),
        "expired approval"
    );
    tx.commit()?;
    Ok(receipt)
}

pub(in crate::automations::psyche_bridge) fn execute(
    conn: &Connection,
    payload: &Value,
) -> Result<Value> {
    let home = authority_keys::store_home(conn).context("persistent home required")?;
    match serde_json::from_value(payload.clone())? {
        Command::Subject {
            automation_id,
            expected_revision,
            expected_reference,
        } => subject::observe(
            conn,
            &automation_id,
            expected_revision,
            &expected_reference,
            || subject::negotiate(&host::Installed::prepare(&home)?, &home),
        ),
        Command::Prepare { candidate } => {
            let report = candidate.read(&home)?;
            prepare(conn, &home, candidate, report)
        }
        Command::Approve {
            ticket,
            confirm_registration,
        } => {
            ensure!(confirm_registration, "explicit confirmation required");
            resolve(conn, &home, ticket, |c| c.read(&home))
        }
        Command::Withdraw { ticket } => {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let (expected, p) = pending(&tx, ticket.operation)?;
            ensure!(
                expected == ticket && terminal(&tx, &ticket, &p)?.is_none(),
                "not pending"
            );
            let row = json!({"status":"withdrawn","ticket":ticket});
            insert(
                &tx,
                &ticket,
                "terminal",
                text(&p["binding"]["projection"], "pin")?,
                &row,
            )?;
            tx.commit()?;
            Ok(row)
        }
        Command::Inspect {
            automation_id,
            expected_revision,
            agreement_revision,
        } => inspection::inspect(conn, &automation_id, expected_revision, agreement_revision),
        Command::Samples {
            automation_id,
            expected_revision,
            agreement_revision,
            expected_fingerprint,
        } => samples::inspect(
            conn,
            &home,
            &automation_id,
            expected_revision,
            agreement_revision,
            &expected_fingerprint,
        ),
        Command::Status {
            ticket,
            expected_principal_id,
            expected_fingerprint,
        } => lifecycle::status(conn, ticket, &expected_principal_id, &expected_fingerprint),
        Command::Revoke {
            ticket,
            expected_principal_id,
            expected_fingerprint,
            confirm_revocation,
        } => {
            ensure!(confirm_revocation, "explicit revocation required");
            lifecycle::stop(conn, ticket, &expected_principal_id, &expected_fingerprint)
        }
        Command::Lookup { operation } => {
            let (ticket, p) = pending(conn, operation)?;
            Ok(terminal(conn, &ticket, &p)?.unwrap_or(p))
        }
    }
}

#[cfg(all(test, unix))]
pub(in crate::automations::psyche_bridge) fn exercise(
    conn: &Connection,
    home: &Path,
    t: &Terms,
) -> Result<Value> {
    let reg = t.registration.as_ref().unwrap();
    let grant =
        owner_grants::activation_grant(conn, &t.automation, reg.automation_revision)?.unwrap();
    let principal = digest(
        &json!(["psyche.automation.v1",{"principalId":t.principal,"authorizationProofRef":format!("owner-grant:{}",grant.request_digest),"authenticationState":"authenticated"}]),
    )?;
    let c = || Candidate {
        operation: Uuid::new_v4(),
        automation_id: t.automation.clone(),
        expected_revision: reg.automation_revision,
        chain: t
            .previous
            .iter()
            .chain(std::iter::once(&t.pin))
            .enumerate()
            .map(|(i, pin)| Link {
                intent: if i == 0 {
                    t.root.clone()
                } else {
                    format!("{}-successor", t.root)
                },
                fingerprint: pin.clone(),
            })
            .collect(),
    };
    let report = json!({"profile":"psyche.finite-readback.v1","status":"historical","fingerprint":t.pin,"terms":{
 "root":t.root,"previous":t.previous,"revision":t.revision,"principal":principal,"familiar":reg.subject,"criteria":digest(&json!("criteria"))?,
 "scope":digest(&json!("scope"))?,"triggers":digest(&json!("triggers"))?,"checker":t.checker,
 "checks":t.checks,"repairs":t.repairs,"freshness_seconds":t.freshness_seconds,"response":if t.repairs==0 {"Observe"} else {"Propose"},
 "start":UtcTime::from_timestamp_millis(t.start_ms).unwrap().millis_z(),"expiry":UtcTime::from_timestamp_millis(t.expiry_ms).unwrap().millis_z()}});
    // Change one field at a time in a valid owner snapshot. A missing
    // transaction must not accidentally make every negative case pass.
    let tx = conn.unchecked_transaction()?;
    c().bind(&tx, &report)?;
    for (field, value) in [
        ("checks", json!(0)),
        ("freshness_seconds", json!(0)),
        ("expiry", report["terms"]["start"].clone()),
        ("response", json!("Apply")),
        ("principal", digest(&json!("different principal"))?.into()),
        ("familiar", digest(&json!("different subject"))?.into()),
        ("previous", json!(t.pin)),
        ("unexpected", json!(true)),
    ] {
        let mut invalid = report.clone();
        invalid["terms"][field] = value;
        assert!(c().bind(&tx, &invalid).is_err(), "accepted changed {field}");
    }
    if t.repairs == 0 {
        let mut boundary = report.clone();
        boundary["terms"]["checks"] = json!(16);
        c().bind(&tx, &boundary)?;
        boundary["terms"]["checks"] = json!(17);
        assert!(c().bind(&tx, &boundary).is_err());
        for (response, repairs) in [("Propose", 0), ("RequestAuthorization", 0), ("Observe", 1)] {
            let mut denied = report.clone();
            denied["terms"]["response"] = json!(response);
            denied["terms"]["repairs"] = json!(repairs);
            assert!(c().bind(&tx, &denied).is_err());
        }
    }
    tx.commit()?;
    let p = prepare(conn, home, c(), report.clone())?;
    let confirm = json!({"action":"coven.automations.psyche.finite.approve.v1","ticket":p["ticket"],"confirmRegistration":true});
    assert!(crate::automations::psyche_bridge::execute(
        &confirm,
        conn,
        CommandAuthority::Unauthenticated
    )
    .is_err());
    let mut extra = confirm.clone();
    extra["checks"] = json!(8);
    assert!(serde_json::from_value::<Command>(extra).is_err());
    let mut no = confirm.clone();
    no["confirmRegistration"] = json!(false);
    assert!(execute(conn, &no).is_err());
    let withdraw =
        json!({"action":"coven.automations.psyche.finite.withdraw.v1","ticket":p["ticket"]});
    assert_eq!(execute(conn, &withdraw)?["status"], "withdrawn");
    let withdrawn = resolve(
        conn,
        home,
        serde_json::from_value(p["ticket"].clone())?,
        |_| panic!("withdrawn"),
    )?;
    assert_eq!(withdrawn["status"], "withdrawn");
    let proposal = prepare(conn, home, c(), report.clone())?;
    let ticket = || serde_json::from_value::<Ticket>(proposal["ticket"].clone()).unwrap();
    let decision = threads::recorded_existing(conn, &ticket().decision_id)?.unwrap();
    assert!(protected::consent(conn, home, &decision, &proposal["event"], UtcTime::now()).is_err());
    let mut changed = ticket();
    changed.action_digest = t.pin.clone();
    assert!(resolve(conn, home, changed, |_| panic!("wrong ticket")).is_err());
    let mut drift = report.clone();
    drift["terms"]["checks"] = json!(100);
    assert!(resolve(conn, home, ticket(), |_| Ok(drift)).is_err());
    assert!(!threads::consumed(conn, &ticket().decision_id)?);
    conn.execute_batch("CREATE TEMP TRIGGER fail_terminal BEFORE INSERT ON automation_psyche_acceptance_v1 WHEN NEW.phase='terminal' BEGIN SELECT RAISE(ABORT,'fixture fault'); END;")?;
    let failed = resolve(conn, home, ticket(), |_| Ok(report.clone())).unwrap_err();
    ensure!(
        failed.to_string().contains("fixture fault"),
        "unexpected error: {failed:#}"
    );
    conn.execute_batch("DROP TRIGGER temp.fail_terminal")?;
    assert!(!threads::consumed(conn, &ticket().decision_id)?);
    let receipt = resolve(conn, home, ticket(), |_| Ok(report.clone()))?;
    let mut drifted: Terms = serde_json::from_value(json!(t))?;
    drifted.checks += 1;
    assert!(verify_registration(conn, &drifted).is_err());
    let mut stale = c();
    stale.expected_revision += 1;
    assert!(prepare(conn, home, stale, report).is_err());
    assert_eq!(receipt["status"], "registered");
    assert_eq!(
        receipt,
        resolve(conn, home, ticket(), |_| panic!("replay"))?
    );
    assert!(threads::consumed(conn, &ticket().decision_id)?);
    Ok(receipt["ticket"].clone())
}
