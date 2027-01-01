//! The owner's close for a held veto window whose outcome cannot be determined
//! (coven-threads#144 option B, coven#1949).
//!
//! It appends `proposal_outcome_unresolved` with reason `recovery_unresolved`:
//! "closed, outcome unknown, the target may have been written". It is neither
//! an approval nor a rejection, and it never touches the target or the apply
//! intent.
//!
//! This module is the only writer of that event, and only the owner-gated
//! local IPC route reaches it: the scheduler, recovery and the reconciler never
//! call it. The compiler enforces this: `close` needs an `AuthenticatedOwner`,
//! which only a `daemon::OwnerIpcConnection` can produce, and only the daemon's
//! owner-socket dispatch can make one of those. A source guard backs it up
//! (`only_the_owner_ipc_route_reaches_the_outcome_unknown_close`).
//! Threads cannot tell the owner from a daemon that fills the owner fields in,
//! so "never automatic" is Coven's guarantee (coven-threads design record
//! §3.3).
//!
//! The close is offered only for a window Coven holds: its deadline has
//! passed, it has no terminal and no applied-write evidence, no decision is in
//! flight, no pending proposal or claim remains for the ordinary path, and
//! either
//! - an apply intent row or a retained applying sidecar shows a write may have
//!   started (option A holds these forever), or
//! - its submission receipt is at or before the store's durability marker and
//!   nothing at all remains of it on disk (option A only settles post-marker
//!   orphans; quarantined windows are left to option A and the owner restore
//!   path).
use super::*;
use coven_threads_core::{
    check_owner_attested_close, AttestationMethod, AuditEventType, CommittedAuditRow,
    OwnerAttestation, ProposalWindowAuditDetail, UnresolvedEligibility, WardAuditRecord,
    WindowCloseReason, WriterId,
};
use rusqlite::OptionalExtension;

const MAX_RATIONALE_BYTES: usize = 4096;
const EVIDENCE_DOMAIN: &str = "coven:owner-close-outcome-unknown:v1";

/// The owner, authenticated by the daemon having accepted the request on its
/// owner-gated local IPC socket. It cannot be made from a `RequestAuthority`,
/// which is a `Copy` value any code can write (coven#1951 review I1).
pub(super) struct AuthenticatedOwner(WriterId);

impl AuthenticatedOwner {
    pub(super) fn from_owner_ipc(_accepted: &crate::daemon::OwnerIpcConnection) -> Self {
        Self(WriterId::new(OWNER_LOCAL_DECISION_ACTOR))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CloseOutcomeUnknownRequest {
    rationale: String,
}

fn blocked(status: u16, why: &str) -> Result<ApiResponse> {
    json_response(status, &json!({ "blocked": true, "why": why }))
}

/// Matches Threads' blank rule: ASCII whitespace only.
fn is_blank(text: &str) -> bool {
    text.bytes()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\x0c' | b'\r'))
}

/// `POST /threads/proposals/{id}/close-outcome-unknown`, owner IPC only.
pub(super) fn close(
    coven_home: &Path,
    proposal_id: &str,
    body: Option<&str>,
    owner: AuthenticatedOwner,
) -> Result<ApiResponse> {
    let Ok(proposal) = Uuid::parse_str(proposal_id) else {
        return api_error(
            400,
            "invalid_request",
            "Proposal id must be a UUID.",
            Some(json!({ "id": proposal_id })),
        );
    };
    let proposal_id = proposal.to_string();
    let Some(Ok(request)) = body.map(serde_json::from_str::<CloseOutcomeUnknownRequest>) else {
        return blocked(400, "invalid-close-outcome-unknown-request");
    };
    if request.rationale.len() > MAX_RATIONALE_BYTES || is_blank(&request.rationale) {
        return blocked(400, "close-outcome-unknown-rationale-required");
    }
    let evidence_sha256 = crate::threads_gate::sha256_hex(&serde_json::to_vec(&(
        EVIDENCE_DOMAIN,
        &proposal_id,
        owner.0.as_str(),
        &request.rationale,
    ))?);
    let _guard = ward_write_audit_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
    let conn = store::open_store(&store_path(coven_home))?;
    store::durable_transaction(&conn, || {
        decide(
            coven_home,
            &conn,
            &proposal_id,
            &request.rationale,
            &evidence_sha256,
            &owner,
        )
    })
}

/// One committed row of this proposal: raw columns for the insert binding
/// (the store compares text), plus the decoded record for the Threads check.
struct StoredRow {
    id: i64,
    familiar: String,
    files_touched: String,
    channel: Option<String>,
    approver: Option<String>,
    detail: Option<String>,
    /// The stored text, which the store's owner trigger compares as text.
    submitted_at: String,
    record: WardAuditRecord,
}

fn committed_rows(
    conn: &rusqlite::Connection,
    proposal_id: &str,
) -> Result<Option<Vec<StoredRow>>> {
    let mut statement = conn.prepare(
        "SELECT id, event_type, proposal_id, familiar_id, ward_version, ward_hash,
                CAST(tier AS TEXT), decision, approver, diff_hash, detail,
                files_touched, channel, thread_id, submitted_at, decided_at
         FROM main.ward_audit WHERE lower(proposal_id) = lower(?1) ORDER BY id",
    )?;
    let mut rows = statement.query([proposal_id])?;
    let mut stored = Vec::new();
    while let Some(row) = rows.next()? {
        let Ok(record) = crate::ward_audit_census::decode_record(row) else {
            return Ok(None);
        };
        stored.push(StoredRow {
            id: row.get(0)?,
            familiar: row.get(3)?,
            files_touched: row.get(11)?,
            channel: row.get(12)?,
            approver: row.get(8)?,
            detail: row.get(10)?,
            submitted_at: row.get(14)?,
            record,
        });
    }
    Ok(Some(stored))
}

/// The store's durability marker, set when the store is created. `None` when
/// it is absent or not a canonical non-negative integer: the close then
/// refuses rather than attest without it.
fn store_marker_audit_id(conn: &rusqlite::Connection) -> Result<Option<i64>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM store_meta WHERE key = 'threads_window_durability_v1'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.and_then(|value| {
        value
            .parse::<i64>()
            .ok()
            .filter(|marker| *marker >= 0 && marker.to_string() == value)
    }))
}

/// A quarantined claim that still carries its applying state: the daemon was
/// interrupted after it began writing. Read under the Ward write lock.
fn applying_sidecar_retained(coven_home: &Path, proposal: Uuid) -> Result<bool> {
    let quarantine = coven_home.join("pending").join("quarantine");
    let entries = match fs::read_dir(&quarantine) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some((id, suffix)) = crate::ward_audit_census::artifact_id(&name) else {
            continue;
        };
        if id != proposal
            || !suffix.starts_with(".approve.deciding.")
            || !entry.file_type()?.is_file()
            || entry.metadata()?.len() > crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES
        {
            continue;
        }
        let Ok(document) = serde_json::from_slice::<Value>(&fs::read(entry.path())?) else {
            continue;
        };
        if document.get("decisionState").is_some_and(Value::is_object) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn decide(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    proposal_id: &str,
    rationale: &str,
    evidence_sha256: &str,
    owner: &AuthenticatedOwner,
) -> Result<ApiResponse> {
    let outcome_unknown = AuditEventType::ProposalOutcomeUnresolved;
    let Some(rows) = committed_rows(conn, proposal_id)? else {
        return blocked(409, "close-outcome-unknown-history-invalid");
    };
    // A repeated or concurrent owner command finds the committed close.
    if let Some(existing) = rows
        .iter()
        .find(|row| row.record.event_type == outcome_unknown)
    {
        let same_request = existing.approver.as_deref() == Some(owner.0.as_str())
            && existing
                .detail
                .as_deref()
                .and_then(|detail| {
                    serde_json::from_str::<coven_threads_core::OwnerAttestedCloseAuditDetail>(
                        detail,
                    )
                    .ok()
                })
                .is_some_and(|detail| {
                    detail.rationale == rationale
                        && detail.attestation.evidence_sha256 == evidence_sha256
                });
        if !same_request {
            return blocked(409, "proposal-already-decided");
        }
        return closed_response(proposal_id, existing.id, true);
    }
    if rows.iter().any(|row| {
        matches!(
            row.record.event_type,
            AuditEventType::ProposalApproved
                | AuditEventType::ProposalRejected
                | AuditEventType::ProposalVetoed
        )
    }) {
        return blocked(409, "proposal-already-decided");
    }
    if rows
        .iter()
        .any(|row| row.record.event_type == AuditEventType::ApplyAudit)
    {
        return blocked(409, "close-outcome-unknown-write-recorded");
    }
    let openings: Vec<&StoredRow> = rows
        .iter()
        .filter(|row| row.record.event_type == AuditEventType::ProposalWindowOpened)
        .collect();
    let submissions: Vec<&StoredRow> = rows
        .iter()
        .filter(|row| row.record.event_type == AuditEventType::ProposalSubmitted)
        .collect();
    let ([opening], [submission]) = (openings.as_slice(), submissions.as_slice()) else {
        return blocked(409, "close-outcome-unknown-window-not-held");
    };
    let Some(Ok(window)) = opening
        .detail
        .as_deref()
        .map(serde_json::from_str::<ProposalWindowAuditDetail>)
    else {
        return blocked(409, "close-outcome-unknown-history-invalid");
    };
    let now = crate::threads_clock::now(coven_home)?;
    if now < window.deadline {
        return blocked(409, "proposal-veto-window-open");
    }
    // A persisted audit reservation is not liveness: a crash leaves it behind.
    // Any decision, in this process or another (`coven ward approve` decides
    // in its own), needs the pending file or a live claim. Every rename
    // between pending, claim and quarantine takes the proposal store lock, so
    // the observation below, taken under that lock, cannot miss a proposal
    // mid-rename, and with neither present no decision can begin. A leftover
    // reservation is released with the close, as the ordinary terminals
    // release theirs.
    let proposal = Uuid::parse_str(proposal_id)?;
    let (artifacts, sidecar) = crate::proposal_store::with_store_lock(coven_home, || {
        Ok((
            crate::ward_audit_census::observe_window_artifacts(coven_home, &conn, proposal)?,
            applying_sidecar_retained(coven_home, proposal)?,
        ))
    })?;
    let Some(artifacts) = artifacts else {
        return blocked(409, "close-outcome-unknown-artifacts-ambiguous");
    };
    // A pending proposal or a live claim is still the ordinary path's.
    if artifacts.pending + artifacts.claims > 0 {
        return blocked(409, "close-outcome-unknown-window-not-held");
    }
    if artifacts.untrusted > 0 {
        return blocked(409, "close-outcome-unknown-artifacts-ambiguous");
    }
    let intent_present = rows
        .iter()
        .any(|row| row.record.decision == "proposal-apply-intent");
    // The store binds staged_at to the receipt's stored text, and the opening
    // to the receipt's. Threads compares parsed times, so a receipt stored in
    // another RFC 3339 spelling is refused here rather than failing the insert.
    let staged_text = submission
        .record
        .submitted_at
        .format(&time::format_description::well_known::Rfc3339)?;
    if submission.submitted_at != staged_text || opening.submitted_at != submission.submitted_at {
        return blocked(409, "close-outcome-unknown-history-invalid");
    }
    let Some(marker) = store_marker_audit_id(conn)? else {
        return blocked(409, "close-outcome-unknown-marker-invalid");
    };
    let replay_copy: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM coven_window_replay WHERE lower(proposal_id) = lower(?1))",
        [proposal_id],
        |row| row.get(0),
    )?;
    let eligibility = if intent_present || sidecar {
        UnresolvedEligibility::InterruptedApply
    } else if submission.id <= marker && artifacts.quarantine == 0 && !replay_copy {
        UnresolvedEligibility::PreMarkerHistory
    } else {
        // Post-marker windows without an intent are option A's to settle, and
        // quarantined or restorable ones belong to recovery or owner restore.
        return blocked(409, "close-outcome-unknown-not-eligible");
    };
    let attestation = OwnerAttestation::new(
        coven_threads_core::ProposalId(proposal),
        owner.0.clone(),
        AttestationMethod::OwnerCommand,
        evidence_sha256.to_owned(),
        window.evidence_replay_hash_hex.clone(),
        eligibility,
        intent_present,
        sidecar,
        submission.record.submitted_at,
        Some(marker),
    );
    let record = match WardAuditRecord::for_owner_attested_close(
        opening.record.familiar_id,
        &opening.record.ward_hash,
        opening.record.files_touched.clone(),
        opening.record.channel,
        attestation,
        rationale.to_owned(),
        now,
        now,
    ) {
        Ok(record) => record,
        Err(_) => return blocked(409, "close-outcome-unknown-attestation-invalid"),
    };
    let history: Vec<CommittedAuditRow> = rows
        .iter()
        .map(|row| CommittedAuditRow::new(row.id, row.record.clone()))
        .collect();
    if let Err(refusal) = check_owner_attested_close(&record, &history, &owner.0) {
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "close-outcome-unknown-attestation-refused",
                "rule": refusal.rule(),
            }),
        );
    }
    let decided_at = now.format(&time::format_description::well_known::Rfc3339)?;
    conn.execute(
        "INSERT INTO ward_audit (
            event_type, proposal_id, familiar_id, ward_version, ward_hash,
            tier, decision, approver, diff_hash, detail, files_touched,
            channel, thread_id, submitted_at, decided_at
        ) VALUES (?1, ?2, ?3, NULL, ?4, NULL, ?5, ?6, NULL, ?7, ?8, ?9, NULL, ?10, ?10)",
        rusqlite::params![
            record.event_type.tag(),
            proposal_id,
            opening.familiar,
            record.ward_hash,
            record.decision,
            owner.0.as_str(),
            record.detail,
            opening.files_touched,
            opening.channel,
            decided_at,
        ],
    )
    .context("appending the owner's outcome-unknown close to ward_audit")?;
    let audit_id = conn.last_insert_rowid();
    conn.execute(
        "DELETE FROM coven_window_replay WHERE lower(proposal_id) = lower(?1)",
        [proposal_id],
    )?;
    super::release_terminal_proposal_reservations(conn, proposal)?;
    closed_response(proposal_id, audit_id, false)
}

fn closed_response(proposal_id: &str, audit_id: i64, idempotent: bool) -> Result<ApiResponse> {
    json_response(
        200,
        &json!({
            "ok": true,
            "proposalId": proposal_id,
            "decision": WindowCloseReason::RecoveryUnresolved.tag(),
            "eventType": AuditEventType::ProposalOutcomeUnresolved.tag(),
            "outcome": "unknown_may_have_been_written",
            "auditId": audit_id,
            "idempotent": idempotent,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_socket_proof_authenticates_the_owner() {
        let owner =
            AuthenticatedOwner::from_owner_ipc(&crate::daemon::OwnerIpcConnection::for_tests());
        assert_eq!(owner.0.as_str(), OWNER_LOCAL_DECISION_ACTOR);
    }

    /// Fails if anything but the owner-gated IPC route reaches this module:
    /// the scheduler, recovery, the reconciler or a new caller (#1951 review
    /// I1). Any way to call this module names it, as a path, a `use … as`
    /// alias or a glob-reached call, so every mention outside the route arm
    /// fails. An in-process request to the route is the other way in, so the
    /// route literal is held to the same rule.
    #[test]
    fn only_the_owner_ipc_route_reaches_the_outcome_unknown_close() -> Result<()> {
        fn visit(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    visit(&path, files)?;
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    files.push(path);
                }
            }
            Ok(())
        }
        fn is_ident(byte: u8) -> bool {
            byte.is_ascii_alphanumeric() || byte == b'_'
        }
        /// `word` as a whole identifier, not as part of a longer one.
        fn names(line: &str, word: &str, continues: fn(u8) -> bool) -> bool {
            line.match_indices(word).any(|(at, _)| {
                let before = line.as_bytes()[..at].last().copied();
                let after = line.as_bytes().get(at + word.len()).copied();
                !before.is_some_and(is_ident) && !after.is_some_and(continues)
            })
        }
        fn names_module(line: &str) -> bool {
            names(line, "owner_outcome_unknown", is_ident)
        }
        /// The route segment, not a `close-outcome-unknown-<why>` refusal tag.
        fn names_route(line: &str) -> bool {
            names(line, "close-outcome-unknown", |byte| {
                is_ident(byte) || byte == b'-'
            })
        }

        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let this = src.join("api").join("owner_outcome_unknown.rs");
        let api = src.join("api.rs");
        let api_text = fs::read_to_string(&api)?;
        let api_lines: Vec<&str> = api_text.lines().collect();
        // The route arm: from its `("POST", path)` pattern to the next arm.
        let guards: Vec<usize> = api_lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains("path.ends_with(\"/close-outcome-unknown\")"))
            .map(|(index, _)| index)
            .collect();
        let [guard] = guards.as_slice() else {
            panic!("expected exactly one owner close route arm, found {guards:?}");
        };
        let arm_start = (0..*guard)
            .rev()
            .find(|index| {
                api_lines[*index]
                    .trim_start()
                    .starts_with("(\"POST\", path)")
            })
            .context("the owner close route pattern")?;
        anyhow::ensure!(
            guard - arm_start <= 3,
            "the route guard is detached from its arm"
        );
        let arm_end = (guard + 1..api_lines.len())
            .find(|index| api_lines[*index].trim_start().starts_with("(\""))
            .context("the arm after the owner close route")?;
        let arm = arm_start..arm_end;
        // The route tests may build the route; they live in one test module.
        let tests_start = api_lines
            .iter()
            .position(|line| line.starts_with("mod owner_close_outcome_unknown_route_tests"))
            .context("the owner close route tests")?;
        let tests_end = (tests_start..api_lines.len())
            .find(|index| api_lines[*index] == "}")
            .context("the end of the owner close route tests")?;
        let route_tests = tests_start..tests_end;

        let mut files = Vec::new();
        visit(&src, &mut files)?;
        let mut outside = Vec::new();
        let mut builders = Vec::new();
        let mut in_arm = 0;
        for file in files.iter().filter(|file| **file != this) {
            let text = fs::read_to_string(file)?;
            for (index, line) in text.lines().enumerate() {
                if line.contains("for_owner_attested_close") {
                    builders.push((file.clone(), index + 1, line.trim().to_owned()));
                }
                let module = names_module(line);
                let route = names_route(line);
                if !module && !route {
                    continue;
                }
                let is_api = *file == api;
                if is_api && arm.contains(&index) {
                    in_arm += usize::from(module);
                    continue;
                }
                if is_api && line == "mod owner_outcome_unknown;" {
                    continue;
                }
                if is_api && route && !module && route_tests.contains(&index) {
                    continue;
                }
                outside.push((file.clone(), index + 1, line.trim().to_owned()));
            }
        }
        assert!(
            builders.is_empty(),
            "only this module may build an owner-attested close: {builders:?}"
        );
        assert!(
            outside.is_empty(),
            "the owner close is reached outside its owner-only route: {outside:?}"
        );
        assert!(
            in_arm > 0,
            "the owner close route no longer reaches this module"
        );

        // The proof's private field is named only where the type is declared
        // and at its two constructions: the owner-socket dispatch and the
        // test-only stand-in. The compiler keeps every other module out; this
        // keeps a third construction out of `daemon.rs` too.
        let daemon = src.join("daemon.rs");
        let mut fields = Vec::new();
        let mut accepts = Vec::new();
        for file in files.iter().filter(|file| **file != this) {
            let text = fs::read_to_string(file)?;
            for (index, line) in text.lines().enumerate() {
                if line.contains("_accepted_on_owner_socket") {
                    fields.push((file.clone(), index + 1));
                }
                if line.contains("OwnerIpcConnection::accepted(") {
                    accepts.push((file.clone(), index + 1));
                }
            }
        }
        assert!(
            fields.len() == 3 && fields.iter().all(|(file, _)| *file == daemon),
            "the owner IPC proof is made outside its declaration and two sites: {fields:?}"
        );
        assert!(
            accepts.len() == 3 && accepts.iter().all(|(file, _)| *file == daemon),
            "the owner IPC proof is accepted outside the socket dispatch and its test: {accepts:?}"
        );

        // Inside `daemon` the compiler does not help: any function there can
        // call the private constructor, and unsafe code anywhere can conjure a
        // zero-sized proof. So the spelling of every code line under `src/`
        // that names the proof type, the field that carries it or the daemon
        // entry point is pinned, as a whole identifier, to the lines below. An
        // alias, a second construction or a second caller spelled with one of
        // those names is a new line and fails here (delta review of #1949).
        //
        // This is a tripwire for ordinary edits, not a proof. It does not see
        // code outside `src/` pulled in by `#[path]` or `include!`, code
        // hidden behind a line that starts with `//`, this file, or a new
        // caller of the dispatch function that passes the owner guard itself.
        const PROOF_WORDS: [&str; 3] = ["OwnerIpcConnection", "handle_daemon_request", "owner_ipc"];
        let expected_daemon = [
            "pub(crate) struct OwnerIpcConnection {",
            "impl OwnerIpcConnection {",
            "let owner_ipc = OwnerIpcConnection::accepted(guard);",
            "crate::api::handle_daemon_request(",
            "owner_ipc.as_ref(),",
            "assert!(OwnerIpcConnection::accepted(HostGuard::Disabled).is_some());",
            "assert!(OwnerIpcConnection::accepted(HostGuard::Loopback { allowed_hosts: &[] }).is_none());",
        ];
        let expected_api = [
            "owner_ipc: None,",
            "owner_ipc: None,",
            "pub(crate) fn handle_daemon_request(",
            "owner_ipc: Option<&crate::daemon::OwnerIpcConnection>,",
            "owner_ipc,",
            "owner_ipc: Option<&'a crate::daemon::OwnerIpcConnection>,",
            "owner_ipc,",
            "let Some(owner) = owner_ipc else {",
            "match owner_ipc.map(owner_outcome_unknown::AuthenticatedOwner::from_owner_ipc) {",
            "let connection = crate::daemon::OwnerIpcConnection::for_tests();",
            "let owner_ipc = (authority == RequestAuthority::OwnerLocalIpc).then_some(&connection);",
            "let response = handle_daemon_request(",
            "owner_ipc,",
        ];
        let relative = |file: &Path| {
            file.strip_prefix(&src)
                .unwrap_or(file)
                .to_string_lossy()
                .replace('\\', "/")
        };
        // Lines not yet matched to a source line, per file.
        let mut missing: Vec<(String, String)> = expected_daemon
            .iter()
            .map(|line| ("daemon.rs".to_owned(), (*line).to_owned()))
            .chain(
                expected_api
                    .iter()
                    .map(|line| ("api.rs".to_owned(), (*line).to_owned())),
            )
            .chain([(
                "api/window_recovery/owner_restore.rs".to_owned(),
                "_owner: &crate::daemon::OwnerIpcConnection,".to_owned(),
            )])
            .collect();
        let mut unexpected = Vec::new();
        for file in files.iter().filter(|file| **file != this) {
            let text = fs::read_to_string(file)?;
            for (index, line) in text.lines().map(str::trim).enumerate() {
                if line.starts_with("//") {
                    continue;
                }
                if !PROOF_WORDS.iter().any(|word| names(line, word, is_ident)) {
                    continue;
                }
                let entry = (relative(file), line.to_owned());
                match missing.iter().position(|expected| *expected == entry) {
                    Some(found) => {
                        missing.swap_remove(found);
                    }
                    None => unexpected.push(format!("{}:{}: {line}", entry.0, index + 1)),
                }
            }
        }
        assert!(
            unexpected.is_empty() && missing.is_empty(),
            "the owner IPC proof, its carrier or the daemon entry point is named on a line this \
             test does not know.\n  unexpected:\n    {}\n  no longer present:\n    {}\n\
             If the new use is legitimate, add its line to `expected_daemon` or `expected_api` in \
             the same change, so it is reviewed. Do not respell the code to avoid this test.",
            unexpected.join("\n    "),
            missing
                .iter()
                .map(|(file, line)| format!("{file}: {line}"))
                .collect::<Vec<_>>()
                .join("\n    "),
        );

        // The one construction outside tests sits in the socket dispatch.
        let daemon_text = fs::read_to_string(&daemon)?;
        let daemon_lines: Vec<&str> = daemon_text.lines().map(str::trim).collect();
        let construction = daemon_lines
            .iter()
            .position(|line| *line == "let owner_ipc = OwnerIpcConnection::accepted(guard);")
            .context("the owner IPC proof's construction")?;
        let enclosing = daemon_lines[..construction]
            .iter()
            .rev()
            .find(|line| line.starts_with("fn ") || line.contains(" fn "))
            .copied()
            .unwrap_or_default();
        assert!(
            enclosing.starts_with("fn handle_http_stream_with_lifecycle<"),
            "the owner IPC proof is constructed outside the socket dispatch, in: {enclosing}"
        );

        // The stand-in must stay out of non-test builds.
        let stand_ins: Vec<usize> = daemon_lines
            .iter()
            .enumerate()
            .filter(|(_, line)| names(line, "for_tests", is_ident))
            .map(|(index, _)| index)
            .collect();
        assert!(
            stand_ins.len() == 1
                && daemon_lines[stand_ins[0]] == "pub(crate) fn for_tests() -> Self {"
                && daemon_lines[stand_ins[0] - 1] == "#[cfg(test)]",
            "the line directly above the owner IPC proof's `for_tests` must be `#[cfg(test)]`; \
             found {:?}",
            stand_ins
                .iter()
                .map(|index| daemon_lines[index.saturating_sub(1)])
                .collect::<Vec<_>>()
        );
        Ok(())
    }
}
