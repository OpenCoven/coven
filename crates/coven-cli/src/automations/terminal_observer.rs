//! The terminal observer (coven#857, slice 5).
//!
//! Decision 4 puts signed terminal observations in Coven's session executor,
//! which owns the session's process. When a session running an attempt under
//! Runtime Authority ends, the observer turns what the executor saw into
//! `coven.automations.runtime-terminal-evidence.v1`, signed with the daemon's
//! `terminal-observer` key, and stores it through the evidence inbox (#1193),
//! which verifies it against the attempt's pinned execution binding.
//!
//! It reports only what it observed, never what the binding granted.
//! - **Plain-text launch.** The executor sees how the process ended, but not
//!   which capabilities it exercised, what effects they had, what result it
//!   produced or whether that result was delivered. Each of those is
//!   `unknown`. Evidence with an unknown member classifies as
//!   `authenticated_unknown`, which the evidence consumer holds for recovery
//!   rather than settling.
//! - **Structured envelope.** When the binding pins a structured runtime
//!   envelope ([`super::runtime_envelope`]), the session's recorded stream is
//!   classified instead ([`super::stream_observation`]). A stream that
//!   accounts for everything yields complete evidence. Anything it cannot
//!   account for leaves coverage partial, and the run is held.
//! - **Scoped read service.** When the envelope runs the scoped read service,
//!   the stream is the harness's own account. Coverage is also complete only
//!   when the gate's commitments and the channel's close reconcile
//!   ([`super::scoped_read_settlement::reconcile`]) and the stream shows every
//!   operation the service ran. A committed result that was never written, a
//!   channel that never closed, or any mismatch leaves coverage partial.

use crate::timestamp::Rfc3339;
use anyhow::{Context, Result};
use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use rusqlite::Connection;
use serde_json::{json, Value};

use super::authority_keys::{
    self, AuthorityKeyRole, RoleSigningKey, PRODUCER_COMPONENT, PRODUCER_INSTANCE_ID,
};
use super::contract::authority::AutomationExecutionBinding;
use super::contract::canonical_json::{canonicalize, sha256_hex};
use super::contract::runtime_terminal_evidence::{
    RuntimeTerminalEvidence, RUNTIME_TERMINAL_EVIDENCE_AUTHENTICATION_DOMAIN,
    RUNTIME_TERMINAL_EVIDENCE_PROFILE,
};
use super::contract::types::TerminalOutcome;
use super::ed25519_trust::Ed25519TerminalEvidenceVerifier;
use super::runtime_envelope::{self, StreamFormat};
use super::runtime_terminal_evidence::{self, RuntimeTerminalEvidenceStoreOutcome};
use super::scoped_read_settlement;
use super::stream_observation::{classify_claude_stream, StreamObservation, StreamResult};

/// Why a plain-text launch leaves capabilities and side effects unknown.
const UNSTRUCTURED_OUTPUT: &str = "unstructured_runtime_output";
/// The executor does not see the run's result artifact.
const RESULT_NOT_OBSERVED: &str = "result_not_observed";
/// Delivery happens outside the session, after it ends.
const DELIVERY_NOT_OBSERVED: &str = "delivery_not_observed";

/// What recording a session's ending did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Recorded {
    /// The session runs no Runtime Authority attempt, so there is nothing to
    /// observe.
    NotAuthority,
    Stored,
    /// The same evidence was already stored.
    Replayed,
    /// Nothing was stored, so the evidence consumer holds the run for
    /// recovery. The reason also goes to the daemon recovery log.
    Failed(String),
}

/// Records the signed observation of `session_id` ending as `disposition`.
/// The caller passes the transaction that records the ending, so the evidence
/// commits with it, before the ending is published. Only the writer that
/// actually ended the session calls this.
///
/// It never fails that transaction. Its own writes sit in a savepoint, and any
/// error rolls them back and stores nothing.
///
/// The key directory is found next to the store, because the daemon's store
/// is `COVEN_HOME/coven.sqlite3` and the key records live in it. The key must
/// already exist: dispatch under Runtime Authority creates every role key
/// before it launches, so a missing key means nothing should be trusted.
pub(crate) fn record(
    conn: &Connection,
    session_id: &str,
    disposition: TerminalOutcome,
    now: DateTime<Utc>,
) -> Recorded {
    let binding = match runtime_terminal_evidence::session_binding(conn, session_id) {
        Ok(None) => return Recorded::NotAuthority,
        Ok(Some(binding)) => binding,
        Err(error) => {
            return failed(
                conn,
                session_id,
                &format!("its binding is unusable: {error}"),
            )
        }
    };
    if let Err(error) = conn.execute_batch("SAVEPOINT terminal_observer") {
        return failed(conn, session_id, &format!("no savepoint: {error}"));
    }
    let stored = (|| -> Result<RuntimeTerminalEvidenceStoreOutcome> {
        let home = authority_keys::store_home(conn).context("the store has no directory")?;
        let key =
            authority_keys::existing_signing_key(conn, &home, AuthorityKeyRole::TerminalObserver)?
                .context("there is no terminal-observer key")?;
        let stream = match runtime_envelope::by_descriptor_digest(
            binding.runtime.descriptor_digest.value.as_str(),
        ) {
            Some(envelope) => {
                let (output, altered) = session_output(conn, session_id)?;
                let mut stream = match envelope.stream {
                    StreamFormat::ClaudeStreamJson => {
                        classify_claude_stream(envelope, &output, altered)
                    }
                };
                if envelope.service.is_some() {
                    let attempt_id = binding.base.attempt_id.as_str();
                    if let Err(why) = scoped_reads_reconcile(conn, attempt_id, &stream) {
                        stream.complete = false;
                        unreconciled(conn, session_id, &why);
                    }
                }
                Some(stream)
            }
            None => None,
        };
        let observation = TerminalObservation {
            session_id,
            disposition,
            stream: stream.as_ref(),
        };
        let evidence = observe(&key, &binding, &observation, now)?;
        let trusted = authority_keys::trusted_keys(conn, AuthorityKeyRole::TerminalObserver)?;
        runtime_terminal_evidence::store_runtime_terminal_evidence_in(
            conn,
            &evidence,
            &Ed25519TerminalEvidenceVerifier(&trusted),
        )
        .map_err(|error| anyhow::anyhow!("the evidence inbox refused it: {error}"))
    })();
    match stored {
        Ok(outcome) => match conn.execute_batch("RELEASE terminal_observer") {
            Ok(()) => match outcome {
                RuntimeTerminalEvidenceStoreOutcome::Stored => Recorded::Stored,
                RuntimeTerminalEvidenceStoreOutcome::Replayed => Recorded::Replayed,
            },
            Err(error) => failed(conn, session_id, &format!("release failed: {error}")),
        },
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK TO terminal_observer; RELEASE terminal_observer");
            failed(conn, session_id, &format!("{error:#}"))
        }
    }
}

/// Whether the attempt's scoped read commitments and close reconcile with
/// each other and with `stream`, or why not.
fn scoped_reads_reconcile(
    conn: &Connection,
    attempt_id: &str,
    stream: &StreamObservation,
) -> std::result::Result<(), String> {
    let calls = scoped_read_settlement::StreamCalls {
        calls: stream.tool_calls,
        answered: stream.answered_calls,
    };
    match scoped_read_settlement::reconcile(conn, attempt_id, Some(calls)) {
        // The records agree. That the authority ended during the run is
        // settlement's to judge, not a gap in what the stream shows (#1608).
        Ok(Ok(_) | Err(scoped_read_settlement::Discrepancy::OperationWithheld)) => Ok(()),
        Ok(Err(discrepancy)) => Err(discrepancy.code().to_owned()),
        Err(error) => Err(format!("{error:#}")),
    }
}

fn unreconciled(conn: &Connection, session_id: &str, why: &str) {
    if let Some(home) = authority_keys::store_home(conn) {
        crate::daemon::append_daemon_recovery_log(
            &home,
            &format!(
                "scoped reads of session `{session_id}` do not reconcile ({why}), so its evidence is partial and its run is held"
            ),
        );
    }
}

fn failed(conn: &Connection, session_id: &str, reason: &str) -> Recorded {
    if let Some(home) = authority_keys::store_home(conn) {
        crate::daemon::append_daemon_recovery_log(
            &home,
            &format!(
                "terminal observer stored no evidence for session `{session_id}`, so its run is held: {reason}"
            ),
        );
    }
    Recorded::Failed(reason.to_owned())
}

/// The session's recorded output in order, and whether it differs from what
/// the harness emitted, because some was dropped under pressure or redacted.
pub(crate) fn session_output(conn: &Connection, session_id: &str) -> Result<(String, bool)> {
    let mut statement = conn
        .prepare(
            "SELECT kind, payload_json, redaction_status FROM events
             WHERE session_id = ?1 AND kind IN ('output', 'output_truncated')
             ORDER BY rowid",
        )
        .context("failed to prepare the session output read")?;
    let mut rows = statement
        .query([session_id])
        .context("failed to read the session output")?;
    let mut output = String::new();
    let mut altered = false;
    while let Some(row) = rows.next().context("failed to read session output")? {
        let kind: String = row.get(0)?;
        let status: String = row.get(2)?;
        if kind == "output_truncated" || status != "clean" {
            altered = true;
            continue;
        }
        let payload: Value =
            serde_json::from_str(&row.get::<_, String>(1)?).context("output payload is JSON")?;
        output.push_str(
            payload["data"]
                .as_str()
                .context("an output event carries its data")?,
        );
    }
    Ok((output, altered))
}

/// What the executor saw when the session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TerminalObservation<'a> {
    pub session_id: &'a str,
    pub disposition: TerminalOutcome,
    /// The classified stream, when the binding pins a structured envelope.
    pub stream: Option<&'a StreamObservation>,
}

/// The signed evidence for `observation` of the attempt `binding` pins,
/// produced at `now`.
pub(crate) fn observe(
    key: &RoleSigningKey,
    binding: &AutomationExecutionBinding,
    observation: &TerminalObservation<'_>,
    now: DateTime<Utc>,
) -> Result<RuntimeTerminalEvidence> {
    let now = now
        .duration_trunc(TimeDelta::milliseconds(1))
        .context("observation time cannot be represented")?;
    let unknown = |reason: &str| json!({ "state": "unknown", "reasonCode": reason });
    let (side_effects, capabilities, result, delivery) = match observation.stream {
        None => (
            unknown(UNSTRUCTURED_OUTPUT),
            unknown(UNSTRUCTURED_OUTPUT),
            unknown(RESULT_NOT_OBSERVED),
            unknown(DELIVERY_NOT_OBSERVED),
        ),
        Some(stream) => {
            let coverage = if stream.complete {
                "complete"
            } else {
                "partial"
            };
            let result = match &stream.result {
                StreamResult::Produced(text) => {
                    let canonical = canonicalize(&json!(text)).context("a result is I-JSON")?;
                    json!({ "state": "produced", "digest": digest_value(&sha256_hex(&canonical)) })
                }
                StreamResult::NotProduced => json!({ "state": "not_produced" }),
                StreamResult::Unobserved => unknown(RESULT_NOT_OBSERVED),
            };
            // An envelope's tools cannot deliver anything. When coverage is
            // partial, something the stream did not account for may have.
            let delivery = if stream.complete {
                json!({ "state": "not_attempted" })
            } else {
                unknown(DELIVERY_NOT_OBSERVED)
            };
            (
                json!({ "state": "observed", "maximumClass": stream.side_effects, "coverage": coverage }),
                json!({ "state": "observed", "values": stream.capabilities, "coverage": coverage }),
                result,
                delivery,
            )
        }
    };
    let mut evidence = json!({
        "profile": RUNTIME_TERMINAL_EVIDENCE_PROFILE,
        // One observation per attempt: the inbox keys evidence by attempt.
        "evidenceId": format!("evidence:{}", binding.base.attempt_id.as_str()),
        "sessionId": observation.session_id,
        "runId": binding.base.run_id,
        "attemptId": binding.base.attempt_id,
        "binding": {
            "bindingId": binding.binding_id,
            "bindingDigest": binding.integrity,
        },
        "runtime": {
            "runtimeId": binding.runtime.runtime_id,
            "descriptorDigest": binding.runtime.descriptor_digest,
        },
        "producedAt": now.millis_z(),
        "disposition": observation.disposition,
        "sideEffects": side_effects,
        "exercisedCapabilities": capabilities,
        "result": result,
        "delivery": delivery,
        "producer": {
            "component": PRODUCER_COMPONENT,
            "instanceId": PRODUCER_INSTANCE_ID,
            "implementationVersion": env!("CARGO_PKG_VERSION"),
        },
        "privacy": {
            "classification": "operational",
            "retention": { "classification": "standard" },
        },
    });
    let canonical = canonicalize(&evidence).context("terminal evidence is I-JSON")?;
    let mut preimage = RUNTIME_TERMINAL_EVIDENCE_AUTHENTICATION_DOMAIN.to_vec();
    preimage.push(0);
    preimage.extend_from_slice(&canonical);
    let signed_digest = sha256_hex(&preimage);
    let signature = key.sign_digest(&digest_bytes(&signed_digest)?);
    evidence["integrity"] = digest_value(&sha256_hex(&canonical));
    evidence["authentication"] = json!({
        "method": "ed25519",
        "keyId": key.record().key_id,
        "proofRef": key.record().proof_ref,
        "signedDigest": digest_value(&signed_digest),
        "signature": signature,
    });
    serde_json::from_value(evidence).context("terminal evidence fits its contract")
}

fn digest_value(hex: &str) -> Value {
    json!({ "algorithm": "sha256", "canonicalization": "jcs-rfc8785", "value": hex })
}

fn digest_bytes(hex: &str) -> Result<[u8; 32]> {
    let mut bytes = [0_u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = hex
            .get(index * 2..index * 2 + 2)
            .and_then(|pair| u8::from_str_radix(pair, 16).ok())
            .context("a SHA-256 digest is 64 hex characters")?;
    }
    Ok(bytes)
}

/// A store holding one running session that runs a Runtime Authority attempt
/// pinned to the contract's fixture binding, as the evidence inbox's own
/// tests seed it.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    use chrono::{DateTime, TimeZone, Utc};
    use rusqlite::Connection;
    use serde_json::json;

    use crate::automations::authority_keys::{self, AuthorityKeyRole};
    use crate::automations::contract::authority::test_support::fixture;

    pub(crate) const SESSION_ID: &str = "session-daily-notes-1";
    pub(crate) const RUN_ID: &str = "run.daily-notes-1";

    /// When the fixture's session ends.
    pub(crate) fn ended_at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 3, 12, 30, 0).unwrap()
    }

    /// Seeds the store under `home`. With `observer_key`, the daemon's
    /// terminal-observer key exists from before the run started.
    pub(crate) fn seed(home: &Path, observer_key: bool) -> Connection {
        seed_with_binding(home, observer_key, fixture("binding"))
    }

    /// [`seed`], with the attempt pinned to `binding`.
    pub(crate) fn seed_with_binding(
        home: &Path,
        observer_key: bool,
        binding: serde_json::Value,
    ) -> Connection {
        let path = home.join(crate::STORE_FILE_NAME);
        crate::store::initialize_store(&path).unwrap();
        let conn = crate::store::open_initialized_store(&path).unwrap();
        let extension = json!({
            "profile": "coven.automations.authority.v1",
            "kind": "AutomationAuthorityExtension",
            "executionBinding": binding,
            "receiptEvidence": null
        });
        conn.execute_batch(
            "INSERT INTO sessions (
                id, project_root, harness, title, status, created_at, updated_at
             ) VALUES (
                'session-daily-notes-1', '/work/project', 'runtime:coven-code',
                'Terminal observer fixture', 'running',
                '2026-09-03T12:00:00.000Z', '2026-09-03T12:00:00.000Z'
             );
             INSERT INTO automation_occurrences (
                id, automation_id, automation_revision, definition_digest,
                scheduled_for, kind, state, attempt, created_at, updated_at
             ) VALUES (
                'occurrence.daily-notes-20260903', 'daily-notes', 4,
                '1111111111111111111111111111111111111111111111111111111111111111',
                '2026-09-03T12:00:00.000Z', 'scheduled', 'running', 1,
                '2026-09-03T12:00:00.000Z', '2026-09-03T12:00:00.000Z'
             );
             INSERT INTO automation_runs (
                id, automation_id, automation_revision, definition_digest,
                occurrence_id, authority_profile, session_id, familiar_id,
                runtime, status, started_at
             ) VALUES (
                'run.daily-notes-1', 'daily-notes', 4,
                '1111111111111111111111111111111111111111111111111111111111111111',
                'occurrence.daily-notes-20260903', 'coven.automations.authority.v1',
                'session-daily-notes-1', 'charm', 'runtime:coven-code',
                'running', '2026-09-03T12:00:00.000Z'
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_attempts (
                id, run_id, occurrence_id, attempt_number, adoption_key,
                occurrence_fence_generation, dispatch_generation, state,
                retry_classification, authority_extension_json, not_before,
                session_id, opened_at
             ) VALUES (
                'attempt.daily-notes-1-1', 'run.daily-notes-1',
                'occurrence.daily-notes-20260903', 1, 'adopt:daily-notes-1-1',
                7, 1, 'observing', 'initial', ?1,
                '2026-09-03T12:00:00.000Z', 'session-daily-notes-1',
                '2026-09-03T12:00:00.000Z'
             )",
            [serde_json::to_string(&extension).unwrap()],
        )
        .unwrap();
        if observer_key {
            authority_keys::current_signing_key(
                &conn,
                home,
                AuthorityKeyRole::TerminalObserver,
                Utc.with_ymd_and_hms(2026, 9, 3, 11, 0, 0).unwrap(),
            )
            .unwrap();
        }
        conn
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::authority_keys::{self, AuthorityKeyRole};
    use crate::automations::contract::runtime_terminal_evidence::test_support::binding;
    use crate::automations::contract::runtime_terminal_evidence::{
        verify_runtime_terminal_evidence, RuntimeTerminalEvidenceClassification,
        RuntimeTerminalEvidenceErrorCode,
    };
    use crate::automations::ed25519_trust::Ed25519TerminalEvidenceVerifier;
    use chrono::TimeZone;
    use rusqlite::Connection;

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 4, hour, 0, 0).unwrap()
    }

    #[test]
    fn a_plain_text_session_is_signed_honest_unknown_for_every_ending() {
        let temp = tempfile::tempdir().unwrap();
        let conn = Connection::open(temp.path().join("store.sqlite")).unwrap();
        let key = authority_keys::current_signing_key(
            &conn,
            temp.path(),
            AuthorityKeyRole::TerminalObserver,
            at(9),
        )
        .unwrap();
        let trusted =
            authority_keys::trusted_keys(&conn, AuthorityKeyRole::TerminalObserver).unwrap();
        let binding = binding();
        for disposition in [
            TerminalOutcome::Succeeded,
            TerminalOutcome::Failed,
            TerminalOutcome::Cancelled,
            TerminalOutcome::TimedOut,
            TerminalOutcome::Ambiguous,
        ] {
            let observation = TerminalObservation {
                session_id: "session-daily-notes-1",
                disposition,
                stream: None,
            };
            let evidence = observe(&key, &binding, &observation, at(10)).unwrap();
            let value = serde_json::to_value(&evidence).unwrap();
            assert_eq!(value["disposition"], json!(disposition));
            for member in ["sideEffects", "exercisedCapabilities", "result", "delivery"] {
                assert_eq!(value[member]["state"], json!("unknown"), "{member}");
            }
            let verified = verify_runtime_terminal_evidence(
                evidence,
                &binding,
                &Ed25519TerminalEvidenceVerifier(&trusted),
            )
            .unwrap();
            assert_eq!(
                verified.classification,
                RuntimeTerminalEvidenceClassification::AuthenticatedUnknown
            );
        }
    }

    #[test]
    fn only_the_observer_key_inside_its_window_authenticates() {
        let temp = tempfile::tempdir().unwrap();
        let conn = Connection::open(temp.path().join("store.sqlite")).unwrap();
        let binding = binding();
        let observation = TerminalObservation {
            session_id: "session-daily-notes-1",
            disposition: TerminalOutcome::Succeeded,
            stream: None,
        };
        let refusal = |role: AuthorityKeyRole, produced: DateTime<Utc>| {
            let key = authority_keys::current_signing_key(&conn, temp.path(), role, at(9)).unwrap();
            let evidence = observe(&key, &binding, &observation, produced).unwrap();
            let trusted =
                authority_keys::trusted_keys(&conn, AuthorityKeyRole::TerminalObserver).unwrap();
            verify_runtime_terminal_evidence(
                evidence,
                &binding,
                &Ed25519TerminalEvidenceVerifier(&trusted),
            )
            .err()
            .map(|error| error.code())
        };
        assert_eq!(refusal(AuthorityKeyRole::TerminalObserver, at(10)), None);
        assert_eq!(
            refusal(AuthorityKeyRole::DispatchAuthority, at(10)),
            Some(RuntimeTerminalEvidenceErrorCode::AuthenticationUnverifiable)
        );
        assert_eq!(
            refusal(AuthorityKeyRole::TerminalObserver, at(8)),
            Some(RuntimeTerminalEvidenceErrorCode::AuthenticationStale)
        );
    }

    use crate::automations::runtime_terminal_evidence::{
        read_verified_runtime_terminal_evidence, RuntimeTerminalEvidenceLookup,
    };
    use test_support::{ended_at, seed, SESSION_ID};

    fn stored(conn: &Connection) -> Option<Value> {
        read_verified_runtime_terminal_evidence(
            conn,
            RuntimeTerminalEvidenceLookup::AttemptId("attempt.daily-notes-1-1"),
            &Ed25519TerminalEvidenceVerifier(
                &authority_keys::trusted_keys(conn, AuthorityKeyRole::TerminalObserver).unwrap(),
            ),
        )
        .unwrap()
        .map(|verified| {
            assert_eq!(
                verified.classification,
                RuntimeTerminalEvidenceClassification::AuthenticatedUnknown
            );
            serde_json::to_value(verified.evidence).unwrap()
        })
    }

    #[test]
    fn the_ending_writer_records_verified_evidence_once() {
        let temp = tempfile::tempdir().unwrap();
        let conn = seed(temp.path(), true);
        let transaction = conn.unchecked_transaction().unwrap();
        assert_eq!(
            record(
                &transaction,
                SESSION_ID,
                TerminalOutcome::Failed,
                ended_at()
            ),
            Recorded::Stored
        );
        // The same observation again is a replay, not a second record.
        assert_eq!(
            record(
                &transaction,
                SESSION_ID,
                TerminalOutcome::Failed,
                ended_at()
            ),
            Recorded::Replayed
        );
        transaction.commit().unwrap();
        let evidence = stored(&conn).unwrap();
        assert_eq!(evidence["disposition"], json!("failed"));
        assert_eq!(evidence["sessionId"], json!(SESSION_ID));
        assert!(evidence["authentication"]["keyId"]
            .as_str()
            .unwrap()
            .starts_with("coven-local:terminal-observer:"));
    }

    #[test]
    fn a_session_without_a_runtime_authority_attempt_is_not_observed() {
        let temp = tempfile::tempdir().unwrap();
        let conn = seed(temp.path(), true);
        conn.execute_batch(
            "INSERT INTO sessions (
                id, project_root, harness, title, status, created_at, updated_at
             ) VALUES (
                'session-plain', '/work/project', 'runtime:coven-code', 'Plain run',
                'running', '2026-09-03T12:00:00.000Z', '2026-09-03T12:00:00.000Z'
             );
             INSERT INTO automation_occurrences (
                id, automation_id, automation_revision, definition_digest,
                scheduled_for, kind, state, attempt, created_at, updated_at
             ) VALUES (
                'occurrence.plain', 'daily-notes', 4,
                '1111111111111111111111111111111111111111111111111111111111111111',
                '2026-09-03T13:00:00.000Z', 'scheduled', 'running', 1,
                '2026-09-03T12:00:00.000Z', '2026-09-03T12:00:00.000Z'
             );
             INSERT INTO automation_runs (
                id, automation_id, automation_revision, definition_digest,
                occurrence_id, session_id, familiar_id, runtime, status, started_at
             ) VALUES (
                'run.plain', 'daily-notes', 4,
                '1111111111111111111111111111111111111111111111111111111111111111',
                'occurrence.plain', 'session-plain', 'charm',
                'runtime:coven-code', 'running', '2026-09-03T12:00:00.000Z'
             );
             INSERT INTO automation_attempts (
                id, run_id, occurrence_id, attempt_number, adoption_key,
                occurrence_fence_generation, dispatch_generation, state,
                retry_classification, not_before, session_id, opened_at
             ) VALUES (
                'attempt.plain-1', 'run.plain', 'occurrence.plain', 1,
                'adopt:plain-1', 7, 1, 'observing', 'initial',
                '2026-09-03T12:00:00.000Z', 'session-plain', '2026-09-03T12:00:00.000Z'
             );",
        )
        .unwrap();
        assert_eq!(
            record(
                &conn,
                "session-plain",
                TerminalOutcome::Succeeded,
                ended_at()
            ),
            Recorded::NotAuthority
        );
        assert_eq!(
            record(
                &conn,
                "session-unknown",
                TerminalOutcome::Succeeded,
                ended_at()
            ),
            Recorded::NotAuthority
        );
    }

    #[test]
    fn a_failed_observation_stores_nothing_and_leaves_the_ending_intact() {
        let temp = tempfile::tempdir().unwrap();
        // No observer key: nothing can be signed.
        let conn = seed(temp.path(), false);
        let transaction = conn.unchecked_transaction().unwrap();
        crate::store::update_session_terminal_if_active(
            &transaction,
            SESSION_ID,
            "failed",
            Some(1),
            "2026-09-03T12:30:00.000Z",
        )
        .unwrap();
        let recorded = record(
            &transaction,
            SESSION_ID,
            TerminalOutcome::Failed,
            ended_at(),
        );
        assert!(
            matches!(&recorded, Recorded::Failed(reason) if reason.contains("terminal-observer key")),
            "{recorded:?}"
        );
        transaction.commit().unwrap();
        assert_eq!(stored(&conn), None);
        let status: String = conn
            .query_row(
                "SELECT status FROM sessions WHERE id = ?1",
                [SESSION_ID],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "failed");
        let log =
            std::fs::read_to_string(crate::daemon::daemon_recovery_log_path(temp.path())).unwrap();
        assert!(
            log.contains("stored no evidence for session `session-daily-notes-1`"),
            "{log}"
        );
    }

    #[test]
    fn a_confirmed_timeout_records_its_evidence_with_the_hold() {
        use crate::automations::runner::{
            settle_confirmed_stop, ConfirmedStop, ConfirmedStopSettlement,
        };
        let temp = tempfile::tempdir().unwrap();
        let conn = seed(temp.path(), true);
        assert_eq!(
            settle_confirmed_stop(
                &conn,
                test_support::RUN_ID,
                SESSION_ID,
                ConfirmedStop::TimedOut,
                ended_at()
            ),
            Ok(ConfirmedStopSettlement::RecoveryRequired)
        );
        assert_eq!(stored(&conn).unwrap()["disposition"], json!("timed_out"));
    }

    #[test]
    fn a_restart_recovered_ending_is_recorded_as_ambiguous() {
        use crate::automations::runner::{containment_receipt_path, recover_restart_containment};
        let temp = tempfile::tempdir().unwrap();
        let conn = seed(temp.path(), true);
        conn.execute(
            "UPDATE sessions SET status = 'orphaned' WHERE id = ?1",
            [SESSION_ID],
        )
        .unwrap();
        let receipt = containment_receipt_path(temp.path(), SESSION_ID);
        std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        std::fs::write(&receipt, crate::pty_runner::CONTAINMENT_QUIESCENT_RECEIPT).unwrap();
        assert_eq!(
            recover_restart_containment(temp.path(), &conn, ended_at(), None),
            Ok(1)
        );
        // How the process ended was not seen.
        assert_eq!(stored(&conn).unwrap()["disposition"], json!("ambiguous"));
    }

    /// A store whose attempt's binding pins the R0 claude envelope, with
    /// `output` recorded for its session in `chunks`.
    fn seed_stream(home: &std::path::Path, chunks: &[(&str, &str)]) -> Connection {
        use crate::automations::contract::authority::test_support::{fixture, resign_binding};
        let mut binding = fixture("binding");
        binding["runtime"]["descriptorDigest"]["value"] =
            json!(crate::automations::runtime_envelope::CLAUDE_R0_READ.descriptor_digest());
        resign_binding(&mut binding);
        let conn = test_support::seed_with_binding(home, true, binding);
        for (index, (data, status)) in chunks.iter().enumerate() {
            conn.execute(
                "INSERT INTO events (id, session_id, kind, payload_json, created_at, redaction_status)
                 VALUES (?1, ?2, 'output', ?3, '2026-09-03T12:10:00.000Z', ?4)",
                rusqlite::params![
                    format!("event-{index}"),
                    SESSION_ID,
                    json!({ "data": data }).to_string(),
                    status
                ],
            )
            .unwrap();
        }
        conn
    }

    fn classification(conn: &Connection) -> RuntimeTerminalEvidenceClassification {
        read_verified_runtime_terminal_evidence(
            conn,
            RuntimeTerminalEvidenceLookup::AttemptId("attempt.daily-notes-1-1"),
            &Ed25519TerminalEvidenceVerifier(
                &authority_keys::trusted_keys(conn, AuthorityKeyRole::TerminalObserver).unwrap(),
            ),
        )
        .unwrap()
        .unwrap()
        .classification
    }

    #[test]
    fn a_clean_structured_read_run_yields_receipt_eligible_evidence() {
        use crate::automations::stream_observation::test_support::{read_run, stream};
        let temp = tempfile::tempdir().unwrap();
        let output = stream(&read_run());
        // Chunks split lines; the observer reads them back in order.
        let (first, second) = output.split_at(output.len() / 2);
        let conn = seed_stream(temp.path(), &[(first, "clean"), (second, "clean")]);
        assert_eq!(
            record(&conn, SESSION_ID, TerminalOutcome::Succeeded, ended_at()),
            Recorded::Stored
        );
        assert_eq!(
            classification(&conn),
            RuntimeTerminalEvidenceClassification::ReceiptEligibleComplete
        );
        let evidence: Value = serde_json::from_str(
            &conn
                .query_row(
                    "SELECT canonical_json FROM automation_runtime_terminal_evidence",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            evidence["exercisedCapabilities"],
            json!({ "state": "observed", "values": ["analysis.read"], "coverage": "complete" })
        );
        assert_eq!(
            evidence["sideEffects"],
            json!({ "state": "observed", "maximumClass": "local_read", "coverage": "complete" })
        );
        assert_eq!(evidence["result"]["state"], json!("produced"));
        assert_eq!(evidence["delivery"], json!({ "state": "not_attempted" }));
    }

    #[test]
    fn a_structured_run_with_an_unknown_system_event_is_held() {
        use crate::automations::stream_observation::test_support::{read_run, stream};
        let temp = tempfile::tempdir().unwrap();
        let mut lines = read_run();
        lines.insert(
            2,
            json!({ "type": "system", "subtype": "unrecognized_activity" }).to_string(),
        );
        let output = stream(&lines);
        let conn = seed_stream(temp.path(), &[(output.as_str(), "clean")]);
        assert_eq!(
            record(&conn, SESSION_ID, TerminalOutcome::Succeeded, ended_at()),
            Recorded::Stored
        );
        assert!(matches!(
            classification(&conn),
            RuntimeTerminalEvidenceClassification::AuthenticatedPartialOrAmbiguous
                | RuntimeTerminalEvidenceClassification::AuthenticatedUnknown
        ));
    }

    #[test]
    fn a_structured_run_with_altered_output_is_held() {
        use crate::automations::stream_observation::test_support::{read_run, stream};
        for status in ["redacted", "clean"] {
            let temp = tempfile::tempdir().unwrap();
            let output = stream(&read_run());
            // Either a redacted chunk, or a stream cut short by the kill.
            let (data, status) = if status == "redacted" {
                (output.as_str(), "redacted")
            } else {
                (&output[..output.len() / 2], "clean")
            };
            let conn = seed_stream(temp.path(), &[(data, status)]);
            assert_eq!(
                record(&conn, SESSION_ID, TerminalOutcome::TimedOut, ended_at()),
                Recorded::Stored
            );
            let held = classification(&conn);
            assert!(
                matches!(
                    held,
                    RuntimeTerminalEvidenceClassification::AuthenticatedPartialOrAmbiguous
                        | RuntimeTerminalEvidenceClassification::AuthenticatedUnknown
                ),
                "{status}: {held:?}"
            );
        }
    }

    #[test]
    fn plain_text_that_looks_like_a_stream_is_not_classified() {
        use crate::automations::stream_observation::test_support::{read_run, stream};
        let temp = tempfile::tempdir().unwrap();
        // The fixture binding pins no envelope: its output is plain text,
        // whatever it looks like.
        let conn = test_support::seed(temp.path(), true);
        conn.execute(
            "INSERT INTO events (id, session_id, kind, payload_json, created_at, redaction_status)
             VALUES ('event-0', ?1, 'output', ?2, '2026-09-03T12:10:00.000Z', 'clean')",
            rusqlite::params![
                SESSION_ID,
                json!({ "data": stream(&read_run()) }).to_string()
            ],
        )
        .unwrap();
        record(&conn, SESSION_ID, TerminalOutcome::Succeeded, ended_at());
        assert_eq!(
            classification(&conn),
            RuntimeTerminalEvidenceClassification::AuthenticatedUnknown
        );
    }

    /// A store whose attempt's binding pins the scoped read envelope, with
    /// `lines` recorded as its session's output, and the gate's tables.
    #[cfg(unix)]
    fn seed_scoped(home: &std::path::Path, lines: &[String]) -> Connection {
        use crate::automations::contract::authority::test_support::{fixture, resign_binding};
        use crate::automations::stream_observation::test_support::stream;
        let mut binding = fixture("binding");
        binding["runtime"]["descriptorDigest"]["value"] =
            json!(crate::automations::runtime_envelope::CLAUDE_R0_SCOPED_READ.descriptor_digest());
        resign_binding(&mut binding);
        let conn = test_support::seed_with_binding(home, true, binding);
        conn.execute(
            "INSERT INTO events (id, session_id, kind, payload_json, created_at, redaction_status)
             VALUES ('event-0', ?1, 'output', ?2, '2026-09-03T12:10:00.000Z', 'clean')",
            rusqlite::params![SESSION_ID, json!({ "data": stream(lines) }).to_string()],
        )
        .unwrap();
        conn.execute_batch(crate::automations::store_gate::SCHEMA)
            .unwrap();
        conn.execute_batch(scoped_read_settlement::SCHEMA).unwrap();
        conn
    }

    /// Records that the attempt's channel served `served` reads, each
    /// committed, and closed.
    #[cfg(unix)]
    fn served_and_closed(conn: &Connection, served: u64) {
        use crate::automations::scoped_read::service::{Operation, Outcome};
        const DIGEST: &str = "abababababababababababababababababababababababababababababababab";
        let operations: Vec<Operation> = (1..=served)
            .map(|sequence| {
                conn.execute(
                    "INSERT INTO automation_scoped_read_commitments (
                        attempt_id, channel_id, sequence, tool, outcome, refusal,
                        result_digest, result_bytes, committed_at
                     ) VALUES ('attempt.daily-notes-1-1', 'channel', ?1, 'read_file',
                               'served', NULL, ?2, 42, '2026-09-03T12:05:00.000Z')",
                    rusqlite::params![sequence as i64, DIGEST],
                )
                .unwrap();
                Operation {
                    sequence,
                    tool: Some("read_file"),
                    outcome: Outcome::Served {
                        digest: DIGEST.to_owned(),
                    },
                    written: true,
                }
            })
            .collect();
        scoped_read_settlement::record(
            conn,
            "attempt.daily-notes-1-1",
            "channel",
            &operations,
            ended_at(),
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_scoped_read_run_whose_reads_reconcile_yields_receipt_eligible_evidence() {
        use crate::automations::stream_observation::test_support::scoped_read_run;
        let temp = tempfile::tempdir().unwrap();
        let conn = seed_scoped(temp.path(), &scoped_read_run());
        served_and_closed(&conn, 1);
        assert_eq!(
            record(&conn, SESSION_ID, TerminalOutcome::Succeeded, ended_at()),
            Recorded::Stored
        );
        assert_eq!(
            classification(&conn),
            RuntimeTerminalEvidenceClassification::ReceiptEligibleComplete
        );
    }

    /// The harness's stream alone never makes a scoped read run complete:
    /// what the gate committed and the channel did must agree with it.
    #[cfg(unix)]
    #[test]
    fn a_scoped_read_run_whose_reads_do_not_reconcile_is_held() {
        use crate::automations::stream_observation::test_support::scoped_read_run;
        type Setup = fn(&Connection);
        let cases: [(&str, Setup); 3] = [
            // The daemon died before the channel closed, or a stream claims
            // a run no daemon served.
            ("no close", |_| {}),
            // The service ran a read the stream does not show.
            ("an operation not in the stream", |conn| {
                served_and_closed(conn, 2)
            }),
            // A commitment no operation accounts for.
            ("an unaccounted commitment", |conn| {
                served_and_closed(conn, 1);
                conn.execute(
                    "INSERT INTO automation_scoped_read_commitments (
                        attempt_id, channel_id, sequence, tool, outcome, refusal,
                        result_digest, result_bytes, committed_at
                     ) VALUES ('attempt.daily-notes-1-1', 'channel', 2, 'read_file',
                               'withheld', 'attempt_closed', NULL, NULL,
                               '2026-09-03T12:06:00.000Z')",
                    [],
                )
                .unwrap();
            }),
        ];
        for (what, setup) in cases {
            let temp = tempfile::tempdir().unwrap();
            let conn = seed_scoped(temp.path(), &scoped_read_run());
            setup(&conn);
            assert_eq!(
                record(&conn, SESSION_ID, TerminalOutcome::Succeeded, ended_at()),
                Recorded::Stored,
                "{what}"
            );
            // Partial coverage also leaves delivery unobserved, so the
            // evidence is never receipt eligible.
            let held = classification(&conn);
            assert!(
                matches!(
                    held,
                    RuntimeTerminalEvidenceClassification::AuthenticatedPartialOrAmbiguous
                        | RuntimeTerminalEvidenceClassification::AuthenticatedUnknown
                ),
                "{what}: {held:?}"
            );
            let log = std::fs::read_to_string(crate::daemon::daemon_recovery_log_path(temp.path()))
                .unwrap_or_default();
            assert!(log.contains("do not reconcile"), "{what}: {log}");
        }
    }
}
