//! Owner-only sampling. The report records what the owner read, including the
//! reporter's dependency commitment. No assertion about its sources is inferred.
use super::*;
use crate::automations::ed25519_trust::{authenticate_authority_object, TrustedKeys};

pub(super) const LOOKUP: &str = "coven.automations.psyche.report.lookup.v1";
pub(super) const PROFILE: &str = "coven.psyche.disposable-report.v1";
const DOMAIN: &[u8] = b"opencoven:coven-psyche-disposable-report:v1";

pub(super) fn enabled(def: &RoutineDefinition) -> bool {
    def.authority
        .as_ref()
        .is_some_and(|a| a.psyche_input_projection == Some(InputProjection::DisposableReportV1))
}

// A fresh registration and every fresh gate require the exact owner-private
// canonical project in temporary storage. Historical reads need no directory.
#[cfg(unix)]
pub(super) fn project(home: &Path, def: &RoutineDefinition) -> Result<std::fs::Metadata> {
    use std::os::unix::fs::MetadataExt;
    let path = Path::new(def.cwd.as_deref().context("no report project")?);
    let dir = path.symlink_metadata()?;
    let temporary = [std::env::temp_dir(), std::path::PathBuf::from("/tmp")]
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .any(|root| root.parent().is_some() && root != path && path.starts_with(root));
    ensure!(
        temporary
            && path.canonicalize()? == path
            && dir.is_dir()
            && dir.uid() == home.metadata()?.uid()
            && dir.mode() & 0o077 == 0,
        "a private disposable project is required"
    );
    Ok(dir)
}

#[cfg(not(unix))]
pub(super) fn project(_home: &Path, _def: &RoutineDefinition) -> Result<std::fs::Metadata> {
    Err(unsupported_host_platform())
}

pub(super) fn read(
    home: &Path,
    definition: &RoutineDefinition,
    request: &PsycheRequest,
    admission: bool,
) -> Result<(PsycheRequest, Option<Report>)> {
    let authority = definition.authority.as_ref().context("missing authority")?;
    let root = Path::new(definition.cwd.as_deref().context("no project")?);
    let path = request.input_path().context("expected read-only input")?;
    if enabled(definition) {
        if !admission {
            return Err(refused(
                ErrorCode::CapabilityUnsupported,
                "Reports require admission for both workers.",
            ));
        }
        let checked = project(home, definition).map_err(|_| {
            refused(
                ErrorCode::AuthorityRequired,
                "Disposable project unavailable.",
            )
        })?;
        let text =
            read_checked_operation_input(home, root, &authority.scopes, path, Some(&checked))?;
        let source = Report::parse(&text)
            .map_err(|_| refused(ErrorCode::ValidationFailed, "Invalid disposable report."))?;
        return Ok((source.request(request)?, Some(source)));
    }
    let expected = request
        .text()
        .context("worker input requires a read-only request")?;
    if read_operation_input(home, root, &authority.scopes, path)? != expected {
        return Err(refused(
            ErrorCode::ValidationFailed,
            "Psyche input differs from the authorized definition.",
        ));
    }
    Ok((request.clone(), None))
}

/// Limit the amount of authenticated history a fresh decision may need to inspect.
/// Other finite definitions keep their original limits.
pub(super) const MAX_CHECKS: u32 = 16;

enum Gate {
    Reservation,
    Entry,
}

/// Authenticate every charged packet before ordering revisions. A damaged row
/// cannot select itself out of consideration by asserting a lower number.
fn history(
    conn: &Connection,
    terms: &finite::Terms,
    packet: &Value,
    gate: Gate,
) -> Result<Option<(u64, String)>> {
    ensure!(
        !conn.is_autocommit()
            && terms.registration.is_some()
            && terms.repairs == 0
            && (1..=MAX_CHECKS).contains(&terms.checks),
        "bounded observation registration required"
    );
    let current = packet["invocation"]["invocationKey"]
        .as_str()
        .context("missing invocation key")?;
    // A partial restore cannot refund a charge or forget the latest sample.
    // During reservation only the new packet can lack a check row.
    let missing: bool = conn.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM automation_runs r JOIN automation_attempts a ON a.run_id=r.id
           JOIN automation_psyche_invocations_v1 i ON i.attempt_id=a.id
           LEFT JOIN automation_psyche_finite_v1 c ON c.operation=i.adoption_key
             AND c.pin=?1 AND c.kind='check'
           WHERE r.automation_id=?2 AND r.definition_digest=?3
             AND i.adoption_key<>?4 AND c.operation IS NULL)",
        params![terms.pin, terms.automation, terms.definition, current],
        |r| r.get(0),
    )?;
    ensure!(!missing, "missing earlier report reservation");
    let mut stmt = conn.prepare(
        "SELECT operation FROM automation_psyche_finite_v1 WHERE pin=?1 AND kind='check' LIMIT ?2",
    )?;
    let keys = stmt
        .query_map(params![terms.pin, terms.checks + 1], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        keys.len() <= terms.checks as usize,
        "overspent report agreement"
    );
    let mut revisions = std::collections::BTreeMap::new();
    let mut reserved = None;
    for key in keys {
        let original = stored_packet(conn, &key)?.context("missing report packet")?;
        let proof =
            checker::verified_report(conn, &key, &original)?.context("missing signed revision")?;
        let revision = proof["revision"]
            .as_u64()
            .context("missing report revision")?;
        let source = proof["sourceDigest"]
            .as_str()
            .context("missing source commitment")?;
        ensure!(
            proof["agreement"] == terms.pin
                && revisions
                    .insert(revision, source.to_owned())
                    .is_none_or(|prior| prior == source),
            "conflicting report history"
        );
        if key == current {
            ensure!(original == *packet, "different reserved packet");
            reserved = Some(revision);
        }
    }
    let latest = revisions.pop_last();
    match gate {
        Gate::Reservation => ensure!(reserved.is_none(), "check already reserved"),
        Gate::Entry => ensure!(
            reserved.is_some() && reserved == latest.as_ref().map(|(r, _)| *r),
            "superseded report"
        ),
    }
    Ok(latest)
}

fn active(terms: &finite::Terms) -> bool {
    (terms.start_ms..terms.expiry_ms).contains(&UtcTime::now().timestamp_millis())
}

/// This row is the existing single charge for this operation. The signed body
/// also binds the revision and source independently of the fixed expectation.
/// A later revision can have exactly the same outcome and still supersede it.
pub(super) fn charge_body(
    conn: &Connection,
    adapter: &TrustedAuthority<'_>,
    terms: &finite::Terms,
    packet: &Value,
    source: &Report,
) -> Result<String> {
    let source_digest = digest(&json!(source))?;
    if let Some((revision, prior)) = history(conn, terms, packet, Gate::Reservation)? {
        ensure!(
            source.revision > revision || (source.revision == revision && source_digest == prior),
            "report revision regressed or was reused"
        );
    }
    ensure!(active(terms), "report registration expired");
    let mut proof = json!({
        "profile":PROFILE, "agreement":terms.pin, "agreementRevision":terms.revision,
        "packetDigest":digest(packet)?, "sourceDigest":source_digest,
        "dependencies":source.dependencies, "revision":source.revision
    });
    adapter.seal(&mut proof, DOMAIN)?;
    Ok(serde_json::to_string(&proof)?)
}

/// Called only after checking the original grant, binding and invocation. Reopen
/// the immutable sample using the packet's exact observation, never live input.
pub(super) fn authenticate(
    conn: &Connection,
    packet: &Value,
    definition: &RoutineDefinition,
    request: &PsycheRequest,
    original: &AutomationExecutionBinding,
    keys: &TrustedKeys,
) -> Result<Value> {
    definition
        .validate_durable()
        .map_err(|_| anyhow!("invalid report definition"))?;
    let reference = definition
        .authority
        .as_ref()
        .and_then(|a| a.psyche_finite_outcome.as_deref())
        .context("missing registration")?;
    let key = packet["invocation"]["invocationKey"]
        .as_str()
        .context("missing key")?;
    let proof = finite::retained_report(conn, reference, key, packet)?;
    let auth: AuthorityAuthentication = serde_json::from_value(proof["authentication"].clone())?;
    ensure!(
        proof.as_object().is_some_and(|o| o.len() == 9)
            && proof["profile"] == PROFILE
            && proof["packetDigest"] == digest(packet)?
            && auth.key_id == original.authentication.key_id
            && auth.proof_ref == original.authentication.proof_ref,
        "wrong report binding"
    );
    validate_integrity(
        &proof,
        &serde_json::from_value(proof["integrity"].clone())?,
        &auth,
        DOMAIN,
    )?;
    authenticate_authority_object(
        keys,
        &auth,
        &original.producer,
        &original.decision_timestamp,
    )?;
    let source = Report::restore(request, &proof)?;
    let template = profile_request(definition, OUTCOME_PAIR_PROFILE)?;
    ensure!(
        proof["sourceDigest"] == digest(&json!(source))?
            && serde_json::to_value(source.request(template)?)? == packet["request"],
        "report sample differs"
    );
    Ok(proof)
}

pub(super) fn recheck(
    conn: &Connection,
    home: &Path,
    definition: &RoutineDefinition,
    packet: &Value,
    terms: &finite::Terms,
) -> Result<()> {
    let (_, latest) =
        history(conn, terms, packet, Gate::Entry)?.context("missing report evidence")?;
    let template = profile_request(definition, OUTCOME_PAIR_PROFILE)?;
    let (_, source) = read(home, definition, template, true)?;
    let source = source.context("missing current report")?;
    ensure!(
        latest == digest(&json!(source))? && active(terms),
        "report or agreement changed before entry"
    );
    Ok(())
}

pub(super) fn lookup(
    conn: &Connection,
    home: &Path,
    profile: &str,
    key: &str,
    fingerprint: &str,
) -> Result<Value> {
    let tx = conn.unchecked_transaction()?;
    let unavailable = || refused(ErrorCode::NotFound, "No matching signed report.");
    if profile != PROFILE {
        return Err(unavailable());
    }
    let packet = stored_packet(&tx, key)?.ok_or_else(unavailable)?;
    let proof = checker::verified_report(&tx, key, &packet)?
        .filter(|v| v["agreement"] == fingerprint)
        .ok_or_else(unavailable)?;
    let receipt = read_receipt(&tx, home, &packet, key)?;
    tx.commit()?;
    crate::store::durable_barrier(conn)?;
    Ok(json!({"packet":packet,"receipt":receipt,"reportEvidence":proof}))
}
