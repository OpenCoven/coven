//! The definition refers to a unique owner registration, never its own digest.
//! Only an independently accepted projection supplies the final fingerprint.
use super::*;
use crate::automations::owner_grants;

#[derive(serde::Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registration {
    pub reference: String,
    pub automation_revision: u64,
    /// Accepted psyche.finite-subject.v1 pin from the agreement.
    pub subject: String,
}

pub(super) fn resolve(conn: &Connection, reference: &str, packet: &Value) -> Result<Terms> {
    ensure!(
        !conn.is_autocommit() && schema::has(conn, Adjunct::Finite)?,
        "missing agreement"
    );
    let pin: String = conn.query_row(
        "SELECT pin FROM automation_psyche_finite_v1 WHERE kind='terms' AND operation=?1",
        [reference],
        |r| r.get(0),
    )?;
    let t = current(conn, &pin)?;
    ensure!(t.reference() == reference, "changed agreement reference");
    check(&t, packet)?;
    if let Some(link) = &t.registration {
        link.verify(conn, &t, Some(packet))?;
        acceptance::verify_registration(conn, &t)?;
    }
    Ok(t)
}

impl Registration {
    pub(super) fn verify(
        &self,
        conn: &Connection,
        t: &Terms,
        packet: Option<&Value>,
    ) -> Result<()> {
        let resolved = self.owner_subject(conn, t, packet)?;
        ensure!(
            digest(&json!(["psyche.finite-subject.v1", resolved]))? == self.subject,
            "accepted owner subject differs"
        );
        Ok(())
    }

    pub(super) fn owner_subject(
        &self,
        conn: &Connection,
        t: &Terms,
        packet: Option<&Value>,
    ) -> Result<Value> {
        let subject = current_subject(
            conn,
            &t.automation,
            self.automation_revision,
            &self.reference,
        )?;
        let d = &subject["dispatch"];
        ensure!(
            d["principal"] == t.principal
                && d["definition"] == format!("sha256:{}", t.definition)
                && d["identity"] == t.familiar_revision
                && d["declaration"] == format!("sha256:{}", t.declaration),
            "changed registered subject"
        );
        if let Some(p) = packet {
            let b = &p["executionBinding"];
            let f = &b["familiar"];
            ensure!(
                b["base"]["automationRevision"] == self.automation_revision
                    && b["principal"]["authorizationProofRef"] == d["proof"]
                    && f["familiarRootId"] == d["root"]
                    && f["freshnessPolicyVersion"] == d["policy"]
                    && f["freshnessBoundSeconds"] == d["ceiling"]
                    && p["invocation"]["audience"] == d["audience"],
                "registered packet differs"
            );
        }
        Ok(subject)
    }
}

/// Both the draft and the acceptance path derive this value independently
/// from the owner's current snapshot. No client-supplied subject is trusted.
pub(super) fn current_subject(
    conn: &Connection,
    automation: &str,
    revision: u64,
    reference: &str,
) -> Result<Value> {
    let stored_revision = i64::try_from(revision)?;
    ensure!(
        !conn.is_autocommit()
            && reference.strip_prefix(FINITE_REFERENCE).is_some_and(valid)
            && revision > 0
            && owner_grants::current_and_active(conn, automation, revision)?.is_ok(),
        "invalid or inactive finite registration"
    );
    let (def, hash) = definition_at_revision(conn, automation, revision)?;
    let raw: String = conn.query_row(
        "SELECT definition_json FROM automation_definitions WHERE id=?1 AND revision=?2",
        params![automation, stored_revision],
        |r| r.get(0),
    )?;
    let stored: Value = serde_json::from_str(&raw)?;
    profile_request(&def, OUTCOME_PAIR_PROFILE)?;
    ensure!(
        stored["id"] == automation
            && digest(&stored)? == format!("sha256:{hash}")
            && stored["authority"]["psycheFiniteOutcome"] == reference,
        "changed registered definition"
    );
    let (grant, principal): (String, String) = conn.query_row(
        "SELECT g.request_digest, g.principal_id FROM automation_owner_grants g
         JOIN automation_owner_principal p ON p.singleton=1 AND p.principal_id=g.principal_id
         JOIN automation_command_adoptions c ON c.adoption_key=g.adoption_key
         AND c.command=g.command AND c.outcome='committed' AND c.revision=g.revision
         AND c.automation_id=g.automation_id AND c.request_digest=g.request_digest
         WHERE g.authority='owner_local' AND g.automation_id=?1 AND g.revision=?2",
        params![automation, stored_revision],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let live = crate::familiar_ledger::existing_live_head(
        conn,
        def.familiar_id.as_deref().context("missing familiar")?,
    )?
    .context("missing active familiar")?;
    let home = authority_keys::store_home(conn).context("persistent home required")?;
    ensure!(
        live.root.retired_at.is_none()
            && live.head.revoked_at.is_none()
            && live.head.status == "active"
            && valid(&grant)
            && crate::familiar_ledger::head_is_current(&home, &live)?,
        "changed registered subject"
    );
    Ok(json!({
        "dispatch": {
            "principal":principal, "proof":format!("owner-grant:{grant}"), "audience":"psyche.automation.v1",
            "automation":automation, "revision":revision, "definition":format!("sha256:{hash}"),
            "root":live.root.root_id, "identity":live.head.revision_id,
            "declaration":format!("sha256:{}",live.head.declaration_digest),
            "policy":crate::familiar_issuer::FRESHNESS_POLICY_VERSION,
            "ceiling":crate::familiar_issuer::FRESHNESS_BOUND_SECONDS
        },
        "generation": live.root.generation, "bundle":format!("sha256:{}",live.head.bundle_digest),
        "restrictions":digest(&stored["authority"])?
    }))
}

pub(super) fn principal_pin(subject: &Value) -> Result<String> {
    let dispatch = &subject["dispatch"];
    let identity = json!({
        "principalId":dispatch["principal"],
        "authorizationProofRef":dispatch["proof"],
        "authenticationState":"authenticated"
    });
    digest(&json!(["psyche.automation.v1", identity]))
}
