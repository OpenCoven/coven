//! Additional restrictions on already authorized v2 checks. Only the trusted
//! agreement owner can install a projection. A definition can reference one,
//! never supply its terms. This module issues no permission or approval.
use super::*;
use schema::Adjunct;

pub(super) mod acceptance;
mod registration;
pub(super) mod subject;
#[cfg(test)]
mod tests;
pub(crate) use registration::Registration;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS automation_psyche_finite_v1 (
 root TEXT NOT NULL, revision INTEGER NOT NULL CHECK(revision>0), pin TEXT NOT NULL,
 kind TEXT NOT NULL CHECK(kind IN ('terms','check','repair','revoked')),
 operation TEXT NOT NULL, body TEXT NOT NULL,
 PRIMARY KEY(pin,kind,operation),
 UNIQUE(kind,operation)
);
CREATE UNIQUE INDEX finite_revision ON automation_psyche_finite_v1(root,revision) WHERE kind='terms';
CREATE INDEX finite_spending ON automation_psyche_finite_v1(pin,kind);
CREATE TRIGGER retain_finite BEFORE DELETE ON automation_psyche_finite_v1
 BEGIN SELECT RAISE(ABORT,'retained finite admission'); END;
CREATE TRIGGER immutable_finite BEFORE UPDATE ON automation_psyche_finite_v1
 BEGIN SELECT RAISE(ABORT,'immutable finite admission'); END;";

#[derive(serde::Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Terms {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration: Option<Registration>,
    pub root: String,
    pub revision: i64,
    pub previous: Option<String>,
    /// Psyche fingerprint including criteria, dependency policy and scope.
    pub pin: String,
    pub automation: String,
    pub definition: String,
    pub principal: String,
    pub familiar_revision: String,
    pub declaration: String,
    /// Exact digest and verifier enrollments including executable digests.
    pub checker: String,
    pub freshness_seconds: u32,
    pub start_ms: i64,
    pub expiry_ms: i64,
    pub checks: u32,
    pub repairs: u32,
}

impl Terms {
    fn reference(&self) -> &str {
        self.registration
            .as_ref()
            .map_or(&self.pin, |r| &r.reference)
    }
}

fn valid(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn prior(conn: &Connection, root: &str) -> Result<Option<(i64, String)>> {
    Ok(conn.query_row("SELECT revision,pin FROM automation_psyche_finite_v1 WHERE root=?1 AND kind='terms' ORDER BY revision DESC LIMIT 1",[root],|r|Ok((r.get(0)?,r.get(1)?))).optional()?)
}

// Production callers install only in the same transaction as signed acceptance.
pub(crate) fn install(tx: &Transaction<'_>, t: &Terms) -> Result<()> {
    ensure!(
        !t.root.is_empty()
            && !t.automation.is_empty()
            && !t.principal.is_empty()
            && t.pin.strip_prefix("sha256:").is_some_and(valid)
            && valid(&t.definition)
            && !t.familiar_revision.is_empty()
            && valid(&t.declaration)
            && t.checker.strip_prefix("sha256:").is_some_and(valid)
            && t.freshness_seconds > 0
            && t.checks > 0
            && t.start_ms < t.expiry_ms
            && t.revision > 0,
        "invalid terms"
    );
    if let Some(registration) = &t.registration {
        registration.verify(tx, t, None)?;
    }
    schema::ensure_adjunct(tx, Adjunct::Finite)?;
    let prior = prior(tx, &t.root)?;
    ensure!(
        match prior {
            None => t.revision == 1 && t.previous.is_none(),
            Some((n, pin)) =>
                n.checked_add(1) == Some(t.revision) && t.previous.as_ref() == Some(&pin),
        },
        "agreement predecessor differs"
    );
    tx.execute(
        "INSERT INTO automation_psyche_finite_v1 VALUES(?1,?2,?3,'terms',?4,?5)",
        params![
            t.root,
            t.revision,
            t.pin,
            t.reference(),
            serde_json::to_string(t)?
        ],
    )?;
    Ok(())
}

fn retained(conn: &Connection, pin: &str) -> Result<(Terms, bool)> {
    ensure!(
        !conn.is_autocommit() && schema::has(conn, Adjunct::Finite)?,
        "missing agreement"
    );
    let (root,revision,body,operation,revoked):(String,i64,String,String,bool)=conn.query_row(
        "SELECT root,revision,body,operation,EXISTS(SELECT 1 FROM automation_psyche_finite_v1 WHERE pin=?1 AND kind='revoked')
         FROM automation_psyche_finite_v1 WHERE pin=?1 AND kind='terms'",[pin],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    let terms: Terms = serde_json::from_str(&body)?;
    ensure!(
        terms.root == root
            && terms.revision == revision
            && terms.pin == pin
            && terms.reference() == operation,
        "stored agreement differs"
    );
    Ok((terms, revoked))
}

fn current(conn: &Connection, pin: &str) -> Result<Terms> {
    let (terms, revoked) = retained(conn, pin)?;
    let now = UtcTime::now().timestamp_millis();
    ensure!(
        !revoked
            && prior(conn, &terms.root)? == Some((terms.revision, pin.to_owned()))
            && (terms.start_ms..terms.expiry_ms).contains(&now),
        "inactive agreement"
    );
    Ok(terms)
}

pub(crate) fn revoke(tx: &Transaction<'_>, pin: &str) -> Result<()> {
    ensure!(schema::has(tx, Adjunct::Finite)?, "missing agreement");
    ensure!(tx.execute(
        "INSERT INTO automation_psyche_finite_v1 SELECT root,revision,pin,'revoked',pin,'' FROM automation_psyche_finite_v1 WHERE pin=?1 AND kind='terms'",
        [pin],
    )?==1,"unknown agreement");
    Ok(())
}

fn charge(
    conn: &Connection,
    t: &Terms,
    kind: &str,
    operation: &str,
    body: &str,
    limit: u32,
) -> Result<()> {
    ensure!(
        conn.execute(
            "INSERT INTO automation_psyche_finite_v1 SELECT ?1,?2,?3,?4,?5,?6
        WHERE (SELECT COUNT(*) FROM automation_psyche_finite_v1 WHERE pin=?3 AND kind=?4) < ?7",
            params![t.root, t.revision, t.pin, kind, operation, body, limit]
        )? == 1,
        "finite allowance exhausted"
    );
    Ok(())
}

fn check(t: &Terms, packet: &Value) -> Result<()> {
    let binding = &packet["executionBinding"];
    let base = &binding["base"];
    ensure!(
        base["automationId"] == t.automation
            && base["definitionDigest"]["value"] == t.definition
            && binding["principal"]["principalId"] == t.principal
            && binding["familiar"]["identityRevisionId"] == t.familiar_revision
            && binding["familiar"]["declarationDigest"]["value"] == t.declaration
            && digest(&packet["invocation"]["workerEnrollment"])? == t.checker
            && packet["invocation"]["profile"] == OUTCOME_PAIR_PROFILE,
        "agreement binding changed"
    );
    Ok(())
}

pub(super) fn reserve_check(
    conn: &Connection,
    reference: &str,
    packet: &Value,
    adapter: &TrustedAuthority<'_>,
    sample: Option<&Report>,
) -> Result<()> {
    let t = registration::resolve(conn, reference, packet)?;
    let body = match sample {
        Some(report) => report::charge_body(conn, adapter, &t, packet, report)?,
        None => digest(packet)?,
    };
    charge(
        conn,
        &t,
        "check",
        packet["invocation"]["invocationKey"]
            .as_str()
            .context("missing key")?,
        &body,
        t.checks,
    )
}

/// Authenticate the original signed registration without consulting today's grant,
/// expiry, project contents or a replacement agreement.
pub(super) fn retained_report(
    conn: &Connection,
    reference: &str,
    key: &str,
    packet: &Value,
) -> Result<Value> {
    ensure!(schema::has(conn, Adjunct::Finite)?, "missing finite ledger");
    let (terms,body,pin,root,revision):(String,String,String,String,i64)=conn.query_row(
        "SELECT t.body,c.body,t.pin,t.root,t.revision FROM automation_psyche_finite_v1 t
         JOIN automation_psyche_finite_v1 c ON c.pin=t.pin AND c.root=t.root AND c.revision=t.revision
         WHERE t.kind='terms' AND t.operation=?1 AND c.kind='check' AND c.operation=?2",
        params![reference,key],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    let t: Terms = serde_json::from_str(&terms)?;
    let evidence: Value = serde_json::from_str(&body)?;
    let link = t
        .registration
        .as_ref()
        .context("missing report registration")?;
    ensure!(
        t.root == root
            && t.revision == revision
            && t.pin == pin
            && link.reference == reference
            && t.repairs == 0
            && packet["invocation"]["automationRevision"] == link.automation_revision
            && evidence["agreement"] == pin
            && evidence["agreementRevision"] == revision,
        "different report registration"
    );
    check(&t, packet)?;
    acceptance::verify_registration(conn, &t)?;
    Ok(evidence)
}

pub(super) fn entry(conn: &Connection, packet: &Value) -> Result<()> {
    if packet["invocation"]["profile"] != OUTCOME_PAIR_PROFILE {
        return Ok(());
    }
    let base = &packet["executionBinding"]["base"];
    let raw: String = conn.query_row(
        "SELECT definition_json FROM automation_runs WHERE id=?1",
        [base["runId"].as_str()],
        |r| r.get(0),
    )?;
    ensure!(
        base["definitionDigest"]["value"]
            == super::super::contract::migration::definition_digest(&raw)?,
        "changed checker definition"
    );
    let def: RoutineDefinition = serde_json::from_str(&raw)?;
    if let Some(reference) = def
        .authority
        .as_ref()
        .and_then(|a| a.psyche_finite_outcome.as_deref())
    {
        let t = registration::resolve(conn, reference, packet)?;
        if report::enabled(&def) {
            let home = authority_keys::store_home(conn).context("missing issuer home")?;
            return report::recheck(conn, &home, &def, packet, &t);
        }
        let pin = &t.pin;
        let found:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM automation_psyche_finite_v1 WHERE pin=?1 AND kind='check' AND operation=?2 AND body=?3)",
            params![pin,packet["invocation"]["invocationKey"].as_str(),digest(packet)?],|r|r.get(0))?;
        ensure!(found, "missing check reservation");
    }
    Ok(())
}

/// Charge at most one response for a settled negative checker observation.
/// The trusted caller must check moving dependencies and obtain independent
/// dispatch authority in this same transaction. This never authorizes entry.
#[allow(dead_code)]
pub(crate) fn reserve_repair(
    tx: &Transaction<'_>,
    home: &Path,
    pin: &str,
    key: &str,
) -> Result<bool> {
    let packet = required_packet(tx, key)?;
    let t = current(tx, pin)?;
    check(&t, &packet)?;
    entry(tx, &packet)?;
    let base = &packet["executionBinding"]["base"];
    let revision = base["automationRevision"]
        .as_u64()
        .context("missing revision")?;
    ensure!(
        super::super::owner_grants::current_and_active(tx, &t.automation, revision)?.is_ok(),
        "inactive checker"
    );
    let (def, hash) = definition_at_revision(tx, &t.automation, revision)?;
    let auth = def.authority.as_ref().context("missing authority")?;
    ensure!(
        !report::enabled(&def),
        "disposable reports cannot fund repairs"
    );
    ensure!(
        hash == t.definition && auth.psyche_finite_outcome.as_deref() == Some(t.reference()),
        "changed agreement"
    );
    let live = crate::familiar_ledger::live_head(
        tx,
        def.familiar_id.as_deref().context("missing familiar")?,
    )?
    .context("unknown familiar")?;
    ensure!(
        live.head.status == "active"
            && live.head.revision_id == t.familiar_revision
            && live.head.declaration_digest == t.declaration
            && super::super::owner_grants::read_owner_principal_id(tx)?.as_ref()
                == Some(&t.principal),
        "identity changed"
    );
    let request = profile_request(&def, OUTCOME_PAIR_PROFILE)?;
    let project = Path::new(def.cwd.as_deref().context("missing project")?);
    ensure!(
        read_operation_input(
            home,
            project,
            &auth.scopes,
            request.input_path().context("missing input")?
        )? == request.text().context("missing source")?,
        "input changed"
    );
    let observation = read_receipt(tx, home, &packet, key)?.context("missing observation")?;
    ensure!(settles_failed(&packet)?.is_some(), "no regression");
    let at = observation["baseReceipt"]["producedAt"]
        .as_str()
        .context("missing time")?
        .parse::<UtcTime>()?
        .timestamp_millis();
    let now = UtcTime::now().timestamp_millis();
    ensure!(
        at >= t.start_ms
            && at <= now
            && now < t.expiry_ms
            && now - at < i64::from(t.freshness_seconds) * 1000,
        "stale observation"
    );
    let evidence = digest(&observation)?;
    let existing:Option<String>=tx.query_row("SELECT body FROM automation_psyche_finite_v1 WHERE pin=?1 AND kind='repair' AND operation=?2",params![pin,key],|r|r.get(0)).optional()?;
    if let Some(body) = existing {
        ensure!(body == evidence, "changed observation");
        return Ok(false);
    }
    charge(tx, &t, "repair", key, &evidence, t.repairs)?;
    Ok(true)
}
