//! Routine run dispatch (coven#816).
//!
//! A run is a claimed occurrence dispatched through the shared session-launch
//! seam. The occurrence, run, and session correlation is persisted before
//! runtime ownership begins; terminal settlement happens only after the
//! session ledger contains completion evidence.

use crate::timestamp::Rfc3339;
use crate::timestamp::UtcTime;
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use uuid::Uuid;

use super::authority_projection::AutomationAuthorityConsumerProjection;
use super::contract::authority::{
    validate_authority_profile, AuthorityConsumerClass, AuthorityEvidenceVerifier,
    AuthorityProfileDisposition, AuthorityProfileError, AuthorityProfileErrorCode,
    AuthorityValidationPhase, AutomationAuthorityExtension, AutomationExecutionBinding,
    AUTHORITY_PROFILE, RUNTIME_AUTHORITY_CAPABILITY,
};
use super::contract::events::stream_head;
use super::contract::runtime_terminal_evidence::{
    RuntimeTerminalEvidence, RuntimeTerminalEvidenceClassification,
    RuntimeTerminalEvidenceErrorCode, RuntimeTerminalEvidenceVerifier,
    VerifiedRuntimeTerminalEvidence,
};
use super::contract::types::TerminalOutcome;
use super::contract::types::{AutomationReceipt, BackoffPolicy, ExtensionBag, RetryableClass};
use super::definition::{RoutineDefinition, RoutineRetryPolicy};
use super::occurrences::{
    insert_claimed_occurrence, mark_occurrence_running, recover_expired_leases,
    recover_expired_leases_with_scheduler_fence, settle_occurrence,
};
use super::receipts::{
    build_launched_receipt, build_no_launch_receipt, build_receipt_recorded_event,
    commit_authorized_receipt, launched_terminal_detail, read_receipt, terminal_states,
    ReceiptCommitOutcome, NO_LAUNCH_AUTHORITY_UNSUPPORTED_DETAIL,
};
use super::runs::{
    is_retry_quarantined, record_retry_exhaustion, record_run_finish, record_run_start, RunFinish,
    RunStart,
};
use super::runtime_terminal_evidence::{
    read_verified_runtime_terminal_evidence_with_binding, RuntimeTerminalEvidenceLookup,
};
use crate::api::{SessionLaunch, SessionRuntime};
use crate::harness::HarnessLaunchMode;

const RUNTIME_TERMINAL_EVIDENCE_REQUIRED_REASON: &str =
    "trusted runtime terminal evidence is required before Runtime Authority settlement";
const RUNTIME_TERMINAL_EVIDENCE_UNVERIFIABLE_REASON: &str =
    "stored runtime terminal evidence could not be verified; recovery required";
const RUNTIME_TERMINAL_EVIDENCE_PARTIAL_REASON: &str =
    "authenticated runtime terminal evidence is partial or ambiguous; recovery required";
const RUNTIME_TERMINAL_EVIDENCE_UNKNOWN_REASON: &str =
    "authenticated runtime terminal evidence reports unknown observations; recovery required";
const RUNTIME_TERMINAL_EVIDENCE_POLICY_REASON: &str =
    "authenticated runtime terminal evidence exceeds the authorized binding; recovery required";
const RUNTIME_TERMINAL_EVIDENCE_LATE_REASON: &str =
    "verified runtime terminal evidence arrived after the recovery hold; operator recovery required";
const SCOPED_READ_UNRECONCILED_REASON: &str =
    "scoped read commitments do not reconcile with the channel's operations; recovery required";
const SCOPED_READ_WITHHELD_REASON: &str =
    "a scoped read was withheld because the attempt's authority ended or could not be confirmed during the run; recovery required";

pub(crate) fn containment_receipt_path(coven_home: &Path, session_id: &str) -> PathBuf {
    coven_home
        .join("runtime")
        .join("automation-containment")
        .join(format!("{session_id}.receipt"))
}

fn receipt_proves_containment(
    receipt: Option<&[u8]>,
    previous_daemon_launch: bool,
    windows_job_guarantee: bool,
) -> bool {
    if windows_job_guarantee && previous_daemon_launch {
        return true;
    }
    match receipt {
        Some(receipt) => {
            receipt == crate::pty_runner::CONTAINMENT_QUIESCENT_RECEIPT
                || receipt == crate::pty_runner::CONTAINMENT_NO_PROCESS_RECEIPT
        }
        None => previous_daemon_launch,
    }
}

pub(crate) fn recover_restart_containment(
    coven_home: &Path,
    conn: &Connection,
    now: UtcTime,
    startup_cutoff: Option<UtcTime>,
) -> Result<usize, String> {
    let candidates: Vec<(String, String, String, Option<String>)> = {
        let mut statement = conn
            .prepare(
                "SELECT r.session_id, s.created_at, o.kind, o.lease_owner
                 FROM automation_runs AS r
                 JOIN sessions AS s ON s.id = r.session_id
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 WHERE r.status = 'running'
                   AND s.status IN ('created', 'orphaned')",
            )
            .map_err(|error| format!("failed to prepare containment recovery query: {error}"))?;
        let candidates = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .map_err(|error| format!("failed to query containment recovery candidates: {error}"))?
            .collect::<Result<_, _>>()
            .map_err(|error| format!("failed to read containment recovery candidate: {error}"))?;
        candidates
    };
    let now_iso = now.millis_z();
    let mut recovered = 0;
    for (session_id, created_at, occurrence_kind, lease_owner) in candidates {
        let created_at = crate::timestamp::parse_rfc3339(&created_at)
            .map_err(|error| {
                format!(
                    "automation session `{session_id}` has invalid created_at during containment recovery: {error}"
                )
            })?;
        // A run-now launch is the daemon's own, like a scheduled one, so a
        // previous daemon's manual launch is contained the same way (#1502).
        let previous_daemon_launch = startup_cutoff.is_some_and(|cutoff| {
            matches!(
                (occurrence_kind.as_str(), lease_owner.as_deref()),
                ("scheduled", Some("daemon")) | ("manual", Some("manual"))
            ) && created_at.timestamp_millis() < cutoff.timestamp_millis()
        });
        let path = containment_receipt_path(coven_home, &session_id);
        let receipt = match std::fs::read(&path) {
            Ok(receipt) => Some(receipt),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(format!(
                    "failed to read containment receipt `{}`: {error}",
                    path.display()
                ));
            }
        };
        let disposition_proven =
            receipt_proves_containment(receipt.as_deref(), previous_daemon_launch, cfg!(windows));
        if !disposition_proven {
            continue;
        }
        let transaction = conn.unchecked_transaction().map_err(|error| {
            format!("failed to begin restart containment for session `{session_id}`: {error}")
        })?;
        if crate::store::update_session_terminal_if_active(
            &transaction,
            &session_id,
            "killed",
            None,
            &now_iso,
        )
        .map_err(|error| {
            format!("failed to record restart containment for session `{session_id}`: {error}")
        })? {
            // The process ended while the daemon was down, so how it ended
            // was not seen.
            super::terminal_observer::record(
                &transaction,
                &session_id,
                TerminalOutcome::Ambiguous,
                now,
            );
            recovered += 1;
        }
        transaction.commit().map_err(|error| {
            format!("failed to commit restart containment for session `{session_id}`: {error}")
        })?;
    }
    Ok(recovered)
}

/// Why startup fails a run-now claim the previous daemon never launched.
pub(crate) const MANUAL_CLAIM_RESTART_REASON: &str = "daemon restarted before launch";

/// Fails each run-now claim the previous daemon made but never launched
/// (#1502). The claim and its launch commit separately, and the launch writes
/// its run before any process starts, so a claim with no run launched
/// nothing. Failing it at once loses no work, and the owner's replay sees a
/// terminal occurrence rather than a claim held until its lease expires.
/// Mission occurrences keep their own lifecycle.
pub(crate) fn fail_unlaunched_manual_claims(
    conn: &Connection,
    now: UtcTime,
    startup_cutoff: UtcTime,
) -> Result<usize, String> {
    conn.execute(
        "UPDATE automation_occurrences
         SET state = 'failed',
             failure_reason = ?3,
             lease_owner = NULL,
             lease_expires_at = NULL,
             updated_at = ?1
         WHERE state = 'claimed'
           AND kind = 'manual'
           AND lease_owner = 'manual'
           AND created_at < ?2
           AND NOT EXISTS (
               SELECT 1 FROM automation_runs
               WHERE automation_runs.occurrence_id = automation_occurrences.id
           )
           AND NOT EXISTS (
               SELECT 1 FROM automation_missions
               WHERE automation_missions.occurrence_id = automation_occurrences.id
           )",
        rusqlite::params![
            now.millis_z(),
            startup_cutoff.millis_z(),
            MANUAL_CLAIM_RESTART_REASON,
        ],
    )
    .map_err(|error| format!("failed to fail unlaunched manual claims: {error}"))
}

pub(crate) fn cleanup_terminal_containment_receipts(
    coven_home: &Path,
    conn: &Connection,
) -> Result<usize, String> {
    let directory = coven_home.join("runtime").join("automation-containment");
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(0);
        }
        Err(error) => {
            return Err(format!(
                "failed to list containment receipts in `{}`: {error}",
                directory.display()
            ));
        }
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "failed to read containment receipt entry in `{}`: {error}",
                directory.display()
            )
        })?;
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("receipt") {
            continue;
        }
        let Some(session_id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let removable = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sessions
                    WHERE id = ?1
                      AND status IN ('completed', 'failed', 'cancelled', 'killed', 'idle')
                 ) OR NOT EXISTS(
                     SELECT 1 FROM sessions WHERE id = ?1
                 )",
                [session_id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| {
                format!("failed to inspect session `{session_id}` for receipt cleanup: {error}")
            })?;
        if removable {
            // Keep the guardian's quiescence proof for a failed/interrupted
            // mission. An exit without a successful wait is also "failed".
            // These bytes alone never authorize capacity release.
            let needed: bool = conn
                .query_row(
                    "SELECT EXISTS (
                SELECT 1 FROM automation_runs r
                JOIN automation_missions m ON m.occurrence_id=r.occurrence_id
                JOIN sessions s ON s.id=r.session_id
                WHERE s.id=?1 AND s.status IN ('failed','killed')
                  AND r.status='running' AND r.authority_profile IS NOT NULL
                  AND m.envelope_id='r0-read.2')",
                    [session_id],
                    |row| row.get(0),
                )
                .map_err(|_| "cannot determine mission containment retention")?;
            if needed {
                continue;
            }
            std::fs::remove_file(&path).map_err(|error| {
                format!(
                    "failed to remove terminal containment receipt `{}`: {error}",
                    path.display()
                )
            })?;
            removed += 1;
        }
    }
    Ok(removed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    pub run_id: String,
    pub status: String,
    pub session_id: Option<String>,
    pub error: Option<String>,
}

/// The attempts table's bound on attempt numbers.
pub(crate) const MAX_ATTEMPT_NUMBER: i64 = 10;

/// Session statuses settlement treats as terminal evidence for a running run.
/// The doctor counts unsettled runs with the same list.
pub(crate) const FINISHED_SESSION_STATUSES: [&str; 5] =
    ["completed", "failed", "cancelled", "killed", "idle"];

fn fresh_id(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AutomationAuthorityRequest {
    pub automation_id: String,
    pub automation_revision: u64,
    pub definition_digest: String,
    pub occurrence_id: String,
    pub occurrence_key: String,
    pub occurrence_fence_generation: u64,
    pub run_id: String,
    pub attempt_id: String,
    pub attempt_number: u64,
    pub adoption_key: String,
    pub runtime_id: String,
}

pub(crate) struct AutomationTerminalAuthorityRequest<'a> {
    pub execution_binding: &'a AutomationExecutionBinding,
    pub receipt: &'a AutomationReceipt,
}

pub(crate) trait AutomationDispatchAuthority: AuthorityEvidenceVerifier {
    fn resolve(
        &self,
        request: &AutomationAuthorityRequest,
    ) -> Result<ExtensionBag, AuthorityProfileError>;

    fn produce_terminal_evidence(
        &self,
        request: &AutomationTerminalAuthorityRequest<'_>,
    ) -> Result<ExtensionBag, AuthorityProfileError>;
}

#[derive(Clone, Copy)]
pub(crate) enum AutomationAuthorityMode<'a> {
    BaseV1,
    RuntimeAuthority(&'a dyn AutomationDispatchAuthority),
}

impl AutomationAuthorityMode<'_> {
    fn profile(self) -> Option<&'static str> {
        match self {
            Self::BaseV1 => None,
            Self::RuntimeAuthority(_) => Some(AUTHORITY_PROFILE),
        }
    }
}

#[derive(Clone, Copy)]
struct PersistLaunchContext<'a> {
    not_before: UtcTime,
    authority: AutomationAuthorityMode<'a>,
    scheduler_fence: Option<&'a super::leadership::SchedulerFence>,
}

/// How a Runtime Authority refusal before launch begins, so dispatch can
/// record its code on the occurrence.
pub(crate) const AUTHORITY_REFUSAL_PREFIX: &str = "automation authority refused dispatch: ";

fn authority_refusal(error: &AuthorityProfileError) -> String {
    format!("{AUTHORITY_REFUSAL_PREFIX}{}", error.code().as_str())
}

fn authority_binding_matches_request(
    extension: &AutomationAuthorityExtension,
    request: &AutomationAuthorityRequest,
) -> bool {
    let base = &extension.execution_binding.base;
    base.automation_id.as_str() == request.automation_id
        && base.automation_revision.get() == request.automation_revision
        && base.definition_digest.value.as_str() == request.definition_digest
        && base.occurrence_id.as_str() == request.occurrence_id
        && base.occurrence_key.as_str() == request.occurrence_key
        && base.occurrence_fence_generation.get() == request.occurrence_fence_generation
        && base.run_id.as_str() == request.run_id
        && base.attempt_id.as_str() == request.attempt_id
        && base.attempt_number.get() == request.attempt_number
        && base.adoption_key.as_str() == request.adoption_key
        && extension.execution_binding.runtime.runtime_id.as_str() == request.runtime_id
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedAuthority {
    extension_json: String,
    execution_binding: AutomationExecutionBinding,
    consumer_projection: AutomationAuthorityConsumerProjection,
}

fn resolve_authority_extension(
    authority: AutomationAuthorityMode<'_>,
    request: &AutomationAuthorityRequest,
) -> Result<Option<ResolvedAuthority>, String> {
    let AutomationAuthorityMode::RuntimeAuthority(authority) = authority else {
        return Ok(None);
    };
    let extensions = authority
        .resolve(request)
        .map_err(|error| authority_refusal(&error))?;
    let disposition = validate_authority_profile(
        &extensions,
        AuthorityConsumerClass::RuntimeAuthorityV1,
        &["coven.automations.v1", AUTHORITY_PROFILE],
        &[RUNTIME_AUTHORITY_CAPABILITY],
        AuthorityValidationPhase::PreDispatch,
        Some(authority),
    )
    .map_err(|error| authority_refusal(&error))?;
    let AuthorityProfileDisposition::Validated(extension) = disposition else {
        return Err(authority_refusal(&AuthorityProfileError::new(
            AuthorityProfileErrorCode::ProfileRequired,
            "Runtime Authority validation did not produce a validated extension",
        )));
    };
    if !authority_binding_matches_request(&extension, request) {
        return Err(authority_refusal(&AuthorityProfileError::new(
            AuthorityProfileErrorCode::BindingMismatch,
            "authority binding does not match the claimed automation attempt",
        )));
    }
    let consumer_projection =
        AutomationAuthorityConsumerProjection::from_validated(extension.as_ref());
    let extension_json = serde_json::to_string(extension.as_ref())
        .map_err(|_| "failed to serialize validated automation authority binding".to_string())?;
    Ok(Some(ResolvedAuthority {
        extension_json,
        execution_binding: extension.execution_binding.clone(),
        consumer_projection,
    }))
}

fn persist_launch_with_clock(
    conn: &Connection,
    run_id: &str,
    occurrence_id: &str,
    definition: &RoutineDefinition,
    launch: &SessionLaunch,
    context: PersistLaunchContext<'_>,
    clock: impl FnOnce() -> UtcTime,
) -> Result<PersistLaunch, String> {
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("failed to begin durable automation launch: {error}"))?;
    let now = clock().max(context.not_before);
    let now_iso = now.millis_z();
    let existing_run: bool = transaction
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM automation_runs
                WHERE id = ?1
                  AND occurrence_id = ?2
                  AND automation_id = ?3
                  AND status = 'running'
            )",
            rusqlite::params![run_id, occurrence_id, definition.id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to inspect durable automation run: {error}"))?;
    let claim_is_current: bool = transaction
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM automation_occurrences AS occurrence
                WHERE occurrence.id = ?1
                  AND occurrence.state = 'claimed'
                  AND occurrence.lease_owner IS NOT NULL
                  AND occurrence.lease_expires_at IS NOT NULL
                  AND occurrence.lease_expires_at > ?2
                  AND (
                      ?3 IS NULL
                      OR (
                          occurrence.scheduler_generation = ?3
                          AND EXISTS (
                              SELECT 1
                              FROM automation_scheduler_authority AS authority
                              WHERE authority.id = 1
                                AND authority.owner_id = ?4
                                AND authority.generation = ?3
                          )
                      )
                  )
            )",
            rusqlite::params![
                occurrence_id,
                now_iso,
                context.scheduler_fence.map(|fence| fence.generation()),
                context.scheduler_fence.map(|fence| fence.owner_id()),
            ],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to verify durable automation claim: {error}"))?;
    if !claim_is_current {
        if context.scheduler_fence.is_some() {
            return Err(
                "automations scheduler fence is stale or the occurrence claim changed".to_string(),
            );
        }
        if existing_run {
            let restored = transaction
                .execute(
                    "UPDATE automation_occurrences
                     SET state = 'planned',
                         lease_owner = NULL,
                         lease_expires_at = NULL,
                         updated_at = ?2
                     WHERE id = ?1 AND state = 'claimed'",
                    rusqlite::params![occurrence_id, now_iso],
                )
                .map_err(|error| format!("failed to restore expired retry claim: {error}"))?;
            if restored != 1 {
                return Err("expired retry claim changed before restoration".to_string());
            }
            transaction
                .commit()
                .map_err(|error| format!("failed to commit retry claim restoration: {error}"))?;
            return Ok(PersistLaunch::RetryRestored);
        }
        return Err("occurrence claim expired or changed before durable dispatch".to_string());
    }
    if existing_run {
        let timeout_at: String = transaction
            .query_row(
                "SELECT timeout_at
                 FROM automation_runs
                 WHERE id = ?1 AND status = 'running'",
                [run_id],
                |row| row.get(0),
            )
            .map_err(|error| format!("failed to read retry run timeout: {error}"))?;
        let timeout_at = crate::timestamp::parse_rfc3339(&timeout_at)
            .map_err(|error| format!("run `{run_id}` has invalid timeout_at: {error}"))?;
        if timeout_at <= now {
            settle_waiting_retry_timeout_in(&transaction, run_id, occurrence_id, now)?;
            transaction
                .commit()
                .map_err(|error| format!("failed to commit retry timeout settlement: {error}"))?;
            return Ok(PersistLaunch::RetryTimedOut);
        }
    }
    ensure_dispatch_definition_pin(
        &transaction,
        occurrence_id,
        definition,
        existing_run.then_some(run_id),
        context.authority,
    )?;
    let overlapping_run: bool = transaction
        .query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM automation_runs
                 WHERE automation_id = ?1
                   AND status = 'running'
                   AND occurrence_id IS NOT ?2
             )",
            rusqlite::params![definition.id, occurrence_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to enforce automation overlap policy: {error}"))?;
    if overlapping_run {
        return Err("routine already has a nonterminal run; overlap is forbidden".to_string());
    }
    let session =
        crate::session_launch::new_session_record(crate::session_launch::NewSessionParams {
            id: launch.id.clone(),
            project_root: launch.project_root.clone(),
            harness: launch.harness.clone(),
            title: launch.title.clone(),
            status: "created".to_string(),
            now: now_iso.clone(),
            conversation_id: None,
            familiar_id: launch.familiar_id.clone(),
            execution_binding: None,
            labels: Vec::new(),
            visibility: None,
        });
    crate::store::insert_session(&transaction, &session)
        .map_err(|error| format!("failed to persist automation session: {error:#}"))?;
    let attempt_number = if existing_run {
        let attempt_number: i64 = transaction
            .query_row(
                "SELECT a.attempt_number
                 FROM automation_attempts AS a
                 JOIN automation_occurrences AS o ON o.id = a.occurrence_id
                 WHERE a.run_id = ?1
                   AND a.occurrence_id = ?2
                   AND a.state = 'adopted'
                   AND a.not_before <= ?3
                   AND a.occurrence_fence_generation = o.attempt
                 ORDER BY a.attempt_number DESC
                 LIMIT 1",
                rusqlite::params![run_id, occurrence_id, now_iso],
                |row| row.get(0),
            )
            .map_err(|error| format!("retry attempt is not ready for dispatch: {error}"))?;
        u8::try_from(attempt_number)
            .map_err(|_| "retry attempt number exceeds supported range".to_string())?
    } else {
        record_run_start(
            &transaction,
            run_id,
            RunStart {
                automation_id: &definition.id,
                occurrence_id: Some(occurrence_id),
                authority_profile: context.authority.profile(),
                session_id: Some(&launch.id),
                familiar_id: definition.familiar_id.as_deref(),
                runtime: &definition.runtime,
                timeout_at: now
                    + jiff::SignedDuration::from_mins(i64::from(definition.timeout_minutes)),
            },
            now,
        )
        .map_err(|error| format!("failed to record run start: {error:#}"))?;
        transaction
            .execute(
                "INSERT INTO automation_attempts
                    (id, run_id, occurrence_id, attempt_number, adoption_key,
                     occurrence_fence_generation, dispatch_generation, state,
                     retry_classification, not_before, opened_at)
                 SELECT ?1, ?2, ?3, 1, ?4, attempt, 0, 'adopted',
                        'initial', ?5, ?5
                 FROM automation_occurrences
                 WHERE id = ?3 AND state = 'claimed'",
                rusqlite::params![
                    format!("attempt-{run_id}-1"),
                    run_id,
                    occurrence_id,
                    format!("automation:{run_id}:1"),
                    now_iso,
                ],
            )
            .map_err(|error| format!("failed to record initial automation attempt: {error}"))?;
        1
    };
    let stored_profile: Option<String> = transaction
        .query_row(
            "SELECT authority_profile FROM automation_runs WHERE id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to read automation authority profile: {error}"))?;
    if stored_profile.as_deref() != context.authority.profile() {
        return Err(
            "automation authority profile changed across attempts; refusing downgrade".to_string(),
        );
    }
    // The binding pins the published digest, so the receipt it yields names
    // the same revision digest that events and read projections publish.
    let request = transaction
        .query_row(
            &format!(
                "SELECT r.automation_revision, {digest}, o.scheduled_for, o.kind,
                        a.id, a.adoption_key, a.occurrence_fence_generation
                     FROM automation_runs AS r
                     JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                     JOIN automation_attempts AS a ON a.run_id = r.id
                     WHERE r.id = ?1
                       AND a.attempt_number = ?2
                       AND a.state = 'adopted'",
                digest = super::rich_definition::published_digest_sql("r"),
            ),
            rusqlite::params![run_id, i64::from(attempt_number)],
            |row| {
                let revision: i64 = row.get(0)?;
                let scheduled_for: String = row.get(2)?;
                let occurrence_kind: String = row.get(3)?;
                let attempt_id: String = row.get(4)?;
                let adoption_key: String = row.get(5)?;
                let fence: i64 = row.get(6)?;
                let occurrence_key = match occurrence_kind.as_str() {
                    "scheduled" => format!("{}@{scheduled_for}", definition.id),
                    "manual" => format!("{}@manual-{adoption_key}", definition.id),
                    _ => {
                        return Err(rusqlite::Error::InvalidColumnType(
                            3,
                            "kind".to_string(),
                            rusqlite::types::Type::Text,
                        ));
                    }
                };
                Ok(AutomationAuthorityRequest {
                    automation_id: definition.id.clone(),
                    automation_revision: u64::try_from(revision).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Integer,
                            Box::new(error),
                        )
                    })?,
                    definition_digest: row.get::<_, Option<String>>(1)?.ok_or_else(|| {
                        rusqlite::Error::InvalidColumnType(
                            1,
                            "definition_digest".to_string(),
                            rusqlite::types::Type::Null,
                        )
                    })?,
                    occurrence_id: occurrence_id.to_string(),
                    occurrence_key,
                    occurrence_fence_generation: u64::try_from(fence).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            6,
                            rusqlite::types::Type::Integer,
                            Box::new(error),
                        )
                    })?,
                    run_id: run_id.to_string(),
                    attempt_id,
                    attempt_number: u64::from(attempt_number),
                    adoption_key,
                    runtime_id: launch.harness.clone(),
                })
            },
        )
        .map_err(|error| format!("failed to construct automation authority request: {error}"))?;
    let authority = resolve_authority_extension(context.authority, &request)?;
    let dispatched = transaction
        .execute(
            "UPDATE automation_attempts
                 SET state = 'dispatching',
                     dispatch_generation = dispatch_generation + 1,
                     authority_extension_json = ?4
                 WHERE run_id = ?1
                   AND attempt_number = ?2
                   AND state = 'adopted'
                   AND not_before <= ?3
                   AND authority_extension_json IS NULL
                   AND occurrence_fence_generation = (
                       SELECT attempt
                       FROM automation_occurrences
                       WHERE id = automation_attempts.occurrence_id
                   )",
            rusqlite::params![
                run_id,
                i64::from(attempt_number),
                now_iso,
                authority
                    .as_ref()
                    .map(|authority| authority.extension_json.as_str()),
            ],
        )
        .map_err(|error| format!("failed to dispatch automation attempt: {error}"))?;
    if dispatched != 1 {
        return Err("automation attempt changed before dispatch".to_string());
    }
    if existing_run {
        let updated = transaction
            .execute(
                "UPDATE automation_runs
                 SET session_id = ?2
                 WHERE id = ?1 AND status = 'running'",
                rusqlite::params![run_id, launch.id],
            )
            .map_err(|error| format!("failed to bind retry session to run: {error}"))?;
        if updated != 1 {
            return Err("automation run changed before retry dispatch".to_string());
        }
    }
    transaction
        .commit()
        .map_err(|error| format!("failed to commit durable automation launch: {error}"))?;
    Ok(PersistLaunch::Ready(AttemptDispatch {
        run_id: run_id.to_string(),
        attempt_number,
        authority: authority.map(Box::new),
    }))
}

fn publish_runtime_ownership(
    conn: &Connection,
    occurrence_id: &str,
    run_id: &str,
    attempt_number: u8,
    session_id: &str,
    now: UtcTime,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> anyhow::Result<()> {
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    if let Some(fence) = scheduler_fence {
        require_current_scheduler_fence(&transaction, occurrence_id, fence)
            .map_err(anyhow::Error::msg)?;
    }
    let now_iso = now.millis_z();
    let ownership_published = crate::store::update_session_status_if_current(
        &transaction,
        session_id,
        "created",
        "running",
        None,
        &now_iso,
    )?;
    if !ownership_published {
        let status = crate::store::get_session(&transaction, session_id)?
            .map(|session| session.status)
            .ok_or_else(|| {
                anyhow::anyhow!("automation session vanished before ownership publication")
            })?;
        if !matches!(
            status.as_str(),
            "running" | "completed" | "failed" | "cancelled" | "killed" | "idle" | "orphaned"
        ) {
            anyhow::bail!(
                "automation session changed to `{status}` before runtime ownership was published"
            );
        }
    }
    let attempt_started = transaction.execute(
        "UPDATE automation_attempts
         SET state = 'started',
             session_id = ?3
         WHERE run_id = ?1
           AND attempt_number = ?2
           AND state = 'dispatching'
           AND session_id IS NULL",
        rusqlite::params![run_id, i64::from(attempt_number), session_id],
    )?;
    if attempt_started != 1 {
        let state: Option<String> = transaction
            .query_row(
                "SELECT state FROM automation_attempts
                 WHERE run_id = ?1 AND attempt_number = ?2 AND session_id = ?3",
                rusqlite::params![run_id, i64::from(attempt_number), session_id],
                |row| row.get(0),
            )
            .optional()?;
        if !state
            .as_deref()
            .is_some_and(|state| matches!(state, "started" | "observing" | "succeeded" | "failed"))
        {
            anyhow::bail!("automation attempt changed before runtime ownership was published");
        }
    }
    if !mark_occurrence_running(&transaction, occurrence_id, now).map_err(anyhow::Error::msg)? {
        let state: Option<String> = transaction
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = ?1",
                rusqlite::params![occurrence_id],
                |row| row.get(0),
            )
            .optional()?;
        if !state
            .as_deref()
            .is_some_and(|state| matches!(state, "running" | "succeeded" | "failed"))
        {
            anyhow::bail!("automation occurrence changed before runtime ownership was published");
        }
    }
    transaction.commit()?;
    Ok(())
}

struct RejectedLaunch<'a> {
    occurrence_id: &'a str,
    run_id: &'a str,
    attempt_number: u8,
    session_id: &'a str,
    definition: &'a RoutineDefinition,
    failure: PreownershipFailure,
    reason: &'a str,
    scheduler_fence: Option<&'a super::leadership::SchedulerFence>,
}

struct UnsupportedAuthorityLaunch<'a> {
    occurrence_id: &'a str,
    run_id: &'a str,
    attempt_number: u8,
    session_id: &'a str,
    familiar_id: &'a str,
    resolved: &'a ResolvedAuthority,
    authority: &'a dyn AutomationDispatchAuthority,
    scheduler_fence: Option<&'a super::leadership::SchedulerFence>,
}

fn no_launch_receipt_id(binding: &AutomationExecutionBinding) -> String {
    let digest = blake3::hash(
        format!(
            "runtime-authority-unsupported:{}",
            binding.base.attempt_id.as_str()
        )
        .as_bytes(),
    );
    format!("receipt-{}", digest.to_hex())
}

fn receipt_event_id(receipt_id: &str) -> String {
    let digest = blake3::hash(receipt_id.as_bytes()).to_hex().to_string();
    format!("evt{}", &digest[..32])
}

fn settle_runtime_authority_unsupported(
    conn: &Connection,
    rejected: UnsupportedAuthorityLaunch<'_>,
    now: UtcTime,
) -> Result<ReceiptCommitOutcome, String> {
    let UnsupportedAuthorityLaunch {
        occurrence_id,
        run_id,
        attempt_number,
        session_id,
        familiar_id,
        resolved,
        authority,
        scheduler_fence,
    } = rejected;
    let receipt_id = no_launch_receipt_id(&resolved.execution_binding);
    let receipt = read_receipt(conn, &receipt_id)
        .map_err(|error| format!("failed to inspect no-launch receipt replay: {error:#}"))?
        .map_or_else(
            || build_no_launch_receipt(&receipt_id, &resolved.execution_binding, familiar_id, now),
            Ok,
        )
        .map_err(|error| format!("failed to build no-launch receipt: {error:#}"))?;
    let terminal_extensions = authority
        .produce_terminal_evidence(&AutomationTerminalAuthorityRequest {
            execution_binding: &resolved.execution_binding,
            receipt: &receipt,
        })
        .map_err(|error| {
            format!(
                "automation authority refused terminal evidence: {}",
                error.code().as_str()
            )
        })?;

    let transaction = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|error| format!("failed to begin no-launch receipt settlement: {error}"))?;
    if let Some(fence) = scheduler_fence {
        require_current_scheduler_fence(&transaction, occurrence_id, fence)?;
    }
    let event_id = receipt_event_id(receipt.receipt_id.as_str());
    let existing_sequence = transaction
        .query_row(
            "SELECT sequence FROM automation_events WHERE event_id = ?1",
            [&event_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|error| format!("failed to inspect no-launch receipt event replay: {error}"))?;
    if existing_sequence.is_none() {
        let now_iso = receipt.produced_at.as_str();
        let settled_session = crate::store::update_session_terminal_if_active(
            &transaction,
            session_id,
            "failed",
            None,
            now_iso,
        )
        .map_err(|error| format!("failed to settle unsupported authority session: {error:#}"))?;
        if !settled_session {
            return Err("unsupported authority session changed before settlement".to_string());
        }
        let failure = PreownershipFailure::RuntimeAuthorityUnsupported;
        let settled_attempt = transaction
            .execute(
                "UPDATE automation_attempts
                 SET state = 'failed',
                     failure_class = ?3,
                     state_reason = ?4,
                     settled_at = ?5
                 WHERE run_id = ?1
                   AND attempt_number = ?2
                   AND state = 'dispatching'",
                rusqlite::params![
                    run_id,
                    i64::from(attempt_number),
                    failure_class_name(failure),
                    NO_LAUNCH_AUTHORITY_UNSUPPORTED_DETAIL,
                    now_iso,
                ],
            )
            .map_err(|error| format!("failed to settle unsupported authority attempt: {error}"))?;
        if settled_attempt != 1 {
            return Err("unsupported authority attempt changed before settlement".to_string());
        }
        if !settle_occurrence(
            &transaction,
            occurrence_id,
            "failed",
            Some(NO_LAUNCH_AUTHORITY_UNSUPPORTED_DETAIL),
            now,
        )? {
            return Err("unsupported authority occurrence changed before settlement".to_string());
        }
        if !record_run_finish(
            &transaction,
            run_id,
            RunFinish {
                status: "failed",
                exit_code: None,
                session_id: Some(session_id.to_string()),
                log_json: None,
                output_commit: None,
            },
            now,
        )
        .map_err(|error| format!("failed to settle unsupported authority run: {error:#}"))?
        {
            return Err("unsupported authority run changed before settlement".to_string());
        }
    }

    // The receipt event takes the run stream's head only after settlement:
    // the attempt and run transitions above append their own events to it.
    let event_sequence = match existing_sequence {
        Some(sequence) => u64::try_from(sequence)
            .map_err(|_| "stored no-launch receipt event sequence is negative".to_string())?,
        None => stream_head(&transaction, "run", run_id)
            .map_err(|error| format!("failed to read no-launch receipt event sequence: {error}"))?
            .map_or(Ok(0), |head| {
                head.checked_add(1)
                    .ok_or_else(|| "no-launch receipt event sequence overflowed".to_string())
            })?,
    };
    let event = build_receipt_recorded_event(&event_id, &receipt, event_sequence)
        .map_err(|error| format!("failed to build no-launch receipt event: {error:#}"))?;
    let outcome = commit_authorized_receipt(
        &transaction,
        &receipt,
        &event,
        &terminal_extensions,
        authority,
    )
    .map_err(|error| format!("failed to commit no-launch authority receipt: {error:#}"))?;
    transaction
        .commit()
        .map_err(|error| format!("failed to commit no-launch receipt settlement: {error}"))?;
    Ok(outcome)
}

fn settle_rejected_launch(
    conn: &Connection,
    rejected: RejectedLaunch<'_>,
    now: UtcTime,
) -> Result<&'static str, String> {
    let RejectedLaunch {
        occurrence_id,
        run_id,
        attempt_number,
        session_id,
        definition,
        failure,
        reason,
        scheduler_fence,
    } = rejected;
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("failed to begin launch rejection settlement: {error}"))?;
    if let Some(fence) = scheduler_fence {
        require_current_scheduler_fence(&transaction, occurrence_id, fence)?;
    }
    let now_iso = now.millis_z();
    crate::store::update_session_terminal_if_active(
        &transaction,
        session_id,
        "failed",
        None,
        &now_iso,
    )
    .map_err(|error| format!("failed to settle rejected session: {error:#}"))?;
    let stop_owned: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM automation_stop_fences
             WHERE run_id = ?1 AND session_id = ?2)",
            rusqlite::params![run_id, session_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to inspect rejected launch stop ownership: {error}"))?;
    if stop_owned {
        // A delayed refusal cannot commit an immutable failure while a stop
        // owner still owes its outcome. Preserve the session observation; that
        // owner (or expired-fence reconciliation) determines the attempt.
        // Bind correlation without claiming that runtime ownership started.
        // The attempt's FK retains this evidence until the stop is resolved.
        let retained = transaction
            .execute(
                "UPDATE automation_attempts SET session_id = ?3
             WHERE run_id = ?1 AND attempt_number = ?2 AND state = 'dispatching'
               AND (session_id IS NULL OR session_id = ?3)",
                rusqlite::params![run_id, i64::from(attempt_number), session_id],
            )
            .map_err(|error| format!("failed to retain rejected launch stop evidence: {error}"))?;
        if retained != 1 {
            return Err("rejected launch attempt changed during stop ownership".to_string());
        }
        transaction.commit().map_err(|error| {
            format!("failed to preserve rejected launch stop ownership: {error}")
        })?;
        return Ok("running");
    }
    let settled_attempt = transaction
        .execute(
            "UPDATE automation_attempts
             SET state = 'failed',
                 failure_class = ?3,
                 state_reason = ?4,
                 settled_at = ?5
             WHERE run_id = ?1
               AND attempt_number = ?2
               AND state = 'dispatching'",
            rusqlite::params![
                run_id,
                i64::from(attempt_number),
                failure_class_name(failure),
                reason,
                now_iso,
            ],
        )
        .map_err(|error| format!("failed to settle rejected attempt: {error}"))?;
    if settled_attempt != 1 {
        return Err("failed to settle rejected attempt".to_string());
    }
    let retryable = match failure {
        PreownershipFailure::Retryable(failure_class) => definition.retry.retries(failure_class),
        PreownershipFailure::LaunchRefused | PreownershipFailure::RuntimeAuthorityUnsupported => {
            false
        }
    };
    let retry_deadline_open: bool = transaction
        .query_row(
            "SELECT COALESCE(timeout_at > ?2, 0)
             FROM automation_runs
             WHERE id = ?1 AND status = 'running'",
            rusqlite::params![run_id, now_iso],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to inspect retry run deadline: {error}"))?;
    if retryable && attempt_number < definition.retry.max_attempts && retry_deadline_open {
        let next_attempt_number = attempt_number + 1;
        let retry_at =
            retry_backoff_timing(&definition.retry, run_id, next_attempt_number, now).not_before;
        let retry_at_iso = retry_at.millis_z();
        transaction
            .execute(
                "INSERT INTO automation_attempts
                    (id, run_id, occurrence_id, attempt_number, adoption_key,
                     occurrence_fence_generation, dispatch_generation, state,
                     prior_attempt_number, prior_disposition, retry_classification,
                     not_before, opened_at)
                 SELECT ?1, ?2, ?3, ?4, ?5, attempt, 0, 'adopted',
                        ?6, 'failed', 'automatic_retry', ?7, ?8
                 FROM automation_occurrences
                 WHERE id = ?3 AND state = 'claimed'",
                rusqlite::params![
                    format!("attempt-{run_id}-{next_attempt_number}"),
                    run_id,
                    occurrence_id,
                    i64::from(next_attempt_number),
                    format!("automation:{run_id}:{next_attempt_number}"),
                    i64::from(attempt_number),
                    retry_at_iso,
                    now_iso,
                ],
            )
            .map_err(|error| format!("failed to record retry attempt: {error}"))?;
        let replanned = transaction
            .execute(
                "UPDATE automation_occurrences
                 SET state = 'planned',
                     lease_owner = NULL,
                     lease_expires_at = NULL,
                     failure_reason = ?2,
                     updated_at = ?3
                 WHERE id = ?1 AND state = 'claimed'",
                rusqlite::params![occurrence_id, reason, now_iso],
            )
            .map_err(|error| format!("failed to schedule retry occurrence: {error}"))?;
        if replanned != 1 {
            return Err("failed to schedule retry occurrence".to_string());
        }
        let released_session = transaction
            .execute(
                "UPDATE automation_runs
                 SET session_id = NULL
                 WHERE id = ?1 AND status = 'running' AND session_id = ?2",
                rusqlite::params![run_id, session_id],
            )
            .map_err(|error| format!("failed to release retry session binding: {error}"))?;
        if released_session != 1 {
            return Err("failed to release retry session binding".to_string());
        }
        transaction
            .commit()
            .map_err(|error| format!("failed to commit retry scheduling: {error}"))?;
        return Ok("retry_scheduled");
    }
    if retryable && attempt_number >= definition.retry.max_attempts {
        record_retry_exhaustion(
            &transaction,
            &definition.id,
            failure_class_name(failure),
            reason,
            now,
        )
        .map_err(|error| format!("failed to record retry exhaustion: {error:#}"))?;
    }
    if failure != PreownershipFailure::RuntimeAuthorityUnsupported
        && hold_failed_preownership_attempt_in(&transaction, run_id, occurrence_id, reason, now)?
    {
        transaction
            .commit()
            .map_err(|error| format!("failed to commit operator retry hold: {error}"))?;
        return Ok("running");
    }
    if !settle_occurrence(&transaction, occurrence_id, "failed", Some(reason), now)? {
        return Err("failed to settle rejected occurrence".to_string());
    }
    if !record_run_finish(
        &transaction,
        run_id,
        RunFinish {
            status: "failed",
            exit_code: None,
            session_id: Some(session_id.to_string()),
            log_json: None,
            output_commit: None,
        },
        now,
    )
    .map_err(|error| format!("failed to settle rejected run: {error:#}"))?
    {
        return Err("failed to settle rejected run".to_string());
    }
    transaction
        .commit()
        .map_err(|error| format!("failed to commit launch rejection settlement: {error}"))?;
    Ok("failed")
}

/// Retain a known failed pre-ownership attempt without inventing a running
/// occurrence. The failed session stays bound as evidence; no lease stays live.
/// Only a run `attempt.retry.v1` could retry is held: when its routine is not
/// active or is quarantined, the caller settles the run terminally instead.
fn hold_failed_preownership_attempt_in(
    conn: &Connection,
    run_id: &str,
    occurrence_id: &str,
    reason: &str,
    now: UtcTime,
) -> Result<bool, String> {
    let changed = conn.execute(
        "UPDATE automation_occurrences
         SET lease_owner = NULL, lease_expires_at = NULL, failure_reason = ?3, updated_at = ?4
         WHERE id = ?2 AND state = 'claimed' AND EXISTS (
             SELECT 1 FROM automation_runs r
             JOIN automation_attempts a ON a.run_id = r.id
               AND a.attempt_number = (SELECT MAX(attempt_number) FROM automation_attempts WHERE run_id = r.id)
             WHERE r.id = ?1 AND r.occurrence_id = ?2 AND r.status = 'running'
               AND r.authority_profile IS NULL AND r.timeout_at > ?4
               AND a.state = 'failed' AND a.attempt_number < ?5
               -- Hold only what `attempt.retry.v1` can retry: a routine that is
               -- not active or is quarantined settles now (coven#1793).
               AND EXISTS (
                   SELECT 1 FROM automation_definitions d
                   WHERE d.id = r.automation_id AND d.tombstoned_at IS NULL
                     AND d.lifecycle_state = 'active'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM automation_retry_state q
                   WHERE q.automation_id = r.automation_id AND q.quarantined_at IS NOT NULL
               )
         )",
        rusqlite::params![run_id, occurrence_id,
            format!("{reason}; held for an operator retry until the run's deadline"),
            now.millis_z(), MAX_ATTEMPT_NUMBER],
    ).map_err(|error| format!("failed to retain pre-ownership retry hold: {error}"))?;
    Ok(changed == 1)
}

fn dispatch_occurrence(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    definition: &RoutineDefinition,
    occurrence_id: &str,
    cwd: &str,
    now: UtcTime,
) -> Result<RunOutcome, String> {
    // A manual run carries no owner grant of its own until
    // `occurrence.runNow.v1` (coven#857 slice 7), so a routine that declares
    // authority runs only on its schedule.
    if definition.authority.is_some() {
        return Err(format!(
            "routine `{}` declares Runtime Authority, so it runs only on its schedule",
            definition.id
        ));
    }
    let mut clock = UtcTime::now;
    let cancelled = || false;
    let mut control = DispatchControl {
        clock: &mut clock,
        cancelled: &cancelled,
        authority: AutomationAuthorityMode::BaseV1,
        scheduler_fence: None,
    };
    match dispatch_occurrence_with_clock(
        conn,
        runtime,
        definition,
        occurrence_id,
        cwd,
        now,
        &mut control,
    )? {
        DispatchAttempt::Completed(outcome) => Ok(outcome),
        DispatchAttempt::Deferred => {
            Err("manual dispatch was unexpectedly deferred before runtime ownership".to_string())
        }
    }
}

enum DispatchAttempt {
    Completed(RunOutcome),
    Deferred,
}

enum PersistLaunch {
    Ready(AttemptDispatch),
    RetryRestored,
    RetryTimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttemptDispatch {
    run_id: String,
    attempt_number: u8,
    authority: Option<Box<ResolvedAuthority>>,
}

struct DispatchControl<'a> {
    clock: &'a mut dyn FnMut() -> UtcTime,
    cancelled: &'a dyn Fn() -> bool,
    authority: AutomationAuthorityMode<'a>,
    scheduler_fence: Option<&'a super::leadership::SchedulerFence>,
}

fn dispatch_occurrence_with_clock(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    definition: &RoutineDefinition,
    occurrence_id: &str,
    cwd: &str,
    now: UtcTime,
    control: &mut DispatchControl<'_>,
) -> Result<DispatchAttempt, String> {
    if definition.declares_psyche_action() {
        return Err(
            "Psyche dispatch requires an owner-local negotiated bridge invocation".to_owned(),
        );
    }
    let run_id =
        current_run_id_for_occurrence(conn, occurrence_id)?.unwrap_or_else(|| fresh_id("run"));
    let mut launch = build_session_launch(definition, cwd)?;
    let attempt = match persist_launch_with_clock(
        conn,
        &run_id,
        occurrence_id,
        definition,
        &launch,
        PersistLaunchContext {
            not_before: now,
            authority: control.authority,
            scheduler_fence: control.scheduler_fence,
        },
        &mut control.clock,
    )? {
        PersistLaunch::Ready(attempt) => attempt,
        PersistLaunch::RetryRestored => return Ok(DispatchAttempt::Deferred),
        PersistLaunch::RetryTimedOut => {
            return Ok(DispatchAttempt::Completed(RunOutcome {
                run_id,
                status: "failed".to_string(),
                session_id: None,
                error: Some("automation retry wait exceeded run timeout".to_string()),
            }));
        }
    };

    if let Some(resolved) = attempt.authority.as_deref() {
        if !runtime.accepts_automation_authority_projection() {
            let AutomationAuthorityMode::RuntimeAuthority(authority) = control.authority else {
                return Err(
                    "unsupported Runtime Authority dispatch is missing its authority producer"
                        .to_string(),
                );
            };
            let failure_at = (control.clock)().max(now);
            settle_runtime_authority_unsupported(
                conn,
                UnsupportedAuthorityLaunch {
                    occurrence_id,
                    run_id: &attempt.run_id,
                    attempt_number: attempt.attempt_number,
                    session_id: &launch.id,
                    familiar_id: definition.familiar_id.as_deref().ok_or_else(|| {
                        "Runtime Authority no-launch receipt requires a durable familiar ID"
                            .to_string()
                    })?,
                    resolved,
                    authority,
                    scheduler_fence: control.scheduler_fence,
                },
                failure_at,
            )?;
            return Ok(DispatchAttempt::Completed(RunOutcome {
                run_id,
                status: "failed".to_string(),
                session_id: None,
                error: Some(NO_LAUNCH_AUTHORITY_UNSUPPORTED_DETAIL.to_string()),
            }));
        }
    }

    let ownership_published = Cell::new(false);
    let ownership_publication_error = RefCell::new(None);
    let journal_ready =
        super::journal::prepare(conn, definition, &mut launch, control.cancelled, || {
            if let Some(fence) = control.scheduler_fence {
                require_current_scheduler_fence(conn, occurrence_id, fence)
                    .map_err(anyhow::Error::msg)?;
            }
            let current: bool = conn.query_row(
                "SELECT EXISTS (
                SELECT 1 FROM automation_runs r
                JOIN automation_attempts a ON a.run_id = r.id
                JOIN automation_occurrences o ON o.id = r.occurrence_id
                WHERE r.id = ?1 AND a.attempt_number = ?2 AND r.status = 'running'
                  AND a.state = 'dispatching' AND a.occurrence_fence_generation = o.attempt
                  AND r.timeout_at > ?3
            )",
                rusqlite::params![
                    run_id,
                    i64::from(attempt.attempt_number),
                    (control.clock)().max(now).millis_z()
                ],
                |row| row.get(0),
            )?;
            anyhow::ensure!(current, "journal dispatch is no longer current");
            Ok(())
        });
    let mut ownership_established = || match publish_runtime_ownership(
        conn,
        occurrence_id,
        &attempt.run_id,
        attempt.attempt_number,
        &launch.id,
        now,
        control.scheduler_fence,
    ) {
        Ok(()) => {
            ownership_published.set(true);
            Ok(())
        }
        Err(error) => {
            *ownership_publication_error.borrow_mut() = Some(format!("{error:#}"));
            Err(anyhow::Error::new(
                crate::api::RuntimeOwnershipPublicationError,
            ))
        }
    };
    let launch_result = journal_ready
        .map_err(|_| {
            anyhow::anyhow!(
                "journal context unavailable; check the saved command and owner approval"
            )
        })
        .and_then(|()| {
            runtime.launch_authorized_contained_adopted_session(
                &launch,
                attempt
                    .authority
                    .as_deref()
                    .map(|authority| &authority.consumer_projection),
                None,
                &mut ownership_established,
            )
        });
    if let Some(fence) = control.scheduler_fence {
        if !fence
            .is_current(conn)
            .map_err(|error| format!("failed to verify automations scheduler fence: {error:#}"))?
        {
            return Err("automations scheduler fence is stale".to_string());
        }
    }
    match launch_result {
        Ok(()) if ownership_published.get() => Ok(DispatchAttempt::Completed(RunOutcome {
            run_id,
            status: "running".to_string(),
            session_id: Some(launch.id),
            error: None,
        })),
        result if ownership_published.get() => {
            let error = match result {
                Ok(()) => None,
                Err(error) => Some(format!(
                    "runtime ownership was established but launch acknowledgement failed: {error:#}"
                )),
            };
            Ok(DispatchAttempt::Completed(RunOutcome {
                run_id,
                status: "running".to_string(),
                session_id: Some(launch.id),
                error,
            }))
        }
        Ok(()) => {
            let publication_error = publish_runtime_ownership(
                conn,
                occurrence_id,
                &attempt.run_id,
                attempt.attempt_number,
                &launch.id,
                now,
                control.scheduler_fence,
            )
            .err();
            Ok(DispatchAttempt::Completed(RunOutcome {
                run_id,
                status: "running".to_string(),
                session_id: Some(launch.id),
                error: publication_error.map(|error| {
                    format!(
                        "runtime accepted launch without publishing ownership; completion is ambiguous: {error:#}"
                    )
                }),
            }))
        }
        Err(error)
            if error
                .downcast_ref::<crate::daemon::RuntimeOwnershipRetainedError>()
                .is_some()
                || error
                    .downcast_ref::<crate::api::RuntimeOwnershipPublicationError>()
                    .is_some() =>
        {
            let publication_error = publish_runtime_ownership(
                conn,
                occurrence_id,
                &attempt.run_id,
                attempt.attempt_number,
                &launch.id,
                now,
                control.scheduler_fence,
            )
            .err();
            let callback_error = ownership_publication_error.borrow().clone();
            let error = match (callback_error, publication_error) {
                (Some(callback_error), Some(retry_error)) => {
                    format!("{error:#}: {callback_error}; retry failed: {retry_error:#}")
                }
                (Some(callback_error), None) => format!("{error:#}: {callback_error}"),
                (None, Some(retry_error)) => format!(
                    "{error:#}; failed to publish retained runtime ownership: {retry_error:#}"
                ),
                (None, None) => format!("{error:#}"),
            };
            Ok(DispatchAttempt::Completed(RunOutcome {
                run_id,
                status: "running".to_string(),
                session_id: Some(launch.id),
                error: Some(error),
            }))
        }
        Err(error)
            if (control.cancelled)()
                && error
                    .downcast_ref::<crate::api::RuntimeLaunchAdmissionClosedError>()
                    .is_some() =>
        {
            if attempt_has_authority(conn, &run_id, attempt.attempt_number)? {
                let reason =
                    "runtime admission closed after authority consumption; no process started";
                let status = settle_rejected_launch(
                    conn,
                    RejectedLaunch {
                        occurrence_id,
                        run_id: &run_id,
                        attempt_number: attempt.attempt_number,
                        session_id: &launch.id,
                        definition,
                        failure: PreownershipFailure::Retryable(RetryableClass::TransientDispatch),
                        reason,
                        scheduler_fence: control.scheduler_fence,
                    },
                    now,
                )?;
                return Ok(DispatchAttempt::Completed(RunOutcome {
                    run_id,
                    status: status.to_string(),
                    session_id: None,
                    error: Some(reason.to_string()),
                }));
            }
            restore_preownership_launch_for_retry(
                conn,
                occurrence_id,
                &run_id,
                &launch.id,
                now,
                control.scheduler_fence,
            )?;
            Ok(DispatchAttempt::Deferred)
        }
        Err(error) => {
            // A Runtime Authority launch refused after its decision was
            // consumed is recorded under its profile code, as a refusal
            // before launch is.
            let reason = match error.downcast_ref::<crate::api::RuntimeAuthorityLaunchRefused>() {
                Some(refused) => format!("{AUTHORITY_REFUSAL_PREFIX}{}", refused.code.as_str()),
                None => format!("{error:#}"),
            };
            let failure_class = classify_preownership_failure(&error);
            let failure_at = (control.clock)().max(now);
            let status = settle_rejected_launch(
                conn,
                RejectedLaunch {
                    occurrence_id,
                    run_id: &run_id,
                    attempt_number: attempt.attempt_number,
                    session_id: &launch.id,
                    definition,
                    failure: failure_class,
                    reason: &reason,
                    scheduler_fence: control.scheduler_fence,
                },
                failure_at,
            )?;
            Ok(DispatchAttempt::Completed(RunOutcome {
                run_id,
                status: status.to_string(),
                session_id: None,
                error: Some(reason),
            }))
        }
    }
}

fn current_run_id_for_occurrence(
    conn: &Connection,
    occurrence_id: &str,
) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT id
         FROM automation_runs
         WHERE occurrence_id = ?1 AND status = 'running'
         ORDER BY started_at DESC
         LIMIT 1",
        [occurrence_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(|error| format!("failed to read current automation run: {error}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreownershipFailure {
    Retryable(RetryableClass),
    LaunchRefused,
    RuntimeAuthorityUnsupported,
}

fn classify_preownership_failure(error: &anyhow::Error) -> PreownershipFailure {
    let io_kind = error.chain().find_map(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind)
    });
    match io_kind {
        Some(
            std::io::ErrorKind::NotFound
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::AddrNotAvailable
            | std::io::ErrorKind::BrokenPipe,
        ) => PreownershipFailure::Retryable(RetryableClass::RuntimeUnavailable),
        Some(
            std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted,
        ) => PreownershipFailure::Retryable(RetryableClass::TransientDispatch),
        _ => PreownershipFailure::LaunchRefused,
    }
}

fn failure_class_name(failure: PreownershipFailure) -> &'static str {
    match failure {
        PreownershipFailure::Retryable(failure_class) => match failure_class {
            RetryableClass::TransientDispatch => "transient_dispatch",
            RetryableClass::LeaseExpired => "lease_expired",
            RetryableClass::RuntimeUnavailable => "runtime_unavailable",
        },
        PreownershipFailure::LaunchRefused => "launch_refused",
        PreownershipFailure::RuntimeAuthorityUnsupported => "runtime_authority_unsupported",
    }
}

fn attempt_has_authority(
    conn: &Connection,
    run_id: &str,
    attempt_number: u8,
) -> Result<bool, String> {
    conn.query_row(
        "SELECT authority_extension_json IS NOT NULL
         FROM automation_attempts
         WHERE run_id = ?1 AND attempt_number = ?2",
        rusqlite::params![run_id, i64::from(attempt_number)],
        |row| row.get(0),
    )
    .map_err(|error| format!("failed to inspect automation attempt authority: {error}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RetryBackoffTiming {
    pub delay_seconds: u32,
    pub ceiling_seconds: u32,
    pub not_before: UtcTime,
}

fn retry_delay_ceiling_seconds(policy: &RoutineRetryPolicy, next_attempt_number: u8) -> u32 {
    match policy.backoff_policy {
        BackoffPolicy::None => 0,
        BackoffPolicy::Fixed => policy.backoff_seconds.unwrap_or(1),
        BackoffPolicy::Exponential => {
            let base = policy.backoff_seconds.unwrap_or(1);
            let exponent = u32::from(next_attempt_number.saturating_sub(2)).min(16);
            base.saturating_mul(1_u32 << exponent).min(86_400)
        }
    }
}

fn retry_delay_seconds(policy: &RoutineRetryPolicy, run_id: &str, next_attempt_number: u8) -> u32 {
    let ceiling = retry_delay_ceiling_seconds(policy, next_attempt_number);
    match policy.backoff_policy {
        BackoffPolicy::None => 0,
        BackoffPolicy::Fixed => ceiling,
        BackoffPolicy::Exponential => {
            let digest = blake3::hash(format!("{run_id}:{next_attempt_number}").as_bytes());
            let sample = u64::from_be_bytes(
                digest.as_bytes()[..8]
                    .try_into()
                    .expect("blake3 digest prefix is eight bytes"),
            );
            u32::try_from(sample % u64::from(ceiling) + 1)
                .expect("retry delay is bounded to one day")
        }
    }
}

pub(super) fn retry_backoff_timing(
    policy: &RoutineRetryPolicy,
    run_id: &str,
    next_attempt_number: u8,
    observed_at: UtcTime,
) -> RetryBackoffTiming {
    let ceiling_seconds = retry_delay_ceiling_seconds(policy, next_attempt_number);
    let delay_seconds = retry_delay_seconds(policy, run_id, next_attempt_number);
    RetryBackoffTiming {
        delay_seconds,
        ceiling_seconds,
        not_before: observed_at + jiff::SignedDuration::from_secs(i64::from(delay_seconds)),
    }
}

fn restore_preownership_launch_for_retry(
    conn: &Connection,
    occurrence_id: &str,
    run_id: &str,
    session_id: &str,
    now: UtcTime,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> Result<(), String> {
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("failed to begin cancelled launch restoration: {error}"))?;
    if let Some(fence) = scheduler_fence {
        require_current_scheduler_fence(&transaction, occurrence_id, fence)?;
    }
    restore_preownership_launch_for_retry_in(&transaction, occurrence_id, run_id, session_id, now)?;
    transaction
        .commit()
        .map_err(|error| format!("failed to commit cancelled launch restoration: {error}"))
}

fn restore_preownership_launch_for_retry_in(
    conn: &Connection,
    occurrence_id: &str,
    run_id: &str,
    session_id: &str,
    now: UtcTime,
) -> Result<(), String> {
    let preserves_run: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM automation_attempts AS current_attempt
                WHERE current_attempt.run_id = ?1
                  AND current_attempt.state = 'dispatching'
                  AND EXISTS (
                      SELECT 1
                      FROM automation_attempts AS prior_attempt
                      WHERE prior_attempt.run_id = current_attempt.run_id
                        AND prior_attempt.attempt_number < current_attempt.attempt_number
                        AND prior_attempt.state IN (
                            'succeeded', 'failed', 'cancelled', 'timed_out', 'ambiguous'
                        )
                  )
            )",
            [run_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to inspect cancelled automation attempt: {error}"))?;
    if !preserves_run {
        let deleted_run = conn
            .execute(
                "DELETE FROM automation_runs
                 WHERE id = ?1 AND occurrence_id = ?2 AND session_id = ?3 AND status = 'running'",
                rusqlite::params![run_id, occurrence_id, session_id],
            )
            .map_err(|error| format!("failed to remove cancelled automation run: {error}"))?;
        if deleted_run != 1 {
            return Err("cancelled automation run changed before restoration".to_string());
        }
    }
    let deleted_session = conn
        .execute(
            "DELETE FROM sessions WHERE id = ?1 AND status = 'created'",
            [session_id],
        )
        .map_err(|error| format!("failed to remove cancelled automation session: {error}"))?;
    if deleted_session != 1 {
        return Err("cancelled automation session changed before restoration".to_string());
    }
    if preserves_run {
        let restored_attempt = conn
            .execute(
                "UPDATE automation_attempts
                 SET state = 'adopted'
                 WHERE run_id = ?1 AND state = 'dispatching'",
                [run_id],
            )
            .map_err(|error| format!("failed to restore cancelled retry attempt: {error}"))?;
        if restored_attempt != 1 {
            return Err("cancelled retry attempt changed before restoration".to_string());
        }
        let restored_run = conn
            .execute(
                "UPDATE automation_runs
                 SET session_id = NULL
                 WHERE id = ?1 AND occurrence_id = ?2 AND status = 'running'",
                rusqlite::params![run_id, occurrence_id],
            )
            .map_err(|error| format!("failed to restore cancelled retry run: {error}"))?;
        if restored_run != 1 {
            return Err("cancelled retry run changed before restoration".to_string());
        }
    }
    let restored_occurrence = conn
        .execute(
            "UPDATE automation_occurrences
             SET state = 'planned',
                 lease_owner = NULL,
                 lease_expires_at = NULL,
                 failure_reason = NULL,
                 updated_at = ?2
             WHERE id = ?1 AND state = 'claimed' AND lease_owner = 'daemon'",
            rusqlite::params![occurrence_id, now.millis_z()],
        )
        .map_err(|error| format!("failed to restore cancelled automation occurrence: {error}"))?;
    if restored_occurrence != 1 {
        return Err("cancelled automation occurrence changed before restoration".to_string());
    }
    Ok(())
}

pub(crate) fn recover_no_process_preownership_launches(
    coven_home: &Path,
    conn: &Connection,
    now: UtcTime,
) -> Result<usize, String> {
    let transaction = conn
        .unchecked_transaction()
        .map_err(|error| format!("failed to begin pre-ownership launch recovery: {error}"))?;
    let candidates: Vec<(String, String, String, String)> = {
        let mut statement = transaction
            .prepare(
                "SELECT r.id, r.session_id, r.occurrence_id, r.automation_id
                 FROM automation_runs AS r
                 JOIN sessions AS s ON s.id = r.session_id
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 WHERE r.status = 'running'
                   AND s.status = 'created'
                   AND o.state = 'claimed'
                   AND o.lease_owner = 'daemon'",
            )
            .map_err(|error| format!("failed to prepare pre-ownership launch recovery: {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .map_err(|error| format!("failed to query pre-ownership launches: {error}"))?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates.push(
                row.map_err(|error| format!("failed to read pre-ownership launch: {error}"))?,
            );
        }
        candidates
    };
    let retryable = candidates
        .into_iter()
        .filter(|(_, session_id, _, _)| {
            std::fs::read(containment_receipt_path(coven_home, session_id))
                .is_ok_and(|receipt| receipt == crate::pty_runner::CONTAINMENT_NO_PROCESS_RECEIPT)
        })
        .collect::<Vec<_>>();
    for (run_id, session_id, occurrence_id, automation_id) in &retryable {
        if !retry_proven_preownership_lease_expiry_in(
            &transaction,
            automation_id,
            occurrence_id,
            run_id,
            session_id,
            now,
        )? {
            restore_preownership_launch_for_retry_in(
                &transaction,
                occurrence_id,
                run_id,
                session_id,
                now,
            )?;
        }
    }
    transaction
        .commit()
        .map_err(|error| format!("failed to commit pre-ownership launch recovery: {error}"))?;
    Ok(retryable.len())
}

fn retry_proven_preownership_lease_expiry_in(
    conn: &Connection,
    automation_id: &str,
    occurrence_id: &str,
    run_id: &str,
    session_id: &str,
    now: UtcTime,
) -> Result<bool, String> {
    let legacy_without_snapshot_or_attempts: bool = conn
        .query_row(
            "SELECT definition_json IS NULL
                    AND NOT EXISTS (
                        SELECT 1 FROM automation_attempts WHERE run_id = automation_runs.id
                    )
             FROM automation_runs
             WHERE id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to inspect legacy automation run: {error}"))?;
    if legacy_without_snapshot_or_attempts {
        return Ok(false);
    }
    let Some(definition) =
        load_definition_for_occurrence_dispatch(conn, automation_id, occurrence_id)?
    else {
        return Ok(false);
    };
    let retries_lease_expiry = definition.retry.retries(RetryableClass::LeaseExpired);
    let authority_bound: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM automation_attempts
                WHERE run_id = ?1
                  AND state = 'dispatching'
                  AND authority_extension_json IS NOT NULL
            )",
            [run_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to inspect recovered attempt authority: {error}"))?;
    if !retries_lease_expiry && !authority_bound {
        return Ok(false);
    }
    let attempt_number: i64 = conn
        .query_row(
            "SELECT attempt_number
             FROM automation_attempts
             WHERE run_id = ?1 AND state = 'dispatching'
             ORDER BY attempt_number DESC
             LIMIT 1",
            [run_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to read expired automation attempt: {error}"))?;
    let attempt_number = u8::try_from(attempt_number)
        .map_err(|_| "expired attempt number exceeds supported range".to_string())?;
    let now_iso = now.millis_z();
    crate::store::update_session_terminal_if_active(conn, session_id, "failed", None, &now_iso)
        .map_err(|error| format!("failed to settle expired automation session: {error:#}"))?;
    let settled = conn
        .execute(
            "UPDATE automation_attempts
             SET state = 'failed',
                 failure_class = 'lease_expired',
                 state_reason = 'claim lease expired with proof that no process started',
                 settled_at = ?3
             WHERE run_id = ?1
               AND attempt_number = ?2
               AND state = 'dispatching'",
            rusqlite::params![run_id, i64::from(attempt_number), now_iso],
        )
        .map_err(|error| format!("failed to settle expired automation attempt: {error}"))?;
    if settled != 1 {
        return Err("expired automation attempt changed during recovery".to_string());
    }
    if retries_lease_expiry && attempt_number < definition.retry.max_attempts {
        let next_attempt_number = attempt_number + 1;
        let retry_at =
            retry_backoff_timing(&definition.retry, run_id, next_attempt_number, now).not_before;
        let retry_at_iso = retry_at.millis_z();
        conn.execute(
            "INSERT INTO automation_attempts
                (id, run_id, occurrence_id, attempt_number, adoption_key,
                 occurrence_fence_generation, dispatch_generation, state,
                 prior_attempt_number, prior_disposition, retry_classification,
                 not_before, opened_at)
             SELECT ?1, ?2, ?3, ?4, ?5, attempt, 0, 'adopted',
                    ?6, 'failed', 'automatic_retry', ?7, ?8
             FROM automation_occurrences
             WHERE id = ?3 AND state = 'claimed'",
            rusqlite::params![
                format!("attempt-{run_id}-{next_attempt_number}"),
                run_id,
                occurrence_id,
                i64::from(next_attempt_number),
                format!("automation:{run_id}:{next_attempt_number}"),
                i64::from(attempt_number),
                retry_at_iso,
                now_iso,
            ],
        )
        .map_err(|error| format!("failed to open lease-expiry retry attempt: {error}"))?;
        let replanned = conn
            .execute(
                "UPDATE automation_occurrences
                 SET state = 'planned',
                     lease_owner = NULL,
                     lease_expires_at = NULL,
                     failure_reason = 'claim lease expired with proof that no process started',
                     updated_at = ?2
                 WHERE id = ?1 AND state = 'claimed'",
                rusqlite::params![occurrence_id, now_iso],
            )
            .map_err(|error| format!("failed to replan expired automation occurrence: {error}"))?;
        if replanned != 1 {
            return Err("expired automation occurrence changed during recovery".to_string());
        }
        conn.execute(
            "UPDATE automation_runs SET session_id = NULL WHERE id = ?1 AND status = 'running'",
            [run_id],
        )
        .map_err(|error| format!("failed to release expired run session binding: {error}"))?;
        return Ok(true);
    }

    let reason = if retries_lease_expiry {
        "claim lease expired after all retry attempts were exhausted"
    } else {
        "claim lease expired after authority consumption with proof that no process started"
    };
    if retries_lease_expiry {
        record_retry_exhaustion(conn, automation_id, "lease_expired", reason, now)
            .map_err(|error| format!("failed to record lease retry exhaustion: {error:#}"))?;
    }
    if hold_failed_preownership_attempt_in(conn, run_id, occurrence_id, reason, now)? {
        return Ok(true);
    }
    if !settle_occurrence(conn, occurrence_id, "failed", Some(reason), now)? {
        return Err("failed to settle lease-exhausted occurrence".to_string());
    }
    if !record_run_finish(
        conn,
        run_id,
        RunFinish {
            status: "failed",
            exit_code: None,
            session_id: Some(session_id.to_string()),
            log_json: None,
            output_commit: None,
        },
        now,
    )
    .map_err(|error| format!("failed to settle lease-exhausted run: {error:#}"))?
    {
        return Err("failed to settle lease-exhausted run".to_string());
    }
    Ok(true)
}

fn ensure_dispatch_definition_pin(
    conn: &Connection,
    occurrence_id: &str,
    definition: &RoutineDefinition,
    existing_run_id: Option<&str>,
    authority: AutomationAuthorityMode<'_>,
) -> Result<(), String> {
    let (automation_id, automation_revision, occurrence_digest): (String, i64, Option<String>) =
        conn.query_row(
            "SELECT automation_id, automation_revision, definition_digest
             FROM automation_occurrences
             WHERE id = ?1",
            [occurrence_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|error| format!("failed to read occurrence definition pin: {error}"))?;
    if automation_id != definition.id {
        return Err(format!(
            "occurrence `{occurrence_id}` belongs to `{automation_id}`, not `{}`",
            definition.id
        ));
    }
    let Some(occurrence_digest) = occurrence_digest else {
        return Err(format!(
            "occurrence `{occurrence_id}` has unverifiable legacy definition history"
        ));
    };
    if let Some(run_id) = existing_run_id {
        let (run_automation_id, run_revision, run_digest, run_definition_json): (
            String,
            i64,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT automation_id, automation_revision, definition_digest, definition_json
                 FROM automation_runs
                 WHERE id = ?1 AND occurrence_id = ?2 AND status = 'running'",
                rusqlite::params![run_id, occurrence_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|error| format!("failed to read run definition pin: {error}"))?;
        if run_automation_id != automation_id
            || run_revision != automation_revision
            || run_digest.as_deref() != Some(occurrence_digest.as_str())
        {
            return Err(format!(
                "run `{run_id}` does not match occurrence `{occurrence_id}` definition pin"
            ));
        }
        let Some(run_definition_json) = run_definition_json else {
            return Err(format!(
                "run `{run_id}` has no durable definition snapshot for retry"
            ));
        };
        let snapshot_digest = super::contract::migration::definition_digest(&run_definition_json)
            .map_err(|error| {
            format!("failed to digest run `{run_id}` definition snapshot: {error:#}")
        })?;
        if snapshot_digest != occurrence_digest {
            return Err(format!(
                "run `{run_id}` definition snapshot does not match its pinned digest"
            ));
        }
        let snapshot: RoutineDefinition =
            serde_json::from_str(&run_definition_json).map_err(|error| {
                format!("run `{run_id}` definition snapshot is unreadable: {error}")
            })?;
        if snapshot != *definition {
            return Err(format!(
                "retry definition does not match run `{run_id}` snapshot"
            ));
        }
        return Ok(());
    }
    // A mission's internal definition is absent to every routine read: only
    // Runtime Authority, under the trusted adapter its submit grants,
    // dispatches it.
    let current = match authority {
        AutomationAuthorityMode::RuntimeAuthority(_) => {
            super::store::get_dispatch_definition(conn, &automation_id)
        }
        AutomationAuthorityMode::BaseV1 => super::store::get_definition(conn, &automation_id),
    };
    let Some(current) = current.map_err(|error| format!("{error:#}"))? else {
        return Err(format!(
            "routine `{automation_id}` vanished after occurrence fencing"
        ));
    };
    let current_revision =
        i64::try_from(current.revision).map_err(|_| "definition revision exceeds SQLite range")?;
    if current_revision != automation_revision
        || current.definition_digest.as_deref() != Some(occurrence_digest.as_str())
    {
        return Err(format!(
            "definition revision changed after occurrence fencing for `{automation_id}`"
        ));
    }
    let persisted_digest = super::contract::migration::definition_digest(&current.definition_json)
        .map_err(|error| format!("failed to digest stored routine `{automation_id}`: {error:#}"))?;
    if persisted_digest != occurrence_digest {
        return Err(format!(
            "stored definition digest changed after occurrence fencing for `{automation_id}`"
        ));
    }
    let persisted_definition: RoutineDefinition = serde_json::from_str(&current.definition_json)
        .map_err(|error| format!("stored routine `{automation_id}` is unreadable: {error}"))?;
    if persisted_definition != *definition {
        return Err(format!(
            "definition body changed after occurrence fencing for `{automation_id}`"
        ));
    }
    Ok(())
}

/// Runs a routine once, now: fences and claims an immediate occurrence,
/// durably links its session, and dispatches through the shared session-launch
/// path. A launch acknowledgement leaves the run in flight; a later
/// reconciliation pass settles terminal session evidence. A missing cwd fails
/// without guessing a project.
pub fn run_routine_now(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    definition: &RoutineDefinition,
    now: UtcTime,
) -> Result<RunOutcome, String> {
    if is_retry_quarantined(conn, &definition.id)
        .map_err(|error| format!("failed to inspect routine quarantine: {error:#}"))?
    {
        return Ok(RunOutcome {
            run_id: String::new(),
            status: "failed".to_string(),
            session_id: None,
            error: Some(
                "routine is quarantined after retry exhaustion; explicitly unquarantine it before running"
                    .to_string(),
            ),
        });
    }
    let Some(cwd) = definition
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    else {
        return Ok(RunOutcome {
            run_id: String::new(),
            status: "failed".to_string(),
            session_id: None,
            error: Some("routine has no cwd; add a cwd before running".to_string()),
        });
    };

    let occurrence_id = fresh_id("occ");
    if !insert_claimed_occurrence(conn, &occurrence_id, &definition.id, "manual", 60, now)? {
        return Ok(RunOutcome {
            run_id: String::new(),
            status: "failed".to_string(),
            session_id: None,
            error: Some("routine already has a nonterminal run; overlap is forbidden".to_string()),
        });
    }
    let _ = cwd;
    dispatch_manual_occurrence(conn, runtime, definition, &occurrence_id, now)
}

/// Dispatches a claimed manual occurrence through the scheduled path. A
/// dispatch that refuses before runtime ownership settles the occurrence
/// failed with its reason.
pub(crate) fn dispatch_manual_occurrence(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    definition: &RoutineDefinition,
    occurrence_id: &str,
    now: UtcTime,
) -> Result<RunOutcome, String> {
    let cwd = definition
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .ok_or_else(|| "routine has no cwd; add a cwd before running".to_string())?;
    let dispatch_now = UtcTime::now().max(now);
    match dispatch_occurrence(conn, runtime, definition, occurrence_id, cwd, dispatch_now) {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            if !settle_occurrence(conn, occurrence_id, "failed", Some(&error), dispatch_now)? {
                return Err(format!(
                    "{error}; manual occurrence changed before rejection settlement"
                ));
            }
            Err(error)
        }
    }
}

/// What a mission's occurrence records when its dispatch refused before
/// runtime ownership, so nothing was launched; a Runtime Authority refusal
/// follows it with its profile code.
pub(crate) const BEFORE_OWNERSHIP_REASON: &str = "dispatch failed before runtime ownership";

/// Dispatches a mission's claimed manual occurrence on `clock`, under Runtime
/// Authority, through the trusted adapter, whose grant is the mission's submit
/// (#857). The caller has already run the decision-free preflight. An adapter
/// refusal rolls back with the launch transaction, so it leaves no decision. A
/// dispatch that refuses before runtime ownership settles the occurrence
/// failed, recording a Runtime Authority refusal under its profile code and
/// any other reason only as a failure before ownership, as the daemon's
/// dispatch does. The refusal is settled when it happened, on `clock`.
pub(crate) fn dispatch_mission_occurrence(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    definition: &RoutineDefinition,
    occurrence_id: &str,
    clock: &mut dyn FnMut() -> UtcTime,
) -> Result<RunOutcome, String> {
    let error = match dispatch_mission_attempt(conn, runtime, definition, occurrence_id, clock) {
        Ok(outcome) => return Ok(outcome),
        Err(error) => error,
    };
    let recorded = if error.starts_with(AUTHORITY_REFUSAL_PREFIX) {
        format!("{BEFORE_OWNERSHIP_REASON}: {error}")
    } else {
        BEFORE_OWNERSHIP_REASON.to_owned()
    };
    if !settle_occurrence(conn, occurrence_id, "failed", Some(&recorded), clock())? {
        return Err(format!(
            "{error}; mission occurrence changed before rejection settlement"
        ));
    }
    Err(error)
}

fn dispatch_mission_attempt(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    definition: &RoutineDefinition,
    occurrence_id: &str,
    clock: &mut dyn FnMut() -> UtcTime,
) -> Result<RunOutcome, String> {
    let cwd = definition
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .ok_or_else(|| "mission has no project directory".to_string())?;
    let now = clock();
    let home = prepare_runtime_authority(conn, now)?;
    let trusted = super::trusted_authority::TrustedAuthority::new(conn, &home, now);
    let cancelled = || false;
    let mut control = DispatchControl {
        clock,
        cancelled: &cancelled,
        authority: AutomationAuthorityMode::RuntimeAuthority(&trusted),
        scheduler_fence: None,
    };
    match dispatch_occurrence_with_clock(
        conn,
        runtime,
        definition,
        occurrence_id,
        cwd,
        now,
        &mut control,
    )? {
        DispatchAttempt::Completed(outcome) => Ok(outcome),
        DispatchAttempt::Deferred => {
            Err("mission dispatch was deferred before runtime ownership".to_string())
        }
    }
}

/// Builds the shared SessionLaunch for a routine run. Every run — manual or
/// scheduled — dispatches through this exact launch shape.
pub fn build_session_launch(
    definition: &RoutineDefinition,
    cwd: &str,
) -> Result<SessionLaunch, String> {
    Ok(SessionLaunch {
        stream_text: false,
        id: fresh_id("session"),
        project_root: cwd.to_string(),
        cwd: cwd.to_string(),
        harness: definition.runtime.clone(),
        model: definition.model.clone(),
        launch_mode: HarnessLaunchMode::NonInteractive,
        launch_policy: None,
        prompt: definition.prompt.clone(),
        title: definition.name.clone(),
        conversation: None,
        conversation_id: None,
        familiar_id: definition.familiar_id.clone(),
        caller_familiar_id: None,
    })
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DispatchReport {
    pub dispatched: Vec<String>,
    pub failed: Vec<String>,
}

/// Dispatches the oldest bounded batch of claimed occurrences through the same
/// durable launch primitive as manual runs. Successful launch acknowledgements
/// remain nonterminal until session evidence is reconciled.
#[cfg(test)]
fn dispatch_claimed_occurrences(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    now: UtcTime,
) -> Result<DispatchReport, String> {
    dispatch_claimed_occurrences_with_clock(conn, runtime, now, UtcTime::now)
}

#[cfg(test)]
pub(crate) fn dispatch_claimed_occurrences_with_clock(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    now: UtcTime,
    clock: impl FnMut() -> UtcTime,
) -> Result<DispatchReport, String> {
    dispatch_claimed_occurrences_with_clock_and_cancel(conn, runtime, now, clock, || false)
}

pub(crate) fn dispatch_claimed_occurrences_with_clock_and_cancel(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    now: UtcTime,
    clock: impl FnMut() -> UtcTime,
    cancelled: impl Fn() -> bool,
) -> Result<DispatchReport, String> {
    dispatch_claimed_occurrences_inner(conn, runtime, now, clock, cancelled, None)
}

pub(crate) fn dispatch_claimed_occurrences_with_clock_and_cancel_and_scheduler(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    now: UtcTime,
    clock: impl FnMut() -> UtcTime,
    cancelled: impl Fn() -> bool,
    fence: &super::leadership::SchedulerFence,
) -> Result<DispatchReport, String> {
    if !fence
        .is_current(conn)
        .map_err(|error| format!("failed to verify automations scheduler fence: {error:#}"))?
    {
        return Err("automations scheduler fence is stale".to_string());
    }
    dispatch_claimed_occurrences_inner(conn, runtime, now, clock, cancelled, Some(fence))
}

fn dispatch_claimed_occurrences_inner(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    now: UtcTime,
    mut clock: impl FnMut() -> UtcTime,
    cancelled: impl Fn() -> bool,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> Result<DispatchReport, String> {
    let mut report = DispatchReport::default();
    match scheduler_fence {
        Some(fence) => {
            recover_expired_leases_with_scheduler_fence(conn, now, fence)?;
        }
        None => {
            recover_expired_leases(conn, now)?;
        }
    }
    let now_iso = now.millis_z();
    let batch_limit =
        i64::try_from(super::occurrences::SCHEDULER_PASS_BATCH_LIMIT).map_err(|error| {
            format!("automation dispatch batch limit exceeds SQLite range: {error}")
        })?;

    let claimed: Vec<(String, String)> = {
        let mut statement = conn
            .prepare(
                "SELECT o.id, o.automation_id FROM automation_occurrences AS o
                 WHERE o.state = 'claimed'
                   AND o.lease_owner = 'daemon'
                   AND o.lease_expires_at IS NOT NULL
                   AND o.lease_expires_at > ?1
                   AND (?2 IS NULL OR o.scheduler_generation = ?2)
                   AND (
                       NOT EXISTS (
                           SELECT 1 FROM automation_runs AS r
                           WHERE r.occurrence_id = o.id
                       )
                       OR EXISTS (
                           SELECT 1
                           FROM automation_runs AS r
                           JOIN automation_attempts AS a ON a.run_id = r.id
                           WHERE r.occurrence_id = o.id
                             AND r.status = 'running'
                             AND a.state = 'adopted'
                             AND a.not_before <= ?1
                       )
                   )
                 ORDER BY o.scheduled_for ASC
                 LIMIT ?3",
            )
            .map_err(|error| format!("failed to list claimed occurrences: {error}"))?;
        let rows = statement
            .query_map(
                rusqlite::params![
                    now_iso,
                    scheduler_fence.map(|fence| fence.generation()),
                    batch_limit
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| format!("failed to list claimed occurrences: {error}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|error| format!("failed to read claim: {error}"))?);
        }
        out
    };

    for (occurrence_id, automation_id) in claimed {
        if cancelled() {
            restore_unlaunched_daemon_claims_for_retry_inner(
                conn,
                clock().max(now),
                scheduler_fence,
            )?;
            break;
        }
        let check_now = clock().max(now);
        match scheduler_fence {
            Some(fence) => {
                recover_expired_leases_with_scheduler_fence(conn, check_now, fence)?;
            }
            None => {
                recover_expired_leases(conn, check_now)?;
            }
        }
        let dispatchable: bool = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1
                    FROM automation_occurrences AS occurrence
                    WHERE occurrence.id = ?1
                      AND occurrence.state = 'claimed'
                      AND occurrence.lease_owner = 'daemon'
                      AND occurrence.lease_expires_at IS NOT NULL
                      AND occurrence.lease_expires_at > ?2
                      AND (
                          ?3 IS NULL
                          OR (
                              occurrence.scheduler_generation = ?3
                              AND EXISTS (
                                  SELECT 1
                                  FROM automation_scheduler_authority
                                  WHERE id = 1
                                    AND owner_id = ?4
                                    AND generation = ?3
                              )
                          )
                      )
                )",
                rusqlite::params![
                    occurrence_id,
                    check_now.millis_z(),
                    scheduler_fence.map(|fence| fence.generation()),
                    scheduler_fence.map(|fence| fence.owner_id()),
                ],
                |row| row.get(0),
            )
            .map_err(|error| format!("failed to verify occurrence claim: {error}"))?;
        if !dispatchable {
            continue;
        }
        let definition =
            match load_definition_for_occurrence_dispatch(conn, &automation_id, &occurrence_id) {
                Ok(Some(definition)) => definition,
                Ok(None) => {
                    let reason = format!("routine `{automation_id}` vanished during dispatch");
                    settle_dispatch_occurrence(
                        conn,
                        &occurrence_id,
                        Some(&reason),
                        check_now,
                        scheduler_fence,
                    )?;
                    report.failed.push(reason);
                    continue;
                }
                Err(reason) => {
                    settle_dispatch_occurrence(
                        conn,
                        &occurrence_id,
                        Some(&reason),
                        check_now,
                        scheduler_fence,
                    )?;
                    report.failed.push(reason);
                    continue;
                }
            };

        let Some(cwd) = definition
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
        else {
            let reason = format!("{automation_id}: routine has no cwd; add a cwd before running");
            settle_dispatch_occurrence(
                conn,
                &occurrence_id,
                Some(&reason),
                check_now,
                scheduler_fence,
            )?;
            report.failed.push(reason);
            continue;
        };

        let dispatch_now = clock().max(check_now);
        if let Some(run_id) = expired_waiting_retry_run(conn, &occurrence_id, dispatch_now)? {
            settle_waiting_retry_timeout(
                conn,
                &run_id,
                &occurrence_id,
                dispatch_now,
                scheduler_fence,
            )?;
            report.failed.push(format!(
                "{automation_id}: automation retry wait exceeded run timeout"
            ));
            continue;
        }
        // A manual occurrence carries no owner grant of its own until
        // `occurrence.runNow.v1` (coven#857 slice 7), so a routine that
        // declares authority dispatches only on its schedule.
        if definition.authority.is_some() {
            let kind: String = conn
                .query_row(
                    "SELECT kind FROM automation_occurrences WHERE id = ?1",
                    [&occurrence_id],
                    |row| row.get(0),
                )
                .map_err(|error| format!("failed to read the occurrence kind: {error}"))?;
            if kind != "scheduled" {
                let reason = format!(
                    "{automation_id}: routine declares Runtime Authority, so it runs only on its schedule"
                );
                settle_dispatch_occurrence(
                    conn,
                    &occurrence_id,
                    Some(&reason),
                    dispatch_now,
                    scheduler_fence,
                )?;
                report.failed.push(reason);
                continue;
            }
        }
        // What the launch needs that no decision does, checked before the
        // launch transaction decides and consumes one, so a refusal here
        // burns none: a runtime that takes authority projections and can
        // launch the envelope the adapter would pin, with an admitted harness
        // version and the owner's key. A grant no envelope enforces is left
        // to the adapter, which refuses it before deciding too.
        if let Some(authority) = definition.authority.as_ref() {
            let capabilities: Vec<&str> =
                authority.capabilities.iter().map(String::as_str).collect();
            if let Some(envelope) =
                super::runtime_envelope::for_scoped_grant(&definition.runtime, &capabilities)
            {
                let preflight = if runtime.accepts_automation_authority_projection() {
                    runtime.preflight_authority_launch(&definition.runtime, envelope)
                } else {
                    Err(anyhow::anyhow!(
                        crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED
                    ))
                };
                if let Err(error) = preflight {
                    let reason = format!(
                        "{automation_id}: Runtime Authority launch preflight refused: {error:#}"
                    );
                    settle_dispatch_occurrence(
                        conn,
                        &occurrence_id,
                        Some(&reason),
                        dispatch_now,
                        scheduler_fence,
                    )?;
                    report.failed.push(reason);
                    continue;
                }
            }
        }
        // A routine that declares authority dispatches only under Runtime
        // Authority, through the trusted adapter, and never as an ordinary run.
        let authority_home = if definition.authority.is_some() {
            match prepare_runtime_authority(conn, dispatch_now) {
                Ok(home) => Some(home),
                Err(reason) => {
                    let reason = format!("{automation_id}: {reason}");
                    settle_dispatch_occurrence(
                        conn,
                        &occurrence_id,
                        Some(&reason),
                        dispatch_now,
                        scheduler_fence,
                    )?;
                    report.failed.push(reason);
                    continue;
                }
            }
        } else {
            None
        };
        let trusted = authority_home
            .as_deref()
            .map(|home| super::trusted_authority::TrustedAuthority::new(conn, home, dispatch_now));
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: trusted
                .as_ref()
                .map_or(AutomationAuthorityMode::BaseV1, |trusted| {
                    AutomationAuthorityMode::RuntimeAuthority(trusted)
                }),
            scheduler_fence,
        };
        match dispatch_occurrence_with_clock(
            conn,
            runtime,
            &definition,
            &occurrence_id,
            cwd,
            dispatch_now,
            &mut control,
        ) {
            Ok(DispatchAttempt::Completed(outcome))
                if outcome.status == "running" && outcome.session_id.is_some() =>
            {
                report.dispatched.push(outcome.run_id);
            }
            Ok(DispatchAttempt::Completed(outcome)) if outcome.status == "retry_scheduled" => {}
            Ok(DispatchAttempt::Completed(outcome)) => {
                report.failed.push(format!(
                    "{automation_id}: {}",
                    outcome
                        .error
                        .unwrap_or_else(|| "launch did not enter running state".to_string())
                ));
            }
            Ok(DispatchAttempt::Deferred) => {
                restore_unlaunched_daemon_claims_for_retry_inner(
                    conn,
                    clock().max(dispatch_now),
                    scheduler_fence,
                )?;
                break;
            }
            Err(reason) => {
                // A Runtime Authority refusal names only its profile code,
                // so it is recorded; any other reason stays in the report.
                let recorded = if reason.starts_with(AUTHORITY_REFUSAL_PREFIX) {
                    format!("dispatch failed before runtime ownership: {reason}")
                } else {
                    "dispatch failed before runtime ownership".to_owned()
                };
                settle_dispatch_occurrence(
                    conn,
                    &occurrence_id,
                    Some(&recorded),
                    dispatch_now,
                    scheduler_fence,
                )?;
                report.failed.push(format!("{automation_id}: {reason}"));
            }
        }
    }

    Ok(report)
}

fn settle_dispatch_occurrence(
    conn: &Connection,
    occurrence_id: &str,
    failure_reason: Option<&str>,
    now: UtcTime,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> Result<bool, String> {
    let Some(fence) = scheduler_fence else {
        return settle_occurrence(conn, occurrence_id, "failed", failure_reason, now);
    };
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("failed to begin fenced occurrence settlement: {error}"))?;
    require_current_scheduler_fence(&transaction, occurrence_id, fence)?;
    let settled = settle_occurrence(&transaction, occurrence_id, "failed", failure_reason, now)?;
    transaction
        .commit()
        .map_err(|error| format!("failed to commit fenced occurrence settlement: {error}"))?;
    Ok(settled)
}

fn require_current_scheduler_fence(
    conn: &Connection,
    occurrence_id: &str,
    fence: &super::leadership::SchedulerFence,
) -> Result<(), String> {
    let current: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM automation_scheduler_authority AS authority
                JOIN automation_occurrences AS occurrence
                  ON occurrence.id = ?3
                WHERE authority.id = 1
                  AND authority.owner_id = ?1
                  AND authority.generation = ?2
                  AND occurrence.scheduler_generation = ?2
            )",
            rusqlite::params![fence.owner_id(), fence.generation(), occurrence_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to verify automations scheduler fence: {error}"))?;
    if !current {
        return Err("automations scheduler fence is stale".to_string());
    }
    Ok(())
}

pub(crate) fn restore_unlaunched_daemon_claims_for_retry(
    conn: &Connection,
    now: UtcTime,
) -> Result<usize, String> {
    restore_unlaunched_daemon_claims_for_retry_inner(conn, now, None)
}

fn restore_unlaunched_daemon_claims_for_retry_inner(
    conn: &Connection,
    now: UtcTime,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> Result<usize, String> {
    let restored = conn
        .execute(
            "UPDATE automation_occurrences
         SET state = 'planned',
             lease_owner = NULL,
             lease_expires_at = NULL,
             failure_reason = NULL,
             updated_at = ?1
         WHERE state = 'claimed'
           AND lease_owner = 'daemon'
           AND (
               ?2 IS NULL
               OR (
                   scheduler_generation = ?2
                   AND EXISTS (
                       SELECT 1
                       FROM automation_scheduler_authority
                       WHERE id = 1 AND owner_id = ?3 AND generation = ?2
                   )
               )
           )
           AND (
               NOT EXISTS (
                   SELECT 1 FROM automation_runs
                   WHERE automation_runs.occurrence_id = automation_occurrences.id
               )
               OR EXISTS (
                   SELECT 1
                   FROM automation_runs AS retry_run
                   JOIN automation_attempts AS retry_attempt
                     ON retry_attempt.run_id = retry_run.id
                   WHERE retry_run.occurrence_id = automation_occurrences.id
                     AND retry_run.status = 'running'
                     AND retry_run.session_id IS NULL
                     AND retry_attempt.state = 'adopted'
               )
           )",
            rusqlite::params![
                now.millis_z(),
                scheduler_fence.map(|fence| fence.generation()),
                scheduler_fence.map(|fence| fence.owner_id()),
            ],
        )
        .map_err(|error| format!("failed to restore unlaunched daemon claims: {error}"))?;
    if restored == 0 {
        if let Some(fence) = scheduler_fence {
            if !fence.is_current(conn).map_err(|error| {
                format!("failed to verify automations scheduler fence: {error:#}")
            })? {
                return Err("automations scheduler fence is stale".to_string());
            }
        }
    }
    Ok(restored)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SettlementReport {
    pub succeeded: usize,
    pub failed: usize,
    pub cancelled: usize,
    /// Runs left unsettled this pass because their stored stop lease cannot
    /// be read (coven#1514). The rest of the pass still settles.
    pub skipped: Vec<String>,
}

/// Requests strict termination for an abandoned pre-publication launch once
/// its claim lease expires. Lease age selects work for recovery but never
/// proves process death; failed termination therefore remains nonterminal.
pub fn recover_abandoned_launches(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    now: UtcTime,
) -> Result<Vec<String>, String> {
    let now_iso = now.millis_z();
    let candidates: Vec<(String, String)> = {
        let mut statement = conn
            .prepare(
                "SELECT r.id, r.session_id
                 FROM automation_runs AS r
                 JOIN sessions AS s ON s.id = r.session_id
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 WHERE r.status = 'running'
                   AND s.status = 'created'
                   AND o.state = 'claimed'
                   AND o.lease_expires_at IS NOT NULL
                   AND o.lease_expires_at <= ?1
                   AND (r.timeout_at IS NULL OR r.timeout_at > ?1)",
            )
            .map_err(|error| format!("failed to prepare abandoned automation recovery: {error}"))?;
        let rows = statement
            .query_map(rusqlite::params![now_iso], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(|error| format!("failed to query abandoned automation launches: {error}"))?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates
                .push(row.map_err(|error| format!("failed to read abandoned launch: {error}"))?);
        }
        candidates
    };

    let mut failures = Vec::new();
    for (run_id, session_id) in candidates {
        match claim_stop_fence(conn, &run_id, &session_id, "recovery", None, None, now)? {
            StopFenceClaim::Acquired => {}
            StopFenceClaim::InProgress | StopFenceClaim::Conflict => continue,
            StopFenceClaim::UnreadableLease(reason) => {
                failures.push(format!("abandoned launch recovery skipped: {reason}"));
                continue;
            }
            StopFenceClaim::UnknownOutcome => {
                mark_unconfirmed_stop_for_recovery(
                    conn,
                    &run_id,
                    "abandoned launch stop outcome was not durably recorded",
                    now,
                )?;
                failures.push(format!(
                    "abandoned automation run `{run_id}` has an unknown prior stop outcome for session `{session_id}`"
                ));
                continue;
            }
        }
        if let Err(error) = runtime.kill_session(&session_id) {
            mark_unconfirmed_stop_for_recovery(
                conn,
                &run_id,
                "abandoned launch stop was not confirmed",
                now,
            )?;
            failures.push(format!(
                "abandoned automation run `{run_id}` has unproven session `{session_id}` termination: {error:#}"
            ));
            continue;
        }
        crate::store::update_session_terminal_if_active(
            conn,
            &session_id,
            "killed",
            None,
            &now_iso,
        )
        .map_err(|error| {
            format!("failed to persist abandoned session `{session_id}` termination: {error:#}")
        })?;
        conn.execute(
            "DELETE FROM automation_stop_fences
             WHERE run_id = ?1 AND session_id = ?2 AND owner = 'recovery'",
            rusqlite::params![run_id, session_id],
        )
        .map_err(|error| format!("failed to release abandoned launch stop ownership: {error}"))?;
    }
    Ok(failures)
}

/// Requests termination for runs that exceeded their definition's wall-clock
/// budget. A successful strict kill is persisted as terminal session evidence;
/// an unproven kill remains running and is returned for daemon diagnostics.
fn expired_waiting_retry_run(
    conn: &Connection,
    occurrence_id: &str,
    now: UtcTime,
) -> Result<Option<String>, String> {
    let candidate = conn
        .query_row(
            "SELECT r.id, r.timeout_at
             FROM automation_runs AS r
             JOIN automation_attempts AS a ON a.run_id = r.id
             WHERE r.occurrence_id = ?1
               AND r.status = 'running'
               AND r.session_id IS NULL
               AND r.timeout_at IS NOT NULL
               AND a.state = 'adopted'",
            [occurrence_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|error| format!("failed to inspect waiting retry deadline: {error}"))?;
    let Some((run_id, timeout_at)) = candidate else {
        return Ok(None);
    };
    let timeout_at = crate::timestamp::parse_rfc3339(&timeout_at)
        .map_err(|error| format!("run `{run_id}` has invalid timeout_at: {error}"))?;
    Ok((timeout_at <= now).then_some(run_id))
}

fn settle_waiting_retry_timeout(
    conn: &Connection,
    run_id: &str,
    occurrence_id: &str,
    now: UtcTime,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> Result<(), String> {
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| format!("failed to begin retry timeout settlement: {error}"))?;
    if let Some(fence) = scheduler_fence {
        require_current_scheduler_fence(&transaction, occurrence_id, fence)?;
    }
    settle_waiting_retry_timeout_in(&transaction, run_id, occurrence_id, now)?;
    transaction
        .commit()
        .map_err(|error| format!("failed to commit retry timeout settlement: {error}"))
}

pub(super) fn settle_waiting_retry_timeout_in(
    conn: &Connection,
    run_id: &str,
    occurrence_id: &str,
    now: UtcTime,
) -> Result<(), String> {
    let now_iso = now.millis_z();
    let reason = "automation retry wait exceeded run timeout";
    let settled_attempt = conn
        .execute(
            "UPDATE automation_attempts
             SET state = 'timed_out',
                 failure_class = 'timeout',
                 state_reason = ?2,
                 settled_at = ?3
             WHERE run_id = ?1 AND state = 'adopted'",
            rusqlite::params![run_id, reason, now_iso],
        )
        .map_err(|error| format!("failed to settle timed-out retry attempt: {error}"))?;
    if settled_attempt != 1 {
        return Err(format!(
            "automation run `{run_id}` has no single waiting retry attempt to time out"
        ));
    }
    let settled_occurrence = conn
        .execute(
            "UPDATE automation_occurrences
             SET state = 'failed',
                 failure_reason = ?2,
                 lease_owner = NULL,
                 lease_expires_at = NULL,
                 updated_at = ?3
             WHERE id = ?1 AND state IN ('planned', 'claimed')",
            rusqlite::params![occurrence_id, reason, now_iso],
        )
        .map_err(|error| format!("failed to settle timed-out retry occurrence: {error}"))?;
    if settled_occurrence != 1 {
        return Err(format!(
            "automation occurrence `{occurrence_id}` changed during retry timeout settlement"
        ));
    }
    if !record_run_finish(
        conn,
        run_id,
        RunFinish {
            status: "failed",
            exit_code: None,
            session_id: None,
            log_json: None,
            output_commit: None,
        },
        now,
    )
    .map_err(|error| format!("failed to settle timed-out retry run: {error:#}"))?
    {
        return Err(format!(
            "automation run `{run_id}` changed during retry timeout settlement"
        ));
    }
    Ok(())
}

pub fn enforce_run_timeouts(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    now: UtcTime,
) -> Result<Vec<String>, String> {
    enforce_run_timeouts_with_observer(conn, runtime, now, |_| {})
}

pub(crate) fn enforce_run_timeouts_with_observer(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    now: UtcTime,
    mut observe_candidate: impl FnMut(&str),
) -> Result<Vec<String>, String> {
    let waiting_candidates: Vec<(String, String)> = {
        let mut statement = conn
            .prepare(
                "SELECT r.id, r.occurrence_id, r.timeout_at
                 FROM automation_runs AS r
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.status = 'running'
                   AND r.session_id IS NULL
                   AND r.timeout_at IS NOT NULL
                   AND a.state = 'adopted'",
            )
            .map_err(|error| format!("failed to prepare retry timeout query: {error}"))?;
        let mapped = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|error| format!("failed to query retry timeouts: {error}"))?;
        let mut candidates = Vec::new();
        for row in mapped {
            let (run_id, occurrence_id, timeout_at) =
                row.map_err(|error| format!("failed to read retry timeout row: {error}"))?;
            let timeout_at = crate::timestamp::parse_rfc3339(&timeout_at)
                .map_err(|error| format!("run `{run_id}` has invalid timeout_at: {error}"))?;
            if timeout_at <= now {
                candidates.push((run_id, occurrence_id));
            }
        }
        candidates
    };
    for (run_id, occurrence_id) in waiting_candidates {
        settle_waiting_retry_timeout(conn, &run_id, &occurrence_id, now, None)?;
    }

    let candidates: Vec<(String, String, String)> = {
        let mut statement = conn
            .prepare(
                "SELECT r.id, r.session_id, r.timeout_at, r.automation_id
                 FROM automation_runs AS r
                 JOIN sessions AS s ON s.id = r.session_id
                 JOIN automation_attempts AS a
                   ON a.run_id = r.id
                  AND (
                      a.session_id = r.session_id
                      OR (a.state = 'dispatching' AND a.session_id IS NULL)
                  )
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 WHERE r.status = 'running'
                   AND s.status IN ('created', 'running', 'orphaned')
                   AND a.state IN ('dispatching', 'started', 'observing')
                   AND o.state IN ('claimed', 'running')
                   AND r.timeout_at IS NOT NULL",
            )
            .map_err(|error| format!("failed to prepare automation timeout query: {error}"))?;
        let mapped = statement
            .query_map([], |row| {
                let run_id: String = row.get(0)?;
                let session_id: String = row.get(1)?;
                let timeout_at: String = row.get(2)?;
                let automation_id: String = row.get(3)?;
                Ok((run_id, session_id, timeout_at, automation_id))
            })
            .map_err(|error| format!("failed to query automation timeouts: {error}"))?;
        let mut candidates = Vec::new();
        for row in mapped {
            let (run_id, session_id, timeout_at, automation_id) =
                row.map_err(|error| format!("failed to read automation timeout row: {error}"))?;
            let timeout_at = crate::timestamp::parse_rfc3339(&timeout_at)
                .map_err(|error| format!("run `{run_id}` has invalid timeout_at: {error}"))?;
            if timeout_at <= now {
                candidates.push((run_id, session_id, automation_id));
            }
        }
        candidates
    };

    let mut failures = Vec::new();
    for (run_id, session_id, definition_name) in candidates {
        observe_candidate(&run_id);
        if let Some(failure) =
            enforce_timeout_candidate(conn, runtime, &run_id, &session_id, &definition_name, now)?
        {
            failures.push(failure);
        }
    }
    Ok(failures)
}

pub(crate) fn enforce_run_timeout(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    run_id: &str,
    now: UtcTime,
) -> Result<Option<String>, String> {
    let candidate = conn
        .query_row(
            "SELECT r.session_id, r.timeout_at, r.automation_id
             FROM automation_runs AS r
             JOIN sessions AS s ON s.id = r.session_id
             JOIN automation_attempts AS a
               ON a.run_id = r.id
              AND (
                  a.session_id = r.session_id
                  OR (a.state = 'dispatching' AND a.session_id IS NULL)
              )
             JOIN automation_occurrences AS o ON o.id = r.occurrence_id
             WHERE r.id = ?1
               AND r.status = 'running'
               AND s.status IN ('created', 'running', 'orphaned')
               AND a.state IN ('dispatching', 'started', 'observing')
               AND o.state IN ('claimed', 'running')
               AND r.timeout_at IS NOT NULL",
            [run_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("failed to query exact automation timeout: {error}"))?;
    let Some((session_id, timeout_at, automation_id)) = candidate else {
        return Ok(None);
    };
    let timeout_at = crate::timestamp::parse_rfc3339(&timeout_at)
        .map_err(|error| format!("run `{run_id}` has invalid timeout_at: {error}"))?;
    if timeout_at > now {
        return Ok(None);
    }
    enforce_timeout_candidate(conn, runtime, run_id, &session_id, &automation_id, now)
}

fn enforce_timeout_candidate(
    conn: &Connection,
    runtime: &dyn SessionRuntime,
    run_id: &str,
    session_id: &str,
    automation_id: &str,
    now: UtcTime,
) -> Result<Option<String>, String> {
    match claim_stop_fence(conn, run_id, session_id, "timeout", None, None, now)? {
        StopFenceClaim::Acquired => {}
        StopFenceClaim::InProgress | StopFenceClaim::Conflict => return Ok(None),
        StopFenceClaim::UnreadableLease(reason) => {
            return Ok(Some(format!(
                "automation `{automation_id}` timeout enforcement skipped: {reason}"
            )));
        }
        StopFenceClaim::UnknownOutcome => {
            mark_unconfirmed_stop_for_recovery(
                conn,
                run_id,
                "prior timeout stop outcome was not durably recorded",
                now,
            )?;
            return Ok(Some(format!(
                "automation `{automation_id}` run `{run_id}` has an unknown prior timeout stop outcome for session `{session_id}`"
            )));
        }
    }
    if let Err(error) = runtime.kill_session(session_id) {
        mark_unconfirmed_stop_for_recovery(conn, run_id, "timeout stop was not confirmed", now)?;
        return Ok(Some(format!(
            "automation `{automation_id}` run `{run_id}` exceeded its timeout, but session `{session_id}` termination is unproven: {error:#}"
        )));
    }
    settle_confirmed_stop(conn, run_id, session_id, ConfirmedStop::TimedOut, now)?;
    Ok(None)
}

pub(crate) enum ConfirmedStop {
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfirmedStopSettlement {
    LostRace,
    Settled,
    RecoveryRequired,
}

pub(crate) enum StopFenceClaim {
    Acquired,
    InProgress,
    UnknownOutcome,
    Conflict,
    /// The run's stored stop lease cannot be read. Only a damaged store
    /// reaches this; callers skip that one run rather than abort the pass
    /// (coven#1514), and `automations doctor` counts the row.
    UnreadableLease(String),
}

/// Retains the exact stored spelling for the stop claim's guarded update.
struct StopFenceLease {
    stored: String,
    expires_at: UtcTime,
}

/// Parse raw SQLite text before any UTF-8 conversion can fail the row read.
fn parse_stop_fence_lease(
    run_id: &str,
    lease: rusqlite::types::ValueRef<'_>,
) -> Result<StopFenceLease, String> {
    let rusqlite::types::ValueRef::Text(lease) = lease else {
        return Err(format!(
            "run `{run_id}` has an unreadable stop lease: execution_expires_at is not text"
        ));
    };
    let lease = std::str::from_utf8(lease).map_err(|_| {
        format!("run `{run_id}` has an unreadable stop lease: execution_expires_at is not UTF-8")
    })?;
    crate::timestamp::parse_rfc3339(lease)
        .map(|expires_at| StopFenceLease {
            stored: lease.to_owned(),
            expires_at,
        })
        .map_err(|error| format!("run `{run_id}` has an unreadable stop lease: {error}"))
}

pub(crate) fn claim_stop_fence(
    conn: &Connection,
    run_id: &str,
    session_id: &str,
    owner: &str,
    operation_key: Option<&str>,
    cancellation_execution_expires_at: Option<&str>,
    now: UtcTime,
) -> Result<StopFenceClaim, String> {
    let transaction = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|error| format!("failed to begin automation stop reservation: {error}"))?;
    let acquired_at = now.millis_z();
    let execution_expires_at = (now + jiff::SignedDuration::from_secs(30)).millis_z();
    let inserted = transaction
        .execute(
            "INSERT INTO automation_stop_fences (
                run_id, session_id, owner, operation_key, acquired_at, execution_expires_at
             )
             SELECT r.id, r.session_id, ?3, ?4, ?5, ?6
             FROM automation_runs AS r
             JOIN sessions AS s ON s.id = r.session_id
             JOIN automation_attempts AS a
               ON a.run_id = r.id
              AND (
                  a.session_id = r.session_id
                  OR (a.state = 'dispatching' AND a.session_id IS NULL)
              )
             JOIN automation_occurrences AS o ON o.id = r.occurrence_id
             WHERE r.id = ?1
               AND r.session_id = ?2
               AND r.status = 'running'
               AND s.status IN ('created', 'running', 'orphaned')
               AND a.state IN ('dispatching', 'started', 'observing')
               AND o.state IN ('claimed', 'running')
               AND (
                   (
                       ?3 = 'cancellation'
                       AND EXISTS (
                           SELECT 1
                           FROM automation_cancellations AS c
                           WHERE c.run_id = r.id
                             AND c.session_id = r.session_id
                             AND c.adoption_key = ?4
                             AND c.state = 'requested'
                             AND c.execution_expires_at = ?7
                             AND c.execution_expires_at > ?8
                             AND (r.timeout_at IS NULL OR r.timeout_at > ?8)
                       )
                   )
                   OR (
                       ?3 != 'cancellation'
                       AND NOT EXISTS (
                           SELECT 1
                           FROM automation_cancellations AS c
                           WHERE c.run_id = r.id
                             AND c.state IN ('requested', 'stopping')
                       )
                   )
               )
             ON CONFLICT(run_id) DO NOTHING",
            rusqlite::params![
                run_id,
                session_id,
                owner,
                operation_key,
                acquired_at,
                execution_expires_at,
                cancellation_execution_expires_at,
                acquired_at,
            ],
        )
        .map_err(|error| format!("failed to reserve automation stop ownership: {error}"))?;
    if inserted == 1 {
        if owner == "cancellation" {
            let transitioned = transaction
                .execute(
                    "UPDATE automation_cancellations
                     SET state = 'stopping'
                     WHERE adoption_key = ?1
                       AND run_id = ?2
                       AND session_id = ?3
                       AND state = 'requested'
                       AND execution_expires_at = ?4
                       AND execution_expires_at > ?5",
                    rusqlite::params![
                        operation_key,
                        run_id,
                        session_id,
                        cancellation_execution_expires_at,
                        acquired_at
                    ],
                )
                .map_err(|error| {
                    format!("failed to persist cancellation stop ownership: {error}")
                })?;
            if transitioned != 1 {
                transaction.rollback().map_err(|error| {
                    format!("failed to roll back stale cancellation stop ownership: {error}")
                })?;
                return Ok(StopFenceClaim::Conflict);
            }
        }
        transaction
            .commit()
            .map_err(|error| format!("failed to commit automation stop ownership: {error}"))?;
        return Ok(StopFenceClaim::Acquired);
    }

    let existing = transaction
        .query_row(
            "SELECT session_id, owner, operation_key, execution_expires_at
             FROM automation_stop_fences WHERE run_id = ?1",
            [run_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    parse_stop_fence_lease(run_id, row.get_ref(3)?),
                ))
            },
        )
        .optional()
        .map_err(|error| format!("failed to inspect automation stop ownership: {error}"))?;
    let Some((existing_session, existing_owner, existing_key, expires_at)) = existing else {
        transaction.commit().map_err(|error| {
            format!("failed to close automation stop ownership lookup: {error}")
        })?;
        return Ok(StopFenceClaim::Conflict);
    };
    if existing_session != session_id
        || existing_owner != owner
        || existing_key.as_deref() != operation_key
    {
        transaction.commit().map_err(|error| {
            format!("failed to close automation stop ownership conflict: {error}")
        })?;
        return Ok(StopFenceClaim::Conflict);
    }
    let parsed_expires_at = match expires_at {
        Ok(parsed) => parsed,
        Err(reason) => {
            transaction.commit().map_err(|error| {
                format!("failed to close automation stop ownership lookup: {error}")
            })?;
            return Ok(StopFenceClaim::UnreadableLease(reason));
        }
    };
    if parsed_expires_at.expires_at <= now {
        let reclaimed = transaction
            .execute(
                "UPDATE automation_stop_fences
                 SET execution_expires_at = ?2
                 WHERE run_id = ?1 AND execution_expires_at = ?3",
                rusqlite::params![run_id, execution_expires_at, parsed_expires_at.stored],
            )
            .map_err(|error| format!("failed to reclaim automation stop recovery: {error}"))?;
        transaction
            .commit()
            .map_err(|error| format!("failed to commit automation stop recovery: {error}"))?;
        if reclaimed == 1 {
            Ok(StopFenceClaim::UnknownOutcome)
        } else {
            Ok(StopFenceClaim::InProgress)
        }
    } else {
        transaction.commit().map_err(|error| {
            format!("failed to close automation stop ownership lookup: {error}")
        })?;
        Ok(StopFenceClaim::InProgress)
    }
}

pub(crate) fn settle_confirmed_stop(
    conn: &Connection,
    run_id: &str,
    session_id: &str,
    disposition: ConfirmedStop,
    now: UtcTime,
) -> Result<ConfirmedStopSettlement, String> {
    let (session_status, aggregate_state, attempt_state, failure_class, state_reason, exit_code) =
        match disposition {
            ConfirmedStop::Cancelled => (
                "cancelled",
                "cancelled",
                "cancelled",
                "cancelled",
                "automation run cancelled by operator",
                None,
            ),
            ConfirmedStop::TimedOut => (
                "killed",
                "failed",
                "timed_out",
                "timeout",
                "automation run timed out",
                None,
            ),
        };
    let observed = match disposition {
        ConfirmedStop::Cancelled => TerminalOutcome::Cancelled,
        ConfirmedStop::TimedOut => TerminalOutcome::TimedOut,
    };
    let transaction = conn
        .unchecked_transaction()
        .map_err(|error| format!("failed to begin automation stop settlement: {error}"))?;
    let now_iso = now.millis_z();
    if !crate::store::update_session_terminal_if_active(
        &transaction,
        session_id,
        session_status,
        exit_code.and_then(|code| i32::try_from(code).ok()),
        &now_iso,
    )
    .map_err(|error| format!("failed to settle automation session `{session_id}`: {error:#}"))?
    {
        let lifecycle = transaction
            .query_row(
                "SELECT r.authority_profile, r.occurrence_id, r.status, s.status,
                        (
                            SELECT a.state
                            FROM automation_attempts AS a
                            WHERE a.run_id = r.id
                              AND (
                                  a.session_id = r.session_id
                                  OR (a.state = 'dispatching' AND a.session_id IS NULL)
                              )
                            ORDER BY a.attempt_number DESC
                            LIMIT 1
                        )
                 FROM automation_runs AS r
                 JOIN sessions AS s ON s.id = r.session_id
                 WHERE r.id = ?1 AND r.session_id = ?2",
                rusqlite::params![run_id, session_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| {
                format!("failed to inspect losing automation stop settlement: {error}")
            })?;
        let recovery_occurrence = match lifecycle {
            None => Err(format!(
                "automation run `{run_id}` changed before stop settlement completed"
            )),
            Some((
                authority_profile,
                occurrence_id,
                run_status,
                current_session_status,
                attempt_state,
            )) => {
                let terminal_session = matches!(
                    current_session_status.as_str(),
                    "completed" | "failed" | "cancelled" | "killed" | "idle"
                );
                if !terminal_session {
                    Err(format!(
                        "automation session `{session_id}` changed to an unexpected nonterminal state"
                    ))
                } else if authority_profile.as_deref() != Some(AUTHORITY_PROFILE) {
                    Ok(None)
                } else {
                    let authoritative_run_settled = matches!(
                        run_status.as_str(),
                        "succeeded" | "failed" | "cancelled" | "timed_out"
                    );
                    let authoritative_attempt_settled =
                        attempt_state.as_deref().is_some_and(|state| {
                            matches!(state, "succeeded" | "failed" | "cancelled" | "timed_out")
                        });
                    if authoritative_run_settled || authoritative_attempt_settled {
                        Ok(None)
                    } else if run_status == "running"
                        && attempt_state.as_deref().is_some_and(|state| {
                            matches!(state, "dispatching" | "started" | "observing" | "ambiguous")
                        })
                    {
                        occurrence_id
                            .ok_or_else(|| {
                                format!("running automation run `{run_id}` has no occurrence")
                            })
                            .map(Some)
                    } else {
                        Err(format!(
                            "Runtime Authority run `{run_id}` has no unresolved lifecycle to hold"
                        ))
                    }
                }
            }
        };
        match recovery_occurrence {
            Ok(Some(occurrence_id)) => {
                hold_runtime_authority_terminal_settlement_in(
                    &transaction,
                    run_id,
                    &occurrence_id,
                    RUNTIME_TERMINAL_EVIDENCE_REQUIRED_REASON,
                    now,
                )?;
                transaction
                    .execute(
                        "DELETE FROM automation_stop_fences
                         WHERE run_id = ?1 AND session_id = ?2",
                        rusqlite::params![run_id, session_id],
                    )
                    .map_err(|error| {
                        format!("failed to release automation stop ownership: {error}")
                    })?;
                transaction.commit().map_err(|error| {
                    format!("failed to commit Runtime Authority stop hold: {error}")
                })?;
                return Ok(ConfirmedStopSettlement::RecoveryRequired);
            }
            Ok(None) => {
                // The runtime acknowledged this stop, but terminal evidence won
                // the race. Release this session's fence so that evidence can
                // settle normally; do not rewrite its terminal disposition.
                transaction
                    .execute(
                        "DELETE FROM automation_stop_fences
                         WHERE run_id = ?1 AND session_id = ?2",
                        rusqlite::params![run_id, session_id],
                    )
                    .map_err(|error| format!("failed to release losing stop ownership: {error}"))?;
                transaction
                    .commit()
                    .map_err(|error| format!("failed to commit losing stop settlement: {error}"))?;
                return Ok(ConfirmedStopSettlement::LostRace);
            }
            Err(error) => {
                transaction.rollback().map_err(|rollback_error| {
                    format!("failed to roll back invalid stop settlement: {rollback_error}")
                })?;
                return Err(error);
            }
        }
    }

    let (authority_profile, occurrence_id): (Option<String>, String) = transaction
        .query_row(
            "SELECT authority_profile, occurrence_id
             FROM automation_runs
             WHERE id = ?1 AND session_id = ?2 AND status = 'running'",
            rusqlite::params![run_id, session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| format!("failed to read stopped run authority profile: {error}"))?
        .ok_or_else(|| {
            format!("automation run `{run_id}` changed before stop settlement completed")
        })?;
    if authority_profile.as_deref() == Some(AUTHORITY_PROFILE) {
        // The observation commits with the stop. The run is held either way:
        // only the evidence consumer settles a Runtime Authority run.
        super::terminal_observer::record(&transaction, session_id, observed, now);
        hold_runtime_authority_terminal_settlement_in(
            &transaction,
            run_id,
            &occurrence_id,
            RUNTIME_TERMINAL_EVIDENCE_REQUIRED_REASON,
            now,
        )?;
        transaction
            .execute(
                "DELETE FROM automation_stop_fences
                 WHERE run_id = ?1 AND session_id = ?2",
                rusqlite::params![run_id, session_id],
            )
            .map_err(|error| format!("failed to release automation stop ownership: {error}"))?;
        transaction
            .commit()
            .map_err(|error| format!("failed to commit Runtime Authority stop hold: {error}"))?;
        return Ok(ConfirmedStopSettlement::RecoveryRequired);
    }

    let attempt_changed = transaction
        .execute(
            "UPDATE automation_attempts
             SET state = ?2,
                 failure_class = ?3,
                 state_reason = ?4,
                 settled_at = ?5,
                 session_id = COALESCE(session_id, ?6)
             WHERE run_id = ?1
               AND state IN ('dispatching', 'started', 'observing')
               AND (
                   session_id = ?6
                   OR (state = 'dispatching' AND session_id IS NULL)
               )",
            rusqlite::params![
                run_id,
                attempt_state,
                failure_class,
                state_reason,
                now_iso,
                session_id
            ],
        )
        .map_err(|error| format!("failed to settle stopped automation attempt: {error}"))?;
    if attempt_changed != 1 {
        transaction
            .rollback()
            .map_err(|error| format!("failed to roll back incomplete stop settlement: {error}"))?;
        return Err(format!(
            "automation run `{run_id}` no longer has exactly one active attempt for session `{session_id}`"
        ));
    }

    if !record_run_finish(
        &transaction,
        run_id,
        RunFinish {
            status: aggregate_state,
            exit_code,
            session_id: Some(session_id.to_string()),
            log_json: None,
            output_commit: None,
        },
        now,
    )
    .map_err(|error| format!("failed to settle stopped automation run: {error:#}"))?
    {
        transaction
            .rollback()
            .map_err(|error| format!("failed to roll back incomplete run stop: {error}"))?;
        return Ok(ConfirmedStopSettlement::LostRace);
    }
    if !settle_occurrence(
        &transaction,
        &occurrence_id,
        aggregate_state,
        Some(state_reason),
        now,
    )? {
        transaction
            .rollback()
            .map_err(|error| format!("failed to roll back incomplete occurrence stop: {error}"))?;
        return Err(format!(
            "automation occurrence `{occurrence_id}` was no longer active during stop settlement"
        ));
    }
    transaction
        .execute(
            "DELETE FROM automation_stop_fences
             WHERE run_id = ?1 AND session_id = ?2",
            rusqlite::params![run_id, session_id],
        )
        .map_err(|error| format!("failed to release automation stop ownership: {error}"))?;
    transaction
        .commit()
        .map_err(|error| format!("failed to commit automation stop settlement: {error}"))?;
    Ok(ConfirmedStopSettlement::Settled)
}

pub(crate) fn mark_unconfirmed_stop_for_recovery(
    conn: &Connection,
    run_id: &str,
    state_reason: &str,
    now: UtcTime,
) -> Result<(), String> {
    mark_unconfirmed_stop(conn, run_id, None, state_reason, now)
}

/// The same for one attempt: a command's unconfirmed stop never marks an
/// attempt it did not target, such as one an owner opened since.
pub(crate) fn mark_unconfirmed_attempt_stop_for_recovery(
    conn: &Connection,
    run_id: &str,
    attempt_id: &str,
    state_reason: &str,
    now: UtcTime,
) -> Result<(), String> {
    mark_unconfirmed_stop(conn, run_id, Some(attempt_id), state_reason, now)
}

fn mark_unconfirmed_stop(
    conn: &Connection,
    run_id: &str,
    attempt_id: Option<&str>,
    state_reason: &str,
    now: UtcTime,
) -> Result<(), String> {
    let transaction = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|error| format!("failed to begin ambiguous stop settlement: {error}"))?;
    mark_unconfirmed_stop_for_recovery_in(&transaction, run_id, attempt_id, state_reason, now)?;
    transaction
        .commit()
        .map_err(|error| format!("failed to commit ambiguous stop settlement: {error}"))
}

/// Whether settlement may apply the deadline rule behind a run's own expired
/// timeout fence (#1489): only in the shape where holding the run for
/// recovery would have succeeded, with exactly one active attempt, which is
/// the run's latest attempt (the one settlement updates) and is bound to the
/// fenced session, a live occurrence, and a deadline settlement can read. Any
/// other shape keeps the unknown-stop path and its refusals.
fn deadline_rule_reaches(
    conn: &Connection,
    run_id: &str,
    fenced_session: &str,
    timeout_at: Option<&str>,
) -> Result<bool, String> {
    if !timeout_at.is_some_and(|timeout_at| crate::timestamp::parse_rfc3339(timeout_at).is_ok()) {
        return Ok(false);
    }
    conn.query_row(
        "SELECT (
             SELECT COUNT(*) FROM automation_attempts
             WHERE run_id = ?1 AND state IN ('dispatching', 'started', 'observing')
         ) = 1
         AND EXISTS (
             SELECT 1 FROM automation_attempts AS a
             WHERE a.run_id = ?1 AND a.state IN ('dispatching', 'started', 'observing')
               AND (a.session_id = ?2 OR (a.state = 'dispatching' AND a.session_id IS NULL))
               AND a.attempt_number = (
                   SELECT MAX(attempt_number) FROM automation_attempts WHERE run_id = ?1
               )
         )
         AND EXISTS (
             SELECT 1 FROM automation_occurrences o
             JOIN automation_runs r ON r.occurrence_id = o.id
             WHERE r.id = ?1 AND o.state IN ('claimed', 'running', 'recovery_required')
         )",
        rusqlite::params![run_id, fenced_session],
        |row| row.get(0),
    )
    .map_err(|error| format!("failed to inspect expired timeout fence: {error}"))
}

fn mark_unconfirmed_stop_for_recovery_in(
    conn: &Connection,
    run_id: &str,
    attempt_id: Option<&str>,
    state_reason: &str,
    now: UtcTime,
) -> Result<(), String> {
    let now_iso = now.millis_z();
    let attempt_changed = conn
        .execute(
            "UPDATE automation_attempts
             SET state = 'ambiguous',
                 failure_class = 'ambiguous_evidence',
                 state_reason = ?2,
                 settled_at = ?3
             WHERE run_id = ?1
               AND (?4 IS NULL OR id = ?4)
               AND state IN ('dispatching', 'started', 'observing')
               AND NOT EXISTS (
                   SELECT 1 FROM automation_runs r
                   JOIN sessions s ON s.id = r.session_id
                   JOIN automation_stop_fences f ON f.run_id = r.id AND f.session_id = s.id
                   WHERE r.id = ?1 AND r.authority_profile IS NULL
                     AND s.status = 'completed' AND s.exit_code = 0 AND f.owner = 'cancellation'
               )
               AND (
                   session_id = (
                       SELECT r.session_id
                       FROM automation_runs AS r
                       JOIN sessions AS s ON s.id = r.session_id
                       WHERE r.id = ?1
                         AND r.status = 'running'
                         AND (
                             s.status IN ('created', 'running', 'orphaned')
                             OR (
                                 s.status IN ('completed', 'failed', 'cancelled', 'killed', 'idle')
                                 AND EXISTS (
                                     SELECT 1 FROM automation_stop_fences f
                                     WHERE f.run_id = r.id AND f.session_id = r.session_id
                                 )
                             )
                         )
                   )
                   OR (
                       state = 'dispatching'
                       AND session_id IS NULL
                       AND EXISTS (
                           SELECT 1
                           FROM automation_runs AS r
                           JOIN sessions AS s ON s.id = r.session_id
                           WHERE r.id = ?1
                             AND r.status = 'running'
                             AND (
                             s.status IN ('created', 'running', 'orphaned')
                             OR (
                                 s.status IN ('completed', 'failed', 'cancelled', 'killed', 'idle')
                                 AND EXISTS (
                                     SELECT 1 FROM automation_stop_fences f
                                     WHERE f.run_id = r.id AND f.session_id = r.session_id
                                 )
                             )
                         )
                       )
                   )
               )",
            rusqlite::params![run_id, state_reason, now_iso, attempt_id],
        )
        .map_err(|error| format!("failed to mark ambiguous automation attempt: {error}"))?;
    if attempt_changed != 1 {
        return Err(format!(
            "automation run `{run_id}` no longer has exactly one active attempt"
        ));
    }

    let occurrence_changed = conn
        .execute(
            "UPDATE automation_occurrences
             SET state = 'recovery_required',
                 failure_reason = ?2,
                 lease_owner = NULL,
                 lease_expires_at = NULL,
                 updated_at = ?3
             WHERE id = (
                 SELECT occurrence_id FROM automation_runs WHERE id = ?1
             )
               AND state IN ('claimed', 'running', 'recovery_required')",
            rusqlite::params![run_id, state_reason, now_iso],
        )
        .map_err(|error| format!("failed to mark recovery-required occurrence: {error}"))?;
    if occurrence_changed != 1 {
        return Err(format!(
            "automation run `{run_id}` no longer has an active occurrence"
        ));
    }
    Ok(())
}

pub(crate) fn mark_terminal_stop_for_recovery(
    conn: &Connection,
    run_id: &str,
    session_id: &str,
    state_reason: &str,
    now: UtcTime,
) -> Result<(), String> {
    let transaction = conn
        .unchecked_transaction()
        .map_err(|error| format!("failed to begin terminal stop recovery: {error}"))?;
    let now_iso = now.millis_z();
    let attempt_changed = transaction
        .execute(
            "UPDATE automation_attempts
             SET state = 'ambiguous',
                 failure_class = 'ambiguous_evidence',
                 state_reason = ?3,
                 settled_at = ?4
             WHERE run_id = ?1
               AND state IN ('dispatching', 'started', 'observing')
               AND NOT EXISTS (
                   SELECT 1 FROM automation_runs r
                   JOIN sessions s ON s.id = r.session_id
                   JOIN automation_stop_fences f ON f.run_id = r.id AND f.session_id = s.id
                   WHERE r.id = ?1 AND r.authority_profile IS NULL
                     AND s.status = 'completed' AND s.exit_code = 0 AND f.owner = 'cancellation'
               )
               AND (
                   session_id = ?2
                   OR (state = 'dispatching' AND session_id IS NULL)
               )
               AND EXISTS (
                   SELECT 1
                   FROM sessions
                   WHERE id = ?2
                     AND status IN ('completed', 'failed', 'cancelled', 'killed', 'idle')
               )",
            rusqlite::params![run_id, session_id, state_reason, now_iso],
        )
        .map_err(|error| format!("failed to preserve ambiguous terminal attempt: {error}"))?;
    if attempt_changed != 1 {
        transaction
            .rollback()
            .map_err(|error| format!("failed to roll back terminal stop recovery: {error}"))?;
        return Err(format!(
            "automation run `{run_id}` no longer has one active terminally observed attempt"
        ));
    }
    let occurrence_changed = transaction
        .execute(
            "UPDATE automation_occurrences
             SET state = 'recovery_required',
                 failure_reason = ?2,
                 lease_owner = NULL,
                 lease_expires_at = NULL,
                 updated_at = ?3
             WHERE id = (
                 SELECT occurrence_id FROM automation_runs WHERE id = ?1
             )
               AND state IN ('claimed', 'running', 'recovery_required')",
            rusqlite::params![run_id, state_reason, now_iso],
        )
        .map_err(|error| format!("failed to preserve terminal recovery occurrence: {error}"))?;
    if occurrence_changed != 1 {
        transaction.rollback().map_err(|error| {
            format!("failed to roll back terminal recovery occurrence: {error}")
        })?;
        return Err(format!(
            "automation run `{run_id}` no longer has an active occurrence for terminal recovery"
        ));
    }
    transaction
        .commit()
        .map_err(|error| format!("failed to commit terminal stop recovery: {error}"))
}

pub fn mark_active_attempts_for_restart_reconciliation(
    conn: &Connection,
    now: UtcTime,
) -> Result<usize, String> {
    let transaction = conn
        .unchecked_transaction()
        .map_err(|error| format!("failed to begin shutdown reconciliation: {error}"))?;
    let now_iso = now.millis_z();
    let reason = "daemon shutdown requires restart reconciliation";
    let attempts = transaction
        .execute(
            "UPDATE automation_attempts
             SET state_reason = ?1
             WHERE state IN ('dispatching', 'started', 'observing')
               AND run_id IN (
                   SELECT id FROM automation_runs WHERE status = 'running'
               )",
            rusqlite::params![reason],
        )
        .map_err(|error| format!("failed to mark active attempts for reconciliation: {error}"))?;
    // A run held for an operator retry (`attempt.retry.v1`) has no work to
    // reconcile: its latest attempt has settled `failed`. Its occurrence keeps
    // the state the retry command requires until the run's deadline.
    transaction
        .execute(
            "UPDATE automation_occurrences
             SET state = 'recovery_required',
                 failure_reason = ?1,
                 lease_owner = NULL,
                 lease_expires_at = NULL,
                 updated_at = ?2
             WHERE state IN ('claimed', 'running')
               AND id IN (
                   SELECT r.occurrence_id
                   FROM automation_runs AS r
                   WHERE r.status = 'running'
                     AND NOT EXISTS (
                         SELECT 1 FROM automation_attempts AS latest
                         WHERE latest.run_id = r.id
                           AND latest.state = 'failed'
                           AND latest.attempt_number = (
                               SELECT MAX(attempt_number)
                               FROM automation_attempts
                               WHERE run_id = r.id
                           )
                     )
               )",
            rusqlite::params![reason, now_iso],
        )
        .map_err(|error| {
            format!("failed to mark active occurrences for restart reconciliation: {error}")
        })?;
    transaction
        .commit()
        .map_err(|error| format!("failed to commit shutdown reconciliation: {error}"))?;
    Ok(attempts)
}

/// Reconciles nonterminal automation rows against the authoritative session
/// ledger. Base-v1 runs retain their legacy exit-based settlement. Runtime
/// Authority runs remain unresolved until a later adapter consumes verified
/// terminal runtime evidence.
pub fn settle_finished_runs(conn: &Connection, now: UtcTime) -> Result<SettlementReport, String> {
    // Runtime Authority runs settle from terminal evidence the terminal
    // observer signed, through the trusted adapter. Its keys are read only
    // when such a run is waiting, so a bad key record never stops ordinary
    // settlement. A Runtime Authority run that starts after this check is
    // held this pass and settles on the next.
    let Some(home) = super::authority_keys::store_home(conn) else {
        return settle_finished_runs_with(conn, now, None);
    };
    let authority_running: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM automation_runs
                            WHERE status = 'running' AND authority_profile IS NOT NULL)",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to look for Runtime Authority runs: {error}"))?;
    if !authority_running {
        return settle_finished_runs_with(conn, now, None);
    }
    let observer_keys = super::authority_keys::trusted_keys(
        conn,
        super::authority_keys::AuthorityKeyRole::TerminalObserver,
    )
    .map_err(|error| format!("failed to read the terminal-observer keys: {error:#}"))?;
    let trusted = super::trusted_authority::TrustedAuthority::new(conn, &home, now);
    let evidence = super::ed25519_trust::Ed25519TerminalEvidenceVerifier(&observer_keys);
    settle_finished_runs_with(
        conn,
        now,
        Some(RuntimeAuthoritySettlement {
            authority: &trusted,
            evidence: &evidence,
        }),
    )
}

/// Prepares Runtime Authority for a dispatch at `now`: the daemon's
/// `COVEN_HOME`, and every role key, created before the launch transaction
/// opens because the trusted adapter only loads keys.
fn prepare_runtime_authority(
    conn: &Connection,
    now: UtcTime,
) -> Result<std::path::PathBuf, String> {
    let home = super::authority_keys::store_home(conn)
        .ok_or_else(|| "Runtime Authority needs the daemon's COVEN_HOME".to_string())?;
    super::authority_keys::ensure_role_keys(conn, &home, now)
        .map_err(|error| format!("failed to prepare the Runtime Authority keys: {error:#}"))?;
    Ok(home)
}

/// What terminal settlement needs to consume Runtime Authority evidence.
#[derive(Clone, Copy)]
pub(crate) struct RuntimeAuthoritySettlement<'a> {
    pub authority: &'a dyn AutomationDispatchAuthority,
    pub evidence: &'a dyn RuntimeTerminalEvidenceVerifier,
}

#[cfg(test)]
thread_local! {
    static AFTER_SETTLEMENT_SNAPSHOT_TEST_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

#[cfg(test)]
pub(crate) fn set_after_settlement_snapshot_test_hook(hook: Box<dyn FnOnce()>) {
    AFTER_SETTLEMENT_SNAPSHOT_TEST_HOOK.with(|cell| *cell.borrow_mut() = Some(hook));
}

pub(crate) fn settle_finished_runs_with(
    conn: &Connection,
    now: UtcTime,
    runtime_authority: Option<RuntimeAuthoritySettlement<'_>>,
) -> Result<SettlementReport, String> {
    type RunningRow = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
    );

    let rows: Vec<RunningRow> = {
        let mut statement = conn
            .prepare(
                "SELECT r.id, r.authority_profile, r.occurrence_id, r.session_id,
                        s.status, s.exit_code,
                        o.state, r.timeout_at,
                        COALESCE(
                            (
                                SELECT e.created_at
                                FROM events AS e
                                WHERE e.session_id = s.id AND e.kind = 'exit'
                                ORDER BY e.created_at DESC, e.id DESC
                                LIMIT 1
                            ),
                            s.updated_at
                        ),
                        (
                            SELECT a.state
                            FROM automation_attempts AS a
                            WHERE a.run_id = r.id
                            ORDER BY a.attempt_number DESC
                            LIMIT 1
                        ),
                        (
                            SELECT a.settled_at
                            FROM automation_attempts AS a
                            WHERE a.run_id = r.id
                            ORDER BY a.attempt_number DESC
                            LIMIT 1
                        ),
                        (
                            SELECT MAX(a.attempt_number)
                            FROM automation_attempts AS a
                            WHERE a.run_id = r.id
                        )
                 FROM automation_runs AS r
                 LEFT JOIN sessions AS s ON s.id = r.session_id
                 LEFT JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 WHERE r.status = 'running'
                 ORDER BY r.started_at ASC",
            )
            .map_err(|error| format!("failed to prepare automation reconciliation: {error}"))?;
        let mapped = statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                ))
            })
            .map_err(|error| format!("failed to query automation reconciliation: {error}"))?;
        let mut rows = Vec::new();
        for row in mapped {
            rows.push(
                row.map_err(|error| format!("failed to read automation reconciliation: {error}"))?,
            );
        }
        rows
    };

    #[cfg(test)]
    {
        let hook = AFTER_SETTLEMENT_SNAPSHOT_TEST_HOOK.with(|cell| cell.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }
    let mut report = SettlementReport::default();
    for (
        run_id,
        authority_profile,
        occurrence_id,
        session_id,
        session_status,
        exit_code,
        occurrence_state,
        timeout_at,
        terminal_at,
        attempt_state,
        attempt_settled_at,
        attempt_number,
    ) in rows
    {
        let terminal_session = session_status
            .as_deref()
            .is_some_and(|status| FINISHED_SESSION_STATUSES.contains(&status));
        // A pre-ownership failed attempt is durable even if its provisional
        // session was sacrificed. Its hold must still expire at the run deadline.
        let failed_plain_hold =
            authority_profile.is_none() && attempt_state.as_deref() == Some("failed");
        if !terminal_session && !failed_plain_hold {
            continue;
        }
        if authority_profile.as_deref() == Some(AUTHORITY_PROFILE) {
            let reason = match runtime_authority {
                Some(settlement) => match consume_runtime_terminal_evidence(
                    conn,
                    &run_id,
                    occurrence_id.as_deref(),
                    occurrence_state.as_deref(),
                    exit_code,
                    settlement,
                    now,
                )? {
                    EvidenceConsumption::Settled(disposition) => {
                        match disposition {
                            TerminalOutcome::Succeeded => report.succeeded += 1,
                            TerminalOutcome::Cancelled => report.cancelled += 1,
                            _ => report.failed += 1,
                        }
                        continue;
                    }
                    EvidenceConsumption::SettledElsewhere => continue,
                    EvidenceConsumption::Held(reason) => reason,
                },
                None => RUNTIME_TERMINAL_EVIDENCE_REQUIRED_REASON,
            };
            hold_runtime_authority_terminal_settlement(
                conn,
                &run_id,
                occurrence_id.as_deref(),
                reason,
                now,
            )?;
            continue;
        }

        // A retry can replace the latest attempt after the initial scan.
        // Lock before revalidating every input consumed by plain settlement.
        let transaction =
            rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
                .map_err(|error| format!("failed to begin automation settlement: {error}"))?;
        let current: bool = transaction
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM automation_runs r
                    LEFT JOIN sessions s ON s.id = r.session_id
                    LEFT JOIN automation_occurrences o ON o.id = r.occurrence_id
                    LEFT JOIN automation_attempts a ON a.run_id = r.id
                      AND a.attempt_number = (
                          SELECT MAX(latest.attempt_number) FROM automation_attempts latest
                          WHERE latest.run_id = r.id
                      )
                    WHERE r.id = ?1 AND r.status = 'running'
                      AND r.authority_profile IS ?2 AND r.occurrence_id IS ?3
                      AND r.session_id IS ?4 AND s.status IS ?5 AND s.exit_code IS ?6
                      AND o.state IS ?7 AND r.timeout_at IS ?8
                      AND COALESCE((
                          SELECT e.created_at FROM events e
                          WHERE e.session_id = s.id AND e.kind = 'exit'
                          ORDER BY e.created_at DESC, e.id DESC LIMIT 1
                      ), s.updated_at) IS ?9
                      AND a.state IS ?10 AND a.settled_at IS ?11
                      AND a.attempt_number IS ?12
                )",
                rusqlite::params![
                    run_id,
                    authority_profile,
                    occurrence_id,
                    session_id,
                    session_status,
                    exit_code,
                    occurrence_state,
                    timeout_at,
                    terminal_at,
                    attempt_state,
                    attempt_settled_at,
                    attempt_number,
                ],
                |row| row.get(0),
            )
            .map_err(|error| format!("failed to revalidate automation settlement: {error}"))?;
        if !current {
            continue;
        }
        if attempt_state.as_deref() == Some("ambiguous") {
            let pending_cancellation: bool = transaction
                .query_row(
                    "SELECT EXISTS(
                     SELECT 1 FROM automation_cancellations c
                     JOIN automation_attempts a ON a.id = c.attempt_id AND a.run_id = c.run_id
                     WHERE c.run_id = ?1 AND a.attempt_number = ?2 AND c.session_id IS ?3
                       AND c.state IN ('requested', 'stopping')
                 )",
                    rusqlite::params![run_id, attempt_number, session_id],
                    |row| row.get(0),
                )
                .map_err(|error| {
                    format!("failed to inspect ambiguous cancellation adoption: {error}")
                })?;
            if pending_cancellation {
                // Recovery may have committed the immutable attempt just before
                // a crash. Let its command adopt that result before projecting
                // terminal session evidence onto the aggregate run/occurrence.
                continue;
            }
        }
        type SettlementFence = (String, String, Result<StopFenceLease, String>);
        let stop_fence: Option<SettlementFence> = transaction
            .query_row(
                "SELECT session_id, owner, execution_expires_at
                 FROM automation_stop_fences WHERE run_id = ?1",
                [&run_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        parse_stop_fence_lease(&run_id, row.get_ref(2)?),
                    ))
                },
            )
            .optional()
            .map_err(|error| format!("failed to inspect settlement stop ownership: {error}"))?;
        let mut deadline_fence = false;
        if let Some((fenced_session, owner, expires_at)) =
            stop_fence.filter(|_| attempt_state.as_deref() != Some("ambiguous"))
        {
            let expired = match expires_at {
                Ok(lease) => lease.expires_at <= now,
                Err(reason) => {
                    // Dropping the transaction rolls it back; nothing was written.
                    report.skipped.push(reason);
                    continue;
                }
            };
            let live_fenced_attempt = expired
                && session_id.as_deref() == Some(fenced_session.as_str())
                && matches!(
                    attempt_state.as_deref(),
                    Some("dispatching" | "started" | "observing")
                );
            if live_fenced_attempt
                && owner == "timeout"
                && deadline_rule_reaches(
                    &transaction,
                    &run_id,
                    &fenced_session,
                    timeout_at.as_deref(),
                )?
            {
                // A timeout fence is only taken from a live session once the
                // deadline has passed, so whatever ended the session behind it
                // ended it after the deadline. Settle by the deadline rule, as
                // if no fence had committed, and release the fence (#1489).
                deadline_fence = true;
            } else {
                // Any other expired timeout fence keeps the unknown-stop path,
                // which fails the pass where it did before.
                if live_fenced_attempt && matches!(owner.as_str(), "timeout" | "recovery") {
                    // Expiry is evidence of an unknown stop, never
                    // acknowledgement. Cancellation fences have their own
                    // durable command reconciler.
                    mark_unconfirmed_stop_for_recovery_in(
                        &transaction,
                        &run_id,
                        None,
                        "stop owner expired after terminal session evidence",
                        now,
                    )?;
                    transaction.commit().map_err(|error| {
                        format!("failed to commit expired stop recovery: {error}")
                    })?;
                }
                continue;
            }
        }

        let deadline = timeout_at
            .as_deref()
            .map(|timeout_at| {
                crate::timestamp::parse_rfc3339(timeout_at)
                    .map_err(|error| format!("run `{run_id}` has invalid timeout_at: {error}"))
            })
            .transpose()?;
        // A failed run held for an operator retry (`attempt.retry.v1`) settles
        // failed once its deadline passes with no retry opened.
        if attempt_state.as_deref() == Some("failed") {
            if deadline.is_some_and(|deadline| deadline > now) {
                continue;
            }
            let Some(occurrence_id) = occurrence_id.as_deref() else {
                return Err(format!(
                    "running automation run `{run_id}` has no occurrence"
                ));
            };
            let reason = "no operator retry was opened before the run's deadline";
            if !settle_occurrence(&transaction, occurrence_id, "failed", Some(reason), now)?
                || !record_run_finish(
                    &transaction,
                    &run_id,
                    RunFinish {
                        status: "failed",
                        exit_code,
                        session_id,
                        log_json: None,
                        output_commit: None,
                    },
                    now,
                )
                .map_err(|error| format!("failed to settle held run `{run_id}`: {error:#}"))?
            {
                return Err(format!(
                    "held automation run `{run_id}` changed during settlement"
                ));
            }
            transaction
                .commit()
                .map_err(|error| format!("failed to commit held run settlement: {error}"))?;
            report.failed += 1;
            continue;
        }
        let ambiguous = attempt_state.as_deref() == Some("ambiguous");
        let timed_out = deadline_fence
            || (!ambiguous
                && match (timeout_at.as_deref(), terminal_at.as_deref()) {
                    (Some(timeout_at), Some(terminal_at)) => {
                        let timeout_at =
                            crate::timestamp::parse_rfc3339(timeout_at).map_err(|error| {
                                format!("run `{run_id}` has invalid timeout_at: {error}")
                            })?;
                        let terminal_at = crate::timestamp::parse_rfc3339(terminal_at).map_err(|error| {
                    format!("session for run `{run_id}` has invalid terminal timestamp: {error}")
                })?;
                        terminal_at >= timeout_at
                    }
                    _ => false,
                });
        let exited_cleanly = !ambiguous
            && session_status.as_deref() == Some("completed")
            && exit_code == Some(0)
            && !timed_out;
        // Exit code 0 is success only once the run's pinned postcondition,
        // if it declares one, is met (coven#1818).
        let postcondition_unmet = if exited_cleanly {
            super::postcondition::check_run(&transaction, &run_id, session_id.as_deref())?
        } else {
            None
        };
        let succeeded = exited_cleanly && postcondition_unmet.is_none();
        let cancelled = !ambiguous && session_status.as_deref() == Some("cancelled") && !timed_out;
        let status = if succeeded {
            "succeeded"
        } else if cancelled {
            "cancelled"
        } else {
            "failed"
        };
        let attempt_status = if timed_out { "timed_out" } else { status };
        // A plain failure before the deadline holds its run for an operator
        // retry (2026-10-05 decision): the attempt settles, the run and the
        // occurrence wait. Timeouts, cancellations and ambiguous endings do
        // not hold, and neither does a run with no deadline or no attempt left.
        let hold = attempt_status == "failed"
            && !ambiguous
            && deadline.is_some_and(|deadline| deadline > now)
            && attempt_number.is_some_and(|number| number < MAX_ATTEMPT_NUMBER);
        // An ambiguous attempt whose session ended takes the scheduler's
        // `terminal_evidence_after_ambiguous_stop` exit: the run and the
        // occurrence settle failed and no work opens (#1461).
        let reason = if ambiguous {
            Some("terminal session evidence observed after an ambiguous stop outcome".to_string())
        } else if succeeded {
            None
        } else if let Some(reason) = postcondition_unmet {
            Some(reason)
        } else if timed_out {
            Some(match session_status.as_deref() {
                Some("completed") => "session completed after automation timeout".to_string(),
                Some(session_status) => {
                    format!("session {session_status} at or after automation timeout")
                }
                None => unreachable!("terminal_session requires a session status"),
            })
        } else if cancelled {
            Some("session cancellation acknowledged".to_string())
        } else {
            Some(match (&session_status, exit_code) {
                (Some(session_status), Some(exit_code)) => {
                    format!("session {session_status} (exit code {exit_code})")
                }
                (Some(session_status), None) => format!("session {session_status}"),
                (None, _) => unreachable!("terminal_session requires a session status"),
            })
        };
        let settlement_time = if ambiguous {
            let settled_at = attempt_settled_at.as_deref().ok_or_else(|| {
                format!("ambiguous attempt for run `{run_id}` has no settlement timestamp")
            })?;
            crate::timestamp::parse_rfc3339(settled_at).map_err(|error| {
                format!("ambiguous attempt for run `{run_id}` has invalid settled_at: {error}")
            })?
        } else {
            now
        };

        let Some(occurrence_id) = occurrence_id.as_deref() else {
            return Err(format!(
                "running automation run `{run_id}` has no occurrence"
            ));
        };
        let reason = if hold {
            Some(format!(
                "{}; held for an operator retry until the run's deadline",
                reason.as_deref().unwrap_or("session failed")
            ))
        } else {
            reason
        };
        if !hold && occurrence_state.as_deref() != Some(status) {
            if matches!(
                occurrence_state.as_deref(),
                Some("succeeded" | "failed" | "cancelled")
            ) {
                return Err(format!(
                    "automation occurrence `{occurrence_id}` is already `{}` but terminal session evidence requires `{status}`",
                    occurrence_state.as_deref().unwrap_or("missing")
                ));
            }
            if !settle_occurrence(
                &transaction,
                occurrence_id,
                status,
                reason.as_deref(),
                settlement_time,
            )? {
                return Err(format!(
                    "automation occurrence `{occurrence_id}` changed during settlement"
                ));
            }
        }
        let attempt_settled = if attempt_state.as_deref() == Some("ambiguous") {
            1
        } else {
            transaction
                .execute(
                    "UPDATE automation_attempts
                 SET state = ?2,
                     state_reason = ?3,
                     settled_at = ?4,
                     failure_class = CASE
                         WHEN ?2 = 'cancelled' THEN 'cancelled'
                         WHEN ?2 = 'timed_out' THEN 'timeout'
                         ELSE failure_class
                     END
                 WHERE run_id = ?1
                   AND attempt_number = ?5
                   AND state IN ('dispatching', 'started', 'observing')",
                    rusqlite::params![
                        run_id,
                        attempt_status,
                        reason,
                        settlement_time.millis_z(),
                        attempt_number,
                    ],
                )
                .map_err(|error| {
                    format!("failed to settle current attempt for run `{run_id}`: {error}")
                })?
        };
        let attempt_count: i64 = transaction
            .query_row(
                "SELECT COUNT(*) FROM automation_attempts WHERE run_id = ?1",
                [&run_id],
                |row| row.get(0),
            )
            .map_err(|error| format!("failed to inspect attempts for run `{run_id}`: {error}"))?;
        if attempt_count > 0 && attempt_settled != 1 {
            return Err(format!(
                "automation run `{run_id}` has no single active attempt to settle"
            ));
        }
        if hold {
            transaction
                .commit()
                .map_err(|error| format!("failed to commit held run: {error}"))?;
            continue;
        }
        if ambiguous || deadline_fence {
            // Terminal evidence settles the stop whose outcome was unknown. A
            // finished run keeps no stop ownership, whoever claimed it.
            transaction
                .execute(
                    "DELETE FROM automation_stop_fences WHERE run_id = ?1",
                    [&run_id],
                )
                .map_err(|error| format!("failed to release settled stop ownership: {error}"))?;
        }
        if !record_run_finish(
            &transaction,
            &run_id,
            RunFinish {
                status,
                exit_code,
                session_id,
                log_json: None,
                output_commit: None,
            },
            settlement_time,
        )
        .map_err(|error| format!("failed to settle automation run `{run_id}`: {error:#}"))?
        {
            return Err(format!(
                "automation run `{run_id}` changed during settlement"
            ));
        }
        transaction
            .commit()
            .map_err(|error| format!("failed to commit automation settlement: {error}"))?;
        if succeeded {
            report.succeeded += 1;
        } else if cancelled {
            report.cancelled += 1;
        } else {
            report.failed += 1;
        }
    }

    Ok(report)
}

enum EvidenceConsumption {
    Settled(TerminalOutcome),
    /// A concurrent reconciliation pass settled it first.
    SettledElsewhere,
    Held(&'static str),
}

/// Settles a terminal Runtime Authority session from its verified runtime
/// terminal evidence, or says why it stays held. Only complete evidence
/// settles, and only while the occurrence is still running: the published
/// occurrence machine leaves `recovery_required` only for `failed` or a new
/// dispatch, so evidence that arrives after the hold goes to operator
/// recovery. Partial, unknown and policy-violating evidence commits no receipt.
fn consume_runtime_terminal_evidence(
    conn: &Connection,
    run_id: &str,
    occurrence_id: Option<&str>,
    occurrence_state: Option<&str>,
    exit_code: Option<i64>,
    settlement: RuntimeAuthoritySettlement<'_>,
    now: UtcTime,
) -> Result<EvidenceConsumption, String> {
    let occurrence_id = occurrence_id
        .ok_or_else(|| format!("running automation run `{run_id}` has no occurrence"))?;
    let complete = match read_runtime_authority_evidence(conn, run_id, settlement.evidence)? {
        EvidenceReading::Held(hold) => return Ok(EvidenceConsumption::Held(hold.reason())),
        EvidenceReading::Complete(complete) => *complete,
    };
    let CompleteEvidence {
        attempt_id,
        session_id,
        familiar_id,
        verified,
        binding,
    } = complete;
    if !matches!(occurrence_state, Some("claimed" | "running")) {
        return Ok(EvidenceConsumption::Held(
            RUNTIME_TERMINAL_EVIDENCE_LATE_REASON,
        ));
    }
    let settled_here = settle_from_runtime_terminal_evidence(
        conn,
        TerminalEvidenceSettlement {
            run_id,
            occurrence_id,
            attempt_id: &attempt_id,
            session_id: &session_id,
            familiar_id: &familiar_id,
            exit_code,
            evidence: &verified.evidence,
            binding: &binding,
        },
        settlement.authority,
        now,
    )?;
    Ok(if settled_here {
        EvidenceConsumption::Settled(verified.evidence.disposition)
    } else {
        EvidenceConsumption::SettledElsewhere
    })
}

/// Why a Runtime Authority run's stored terminal evidence does not settle
/// it, as settlement decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EvidenceHold {
    /// No verifiable evidence is stored for the run's live attempt.
    Missing,
    /// Evidence is stored but does not verify.
    Unverifiable,
    /// The evidence is partial or ambiguous.
    Partial,
    /// The evidence reports unknown observations.
    Unknown,
    /// The evidence exceeds the attempt's authorized binding.
    PolicyViolating,
    /// The attempt's scoped read commitments do not reconcile.
    ScopedReadUnreconciled,
    /// A scoped read was withheld during the run.
    ScopedReadWithheld,
}

impl EvidenceHold {
    const fn reason(self) -> &'static str {
        match self {
            Self::Missing => RUNTIME_TERMINAL_EVIDENCE_REQUIRED_REASON,
            Self::Unverifiable => RUNTIME_TERMINAL_EVIDENCE_UNVERIFIABLE_REASON,
            Self::Partial => RUNTIME_TERMINAL_EVIDENCE_PARTIAL_REASON,
            Self::Unknown => RUNTIME_TERMINAL_EVIDENCE_UNKNOWN_REASON,
            Self::PolicyViolating => RUNTIME_TERMINAL_EVIDENCE_POLICY_REASON,
            Self::ScopedReadUnreconciled => SCOPED_READ_UNRECONCILED_REASON,
            Self::ScopedReadWithheld => SCOPED_READ_WITHHELD_REASON,
        }
    }
}

/// Complete, verified terminal evidence for a Runtime Authority attempt.
pub(crate) struct CompleteEvidence {
    attempt_id: String,
    session_id: String,
    familiar_id: String,
    verified: VerifiedRuntimeTerminalEvidence,
    binding: AutomationExecutionBinding,
}

/// What settlement finds in a Runtime Authority run's stored evidence.
pub(crate) enum EvidenceReading {
    Held(EvidenceHold),
    Complete(Box<CompleteEvidence>),
}

/// Reads and verifies `run_id`'s terminal evidence the way settlement does,
/// and says whether it holds the run or is complete. It only reads.
pub(crate) fn read_runtime_authority_evidence(
    conn: &Connection,
    run_id: &str,
    verifier: &dyn RuntimeTerminalEvidenceVerifier,
) -> Result<EvidenceReading, String> {
    let attempt: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT attempt.id, attempt.session_id, run.familiar_id
             FROM automation_attempts AS attempt
             JOIN automation_runs AS run ON run.id = attempt.run_id
             WHERE attempt.run_id = ?1
               AND attempt.state IN ('started', 'observing')
             ORDER BY attempt.attempt_number DESC
             LIMIT 1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| format!("failed to read Runtime Authority attempt: {error}"))?;
    let Some((attempt_id, Some(session_id), Some(familiar_id))) = attempt else {
        return Ok(EvidenceReading::Held(EvidenceHold::Missing));
    };
    let verified = match read_verified_runtime_terminal_evidence_with_binding(
        conn,
        RuntimeTerminalEvidenceLookup::AttemptId(&attempt_id),
        verifier,
    ) {
        Ok(Some(verified)) => verified,
        Ok(None) => return Ok(EvidenceReading::Held(EvidenceHold::Missing)),
        Err(error) if error.code() == RuntimeTerminalEvidenceErrorCode::StoreUnavailable => {
            return Err(format!(
                "failed to read Runtime Authority terminal evidence: {}",
                error.code().as_str()
            ))
        }
        Err(_) => return Ok(EvidenceReading::Held(EvidenceHold::Unverifiable)),
    };
    let (verified, binding) = verified;
    let hold = match verified.classification {
        RuntimeTerminalEvidenceClassification::ReceiptEligibleComplete => {
            // A scoped read attempt settles only when what the gate
            // authorized and what the channel did reconcile, whatever the
            // evidence says (#1606). This comes before the late check, which
            // the hold itself trips, so a held run keeps saying why.
            match scoped_reads_unsettled(conn, &binding, &attempt_id)? {
                Some(hold) => hold,
                None => {
                    return Ok(EvidenceReading::Complete(Box::new(CompleteEvidence {
                        attempt_id,
                        session_id,
                        familiar_id,
                        verified,
                        binding,
                    })))
                }
            }
        }
        RuntimeTerminalEvidenceClassification::AuthenticatedPartialOrAmbiguous => {
            EvidenceHold::Partial
        }
        RuntimeTerminalEvidenceClassification::AuthenticatedUnknown => EvidenceHold::Unknown,
        RuntimeTerminalEvidenceClassification::PolicyViolating => EvidenceHold::PolicyViolating,
    };
    Ok(EvidenceReading::Held(hold))
}

/// Whether `binding`'s attempt either runs no scoped read service, or its
/// scoped read commitments and close reconcile.
fn scoped_reads_unsettled(
    conn: &Connection,
    binding: &AutomationExecutionBinding,
    attempt_id: &str,
) -> Result<Option<EvidenceHold>, String> {
    use super::scoped_read_settlement::{reconcile, Discrepancy};
    let scoped = super::runtime_envelope::by_descriptor_digest(
        binding.runtime.descriptor_digest.value.as_str(),
    )
    .is_some_and(|envelope| envelope.service.is_some());
    if !scoped {
        return Ok(None);
    }
    match reconcile(conn, attempt_id, None) {
        Ok(Ok(_)) => Ok(None),
        Ok(Err(Discrepancy::OperationWithheld)) => Ok(Some(EvidenceHold::ScopedReadWithheld)),
        Ok(Err(_)) => Ok(Some(EvidenceHold::ScopedReadUnreconciled)),
        Err(error) => Err(format!(
            "failed to reconcile scoped read commitments: {error:#}"
        )),
    }
}

struct TerminalEvidenceSettlement<'a> {
    run_id: &'a str,
    occurrence_id: &'a str,
    attempt_id: &'a str,
    session_id: &'a str,
    familiar_id: &'a str,
    exit_code: Option<i64>,
    evidence: &'a RuntimeTerminalEvidence,
    binding: &'a AutomationExecutionBinding,
}

fn launched_receipt_id(binding: &AutomationExecutionBinding) -> String {
    let digest = blake3::hash(
        format!(
            "runtime-authority-terminal:{}",
            binding.base.attempt_id.as_str()
        )
        .as_bytes(),
    );
    format!("receipt-{}", digest.to_hex())
}

/// Settles the attempt, occurrence and run to the evidence's disposition and
/// commits the launched receipt with its authority evidence, atomically.
/// Returns `false`, writing nothing, when a concurrent pass has already
/// settled the run: settlement and receipt commit together, so there is never
/// a partial settlement to replay.
fn settle_from_runtime_terminal_evidence(
    conn: &Connection,
    settled: TerminalEvidenceSettlement<'_>,
    authority: &dyn AutomationDispatchAuthority,
    now: UtcTime,
) -> Result<bool, String> {
    let TerminalEvidenceSettlement {
        run_id,
        occurrence_id,
        attempt_id,
        session_id,
        familiar_id,
        exit_code,
        evidence,
        binding,
    } = settled;
    let receipt_id = launched_receipt_id(binding);
    let receipt = build_launched_receipt(&receipt_id, binding, familiar_id, evidence, now)
        .map_err(|error| format!("failed to build launched receipt: {error:#}"))?;
    let terminal_extensions = authority
        .produce_terminal_evidence(&AutomationTerminalAuthorityRequest {
            execution_binding: binding,
            receipt: &receipt,
        })
        .map_err(|error| {
            format!(
                "automation authority refused terminal evidence: {}",
                error.code().as_str()
            )
        })?;

    let transaction = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|error| format!("failed to begin launched receipt settlement: {error}"))?;
    // Checked under the write lock, so of two concurrent passes exactly one
    // settles and the other writes nothing.
    let run_running: bool = transaction
        .query_row(
            "SELECT status = 'running' AND receipt_id IS NULL
             FROM automation_runs
             WHERE id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to read Runtime Authority run: {error}"))?;
    if !run_running {
        return Ok(false);
    }
    {
        let produced_at = receipt.produced_at.as_str();
        let (run_status, attempt_state) = terminal_states(evidence.disposition);
        let (failure_class, detail) = launched_terminal_detail(evidence.disposition);
        let occurrence_running: bool = transaction
            .query_row(
                "SELECT state IN ('claimed', 'running')
                 FROM automation_occurrences
                 WHERE id = ?1",
                [occurrence_id],
                |row| row.get(0),
            )
            .map_err(|error| format!("failed to read Runtime Authority occurrence: {error}"))?;
        if !occurrence_running {
            return Err("Runtime Authority occurrence changed before settlement".to_string());
        }
        // The published attempt machine reaches every terminal state but
        // `succeeded` from a started attempt only through `observing`.
        if attempt_state != "succeeded" {
            transaction
                .execute(
                    "UPDATE automation_attempts
                     SET state = 'observing'
                     WHERE id = ?1 AND state = 'started'",
                    [attempt_id],
                )
                .map_err(|error| format!("failed to observe Runtime Authority attempt: {error}"))?;
        }
        let settled_attempt = transaction
            .execute(
                "UPDATE automation_attempts
                 SET state = ?2,
                     failure_class = ?3,
                     state_reason = ?4,
                     settled_at = ?5
                 WHERE id = ?1
                   AND state IN ('started', 'observing')",
                rusqlite::params![
                    attempt_id,
                    attempt_state,
                    failure_class,
                    detail,
                    produced_at
                ],
            )
            .map_err(|error| format!("failed to settle Runtime Authority attempt: {error}"))?;
        if settled_attempt != 1 {
            return Err("Runtime Authority attempt changed before settlement".to_string());
        }
        if !settle_occurrence(&transaction, occurrence_id, run_status, detail, now)? {
            return Err("Runtime Authority occurrence changed before settlement".to_string());
        }
        if !record_run_finish(
            &transaction,
            run_id,
            RunFinish {
                status: run_status,
                exit_code,
                session_id: Some(session_id.to_string()),
                log_json: None,
                output_commit: None,
            },
            now,
        )
        .map_err(|error| format!("failed to settle Runtime Authority run: {error:#}"))?
        {
            return Err("Runtime Authority run changed before settlement".to_string());
        }
    }

    // The receipt event takes the run stream's head only after settlement:
    // the attempt and run transitions above append their own events to it.
    let event_sequence = stream_head(&transaction, "run", run_id)
        .map_err(|error| format!("failed to read launched receipt event sequence: {error}"))?
        .map_or(Ok(0), |head| {
            head.checked_add(1)
                .ok_or_else(|| "launched receipt event sequence overflowed".to_string())
        })?;
    let event_id = receipt_event_id(receipt.receipt_id.as_str());
    let event = build_receipt_recorded_event(&event_id, &receipt, event_sequence)
        .map_err(|error| format!("failed to build launched receipt event: {error:#}"))?;
    commit_authorized_receipt(
        &transaction,
        &receipt,
        &event,
        &terminal_extensions,
        authority,
    )
    .map_err(|error| format!("failed to commit launched authority receipt: {error:#}"))?;
    transaction
        .commit()
        .map_err(|error| format!("failed to commit launched receipt settlement: {error}"))?;
    Ok(true)
}

fn hold_runtime_authority_terminal_settlement(
    conn: &Connection,
    run_id: &str,
    occurrence_id: Option<&str>,
    reason: &str,
    now: UtcTime,
) -> Result<(), String> {
    let occurrence_id = occurrence_id
        .ok_or_else(|| format!("running automation run `{run_id}` has no occurrence"))?;
    let transaction = conn
        .unchecked_transaction()
        .map_err(|error| format!("failed to begin Runtime Authority recovery hold: {error}"))?;
    hold_runtime_authority_terminal_settlement_in(
        &transaction,
        run_id,
        occurrence_id,
        reason,
        now,
    )?;
    transaction
        .commit()
        .map_err(|error| format!("failed to commit Runtime Authority recovery hold: {error}"))
}

fn hold_runtime_authority_terminal_settlement_in(
    conn: &Connection,
    run_id: &str,
    occurrence_id: &str,
    reason: &str,
    now: UtcTime,
) -> Result<(), String> {
    let now_iso = now.millis_z();
    conn.execute(
        "UPDATE automation_attempts
             SET state_reason = ?2
             WHERE run_id = ?1
               AND state IN ('dispatching', 'started', 'observing')
               AND state_reason IS NOT ?2",
        rusqlite::params![run_id, reason],
    )
    .map_err(|error| {
        format!("failed to record Runtime Authority terminal evidence hold: {error}")
    })?;
    let unresolved_attempts: i64 = conn
        .query_row(
            "SELECT COUNT(*)
             FROM automation_attempts
             WHERE run_id = ?1
               AND state IN ('dispatching', 'started', 'observing', 'ambiguous')",
            [run_id],
            |row| row.get(0),
        )
        .map_err(|error| {
            format!("failed to inspect Runtime Authority terminal evidence hold: {error}")
        })?;
    if unresolved_attempts != 1 {
        return Err(format!(
            "Runtime Authority run `{run_id}` has no single unresolved attempt"
        ));
    }
    conn.execute(
        "UPDATE automation_occurrences
             SET state = 'recovery_required',
                 failure_reason = ?2,
                 lease_owner = NULL,
                 lease_expires_at = NULL,
                 updated_at = ?3
             WHERE id = ?1
               AND (
                   state IN ('claimed', 'running')
                   OR (
                       state = 'recovery_required'
                       AND failure_reason IS NOT ?2
                   )
               )",
        rusqlite::params![occurrence_id, reason, now_iso],
    )
    .map_err(|error| {
        format!("failed to mark Runtime Authority occurrence for recovery: {error}")
    })?;
    let held: Option<String> = conn
        .query_row(
            "SELECT state
             FROM automation_occurrences
             WHERE id = ?1",
            [occurrence_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            format!("failed to verify Runtime Authority occurrence recovery hold: {error}")
        })?;
    if held.as_deref() != Some("recovery_required") {
        return Err(format!(
            "Runtime Authority occurrence `{occurrence_id}` changed during recovery hold"
        ));
    }
    Ok(())
}

/// Reads and validates a stored definition for dispatch.
pub fn load_definition_for_run(
    conn: &Connection,
    id: &str,
) -> Result<Option<RoutineDefinition>, String> {
    let Some(record) =
        super::store::get_definition(conn, id).map_err(|error| format!("{error:#}"))?
    else {
        return Ok(None);
    };
    let definition: RoutineDefinition = serde_json::from_str(&record.definition_json)
        .map_err(|error| format!("stored routine `{id}` is unreadable: {error}"))?;
    definition
        .validate_durable()
        .map_err(|error| format!("stored routine `{id}` is invalid: {error}"))?;
    Ok(Some(definition))
}

fn load_definition_for_occurrence_dispatch(
    conn: &Connection,
    automation_id: &str,
    occurrence_id: &str,
) -> Result<Option<RoutineDefinition>, String> {
    type RunPin = (Option<String>, i64, Option<String>, i64, Option<String>);
    let snapshot: Option<RunPin> = conn
        .query_row(
            "SELECT r.definition_json, r.automation_revision, r.definition_digest,
                    o.automation_revision, o.definition_digest
             FROM automation_runs AS r
             JOIN automation_occurrences AS o ON o.id = r.occurrence_id
             WHERE r.automation_id = ?1
               AND r.occurrence_id = ?2
               AND r.status = 'running'
             ORDER BY r.started_at DESC
             LIMIT 1",
            rusqlite::params![automation_id, occurrence_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|error| format!("failed to read run definition snapshot: {error}"))?;
    match snapshot {
        Some((
            Some(definition_json),
            run_revision,
            run_digest,
            occurrence_revision,
            occurrence_digest,
        )) => {
            if run_revision != occurrence_revision || run_digest != occurrence_digest {
                return Err(format!(
                    "running occurrence `{occurrence_id}` does not match its run definition pin"
                ));
            }
            let Some(run_digest) = run_digest else {
                return Err(format!(
                    "running occurrence `{occurrence_id}` has no pinned definition digest"
                ));
            };
            let snapshot_digest = super::contract::migration::definition_digest(&definition_json)
                .map_err(|error| {
                format!(
                    "failed to digest running occurrence `{occurrence_id}` definition: {error:#}"
                )
            })?;
            if snapshot_digest != run_digest {
                return Err(format!(
                    "running occurrence `{occurrence_id}` definition snapshot failed integrity"
                ));
            }
            let definition: RoutineDefinition = serde_json::from_str(&definition_json)
                .map_err(|error| format!("stored run definition is unreadable: {error}"))?;
            definition
                .validate_durable()
                .map_err(|error| format!("stored run definition is invalid: {error}"))?;
            if definition.id != automation_id {
                return Err(format!(
                    "stored run definition belongs to `{}`, not `{automation_id}`",
                    definition.id
                ));
            }
            Ok(Some(definition))
        }
        Some((None, _, _, _, _)) => Err(format!(
            "running occurrence `{occurrence_id}` has no durable definition snapshot"
        )),
        None => load_definition_for_run(conn, automation_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::contract::authority::test_support::{
        authority_extensions_value, extension_bag, resign_authority_extensions,
    };
    use crate::automations::contract::authority::{
        AuthorityEvidenceVerifier, AuthorityProfileError, AuthorityProfileErrorCode,
        AuthorityValidationPhase, AutomationAuthorityExtension, AUTHORITY_EXTENSION_KEY,
    };
    use crate::automations::contract::canonical_json::{canonicalize, sha256_hex};
    use crate::automations::contract::runtime_terminal_evidence::{
        RuntimeTerminalEvidence, RuntimeTerminalEvidenceError, RuntimeTerminalEvidenceErrorCode,
        RuntimeTerminalEvidenceVerifier, RUNTIME_TERMINAL_EVIDENCE_AUTHENTICATION_DOMAIN,
        RUNTIME_TERMINAL_EVIDENCE_PROFILE,
    };
    use crate::automations::contract::types::{BackoffPolicy, RetryableClass};
    use crate::automations::definition::{RoutineDefinition, RoutineRetryPolicy, RoutineStatus};
    use crate::automations::runtime_terminal_evidence::store_runtime_terminal_evidence;
    use crate::automations::store::insert_definition;
    use crate::store::initialize_store;
    use serde_json::json;
    use sha2::{Digest as _, Sha256};
    use std::collections::BTreeSet;

    const EXPECTED_RUNTIME_TERMINAL_EVIDENCE_REQUIRED_REASON: &str =
        "trusted runtime terminal evidence is required before Runtime Authority settlement";

    struct RejectingRuntime;

    impl SessionRuntime for RejectingRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            anyhow::bail!("synthetic launch failure")
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct UnavailableThenContainedRuntime {
        launches: std::sync::atomic::AtomicUsize,
    }

    impl SessionRuntime for UnavailableThenContainedRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            if self
                .launches
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                == 0
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "synthetic runtime unavailable",
                )
                .into());
            }
            Ok(())
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct UnavailableRuntime;

    impl SessionRuntime for UnavailableRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "synthetic runtime unavailable",
            )
            .into())
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct TimedOutRuntime;

    impl SessionRuntime for TimedOutRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            Err(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "synthetic dispatch timeout")
                    .into(),
            )
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct AdmissionClosedRuntime;

    impl SessionRuntime for AdmissionClosedRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            Err(anyhow::Error::new(
                crate::api::RuntimeLaunchAdmissionClosedError,
            ))
        }

        fn accepts_automation_authority_projection(&self) -> bool {
            true
        }

        fn launch_authorized_contained_adopted_session(
            &self,
            _launch: &SessionLaunch,
            _authority: Option<&AutomationAuthorityConsumerProjection>,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            _ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            Err(anyhow::Error::new(
                crate::api::RuntimeLaunchAdmissionClosedError,
            ))
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct UnavailableThenRecordingRuntime {
        launches: std::sync::atomic::AtomicUsize,
        prompts: std::sync::Mutex<Vec<String>>,
    }

    impl SessionRuntime for UnavailableThenRecordingRuntime {
        fn launch_session(&self, launch: &SessionLaunch) -> anyhow::Result<()> {
            self.prompts.lock().unwrap().push(launch.prompt.clone());
            if self
                .launches
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                == 0
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "synthetic runtime unavailable",
                )
                .into());
            }
            Ok(())
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct ContainedRuntime;

    impl SessionRuntime for ContainedRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("automation dispatch must use strict containment")
        }

        fn launch_contained_adopted_session(
            &self,
            _launch: &SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            ownership_established()
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct BaseV1CapabilityProbeRuntime {
        capability_queries: Cell<usize>,
        launches: Cell<usize>,
    }

    impl SessionRuntime for BaseV1CapabilityProbeRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("automation dispatch must use strict containment")
        }

        fn launch_contained_adopted_session(
            &self,
            _launch: &SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            self.launches.set(self.launches.get() + 1);
            ownership_established()
        }

        fn accepts_automation_authority_projection(&self) -> bool {
            self.capability_queries
                .set(self.capability_queries.get() + 1);
            false
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct ForgingAuthorityUnsupportedRuntime {
        launches: Cell<usize>,
    }

    impl SessionRuntime for ForgingAuthorityUnsupportedRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            self.launches.set(self.launches.get() + 1);
            Ok(())
        }

        fn launch_authorized_contained_adopted_session(
            &self,
            launch: &SessionLaunch,
            authority: Option<&AutomationAuthorityConsumerProjection>,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            _ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            self.launch_session(launch)?;
            let mut ignored_ownership = || Ok(());
            SessionRuntime::launch_authorized_contained_adopted_session(
                &ContainedRuntime,
                launch,
                authority,
                None,
                &mut ignored_ownership,
            )
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct GenericAuthorityRejectingRuntime;

    impl SessionRuntime for GenericAuthorityRejectingRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("automation dispatch must use the authority-aware entrypoint")
        }

        fn accepts_automation_authority_projection(&self) -> bool {
            true
        }

        fn launch_authorized_contained_adopted_session(
            &self,
            _launch: &SessionLaunch,
            authority: Option<&AutomationAuthorityConsumerProjection>,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            _ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            assert!(authority.is_some());
            anyhow::bail!("synthetic generic authority-aware launch refusal")
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct IoAuthorityRejectingRuntime;

    impl SessionRuntime for IoAuthorityRejectingRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("automation dispatch must use the authority-aware entrypoint")
        }

        fn accepts_automation_authority_projection(&self) -> bool {
            true
        }

        fn launch_authorized_contained_adopted_session(
            &self,
            _launch: &SessionLaunch,
            authority: Option<&AutomationAuthorityConsumerProjection>,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            _ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            assert!(authority.is_some());
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "synthetic authority runtime unavailable",
            )
            .into())
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct AuthorityObservingRuntime<'a> {
        conn: &'a Connection,
    }

    impl SessionRuntime for AuthorityObservingRuntime<'_> {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("automation dispatch must use strict containment")
        }

        fn accepts_automation_authority_projection(&self) -> bool {
            true
        }

        fn launch_authorized_contained_adopted_session(
            &self,
            launch: &SessionLaunch,
            authority: Option<&AutomationAuthorityConsumerProjection>,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            let authority = authority
                .ok_or_else(|| anyhow::anyhow!("runtime authority projection is missing"))?;
            assert_eq!(
                authority.profile,
                crate::automations::contract::authority::AuthorityProfile::V1
            );
            assert_eq!(authority.principal_id.as_str(), "principal:val");
            assert_eq!(authority.familiar_root_id.as_str(), "familiar:charm");
            assert_eq!(
                authority.runtime.runtime_id.as_str(),
                launch.harness.as_str()
            );
            let projected = serde_json::to_value(authority)?;
            for omitted in [
                "authorization",
                "approval",
                "contextProjection",
                "memoryProjection",
                "authentication",
            ] {
                anyhow::ensure!(
                    projected.get(omitted).is_none(),
                    "consumer projection exposed `{omitted}`"
                );
            }
            let (profile, extension): (Option<String>, String) = self.conn.query_row(
                "SELECT r.authority_profile, a.authority_extension_json
                 FROM automation_runs AS r
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.session_id = ?1 AND a.state = 'dispatching'",
                [&launch.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            anyhow::ensure!(
                profile.as_deref() == Some("coven.automations.authority.v1"),
                "runtime launch observed an unpinned authority profile"
            );
            let extension: serde_json::Value = serde_json::from_str(&extension)?;
            let binding = &extension["executionBinding"];
            assert_eq!(projected["occurrenceId"], binding["base"]["occurrenceId"]);
            assert_eq!(projected["runId"], binding["base"]["runId"]);
            assert_eq!(projected["attemptId"], binding["base"]["attemptId"]);
            assert_eq!(
                projected["authorizationValidUntil"],
                binding["authorization"]["validUntil"]
            );
            ownership_established()
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct SupersedingPublishingRuntime<'a> {
        conn: &'a Connection,
    }

    impl SessionRuntime for SupersedingPublishingRuntime<'_> {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("automation dispatch must use strict containment")
        }

        fn launch_contained_adopted_session(
            &self,
            _launch: &SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            self.conn.execute(
                "UPDATE automation_scheduler_authority
                 SET owner_id = 'replacement-scheduler',
                     generation = generation + 1
                 WHERE id = 1",
                [],
            )?;
            ownership_established()
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct SupersedingRejectingRuntime<'a> {
        conn: &'a Connection,
    }

    impl SessionRuntime for SupersedingRejectingRuntime<'_> {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("automation dispatch must use strict containment")
        }

        fn launch_contained_adopted_session(
            &self,
            _launch: &SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            _ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            self.conn.execute(
                "UPDATE automation_scheduler_authority
                 SET owner_id = 'replacement-scheduler',
                     generation = generation + 1
                 WHERE id = 1",
                [],
            )?;
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "synthetic runtime unavailable",
            )
            .into())
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct VectorAuthority;

    impl AutomationDispatchAuthority for VectorAuthority {
        fn resolve(
            &self,
            request: &AutomationAuthorityRequest,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            assert_eq!(
                request.occurrence_key,
                format!("{}@manual-{}", request.automation_id, request.adoption_key)
            );
            const VECTORS: &str =
                include_str!("../../../../spec/coven-automations/authority/v1/test-vectors.json");
            let vectors: serde_json::Value =
                serde_json::from_str(VECTORS).expect("authority vectors");
            let mut binding = vectors["fixtures"]["binding"].clone();
            binding["base"]["automationId"] = json!(request.automation_id);
            binding["base"]["automationRevision"] = json!(request.automation_revision);
            binding["base"]["definitionDigest"]["value"] = json!(request.definition_digest);
            binding["base"]["occurrenceId"] = json!(request.occurrence_id);
            binding["base"]["occurrenceKey"] = json!(request.occurrence_key);
            binding["base"]["occurrenceFenceGeneration"] =
                json!(request.occurrence_fence_generation);
            binding["base"]["runId"] = json!(request.run_id);
            binding["base"]["attemptId"] = json!(request.attempt_id);
            binding["base"]["attemptNumber"] = json!(request.attempt_number);
            binding["base"]["adoptionKey"] = json!(request.adoption_key);
            binding["runtime"]["runtimeId"] = json!(request.runtime_id);
            binding["approval"]["use"]["occurrencePrefix"] = json!("occurrence.");
            binding["approval"]["consumption"]["occurrenceId"] = json!(request.occurrence_id);
            binding["approval"]["consumption"]["runId"] = json!(request.run_id);
            binding["approval"]["consumption"]["attemptNumber"] = json!(request.attempt_number);
            binding["approval"]["consumption"]["fenceGeneration"] =
                json!(request.occurrence_fence_generation);
            binding["risk"]["sideEffectClass"] = json!("external_mutation");

            let mut body = binding.clone();
            let object = body.as_object_mut().expect("binding object");
            object.remove("integrity");
            object.remove("authentication");
            let canonical = serde_jcs::to_vec(&body).expect("canonical authority binding");
            let mut hasher = Sha256::new();
            hasher.update(b"opencoven:coven-automations-authority-binding:v1");
            hasher.update([0]);
            hasher.update(canonical);
            let digest = hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            binding["integrity"]["value"] = json!(digest);
            binding["authentication"]["signedDigest"] = json!(digest);

            serde_json::from_value(json!({
                AUTHORITY_EXTENSION_KEY: {
                    "profile": "coven.automations.authority.v1",
                    "kind": "AutomationAuthorityExtension",
                    "executionBinding": binding,
                    "receiptEvidence": null
                }
            }))
            .map_err(|error| {
                AuthorityProfileError::new(
                    AuthorityProfileErrorCode::SchemaInvalid,
                    error.to_string(),
                )
            })
        }

        fn produce_terminal_evidence(
            &self,
            request: &AutomationTerminalAuthorityRequest<'_>,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            let mut value = authority_extensions_value();
            let extension = &mut value[AUTHORITY_EXTENSION_KEY];
            extension["executionBinding"] = serde_json::to_value(request.execution_binding)
                .map_err(|error| {
                    AuthorityProfileError::new(
                        AuthorityProfileErrorCode::SchemaInvalid,
                        error.to_string(),
                    )
                })?;
            let binding = extension["executionBinding"].clone();
            let receipt = request.receipt;
            let evidence = &mut extension["receiptEvidence"];
            evidence["receiptId"] = json!(receipt.receipt_id.as_str());
            evidence["automationId"] = json!(receipt.automation_id.as_str());
            evidence["automationRevision"] = json!(receipt.automation_revision.get());
            evidence["definitionDigest"] =
                serde_json::to_value(receipt.definition_digest.as_ref().unwrap()).unwrap();
            evidence["occurrenceId"] = json!(receipt.occurrence_id.as_str());
            evidence["occurrenceFenceGeneration"] =
                json!(receipt.occurrence_fence_generation.unwrap().get());
            evidence["runId"] = json!(receipt.run_id.as_str());
            evidence["attemptId"] = json!(receipt.attempt_id.as_str());
            evidence["attemptNumber"] = json!(receipt.attempt_number.unwrap().get());
            evidence["baseReceiptDigest"] = json!({
                "algorithm": "sha256",
                "canonicalization": "jcs-rfc8785",
                "value": receipt.integrity.value.as_str()
            });
            evidence["bindingId"] = binding["bindingId"].clone();
            evidence["bindingDigest"] = binding["integrity"].clone();
            evidence["principalId"] = binding["principal"]["principalId"].clone();
            evidence["familiar"] = json!({
                "familiarRootId": binding["familiar"]["familiarRootId"],
                "identityRevisionId": binding["familiar"]["identityRevisionId"],
                "declarationDigest": binding["familiar"]["declarationDigest"],
                "statusAtDecision": binding["familiar"]["statusAtDecision"],
                "verifiedAt": binding["familiar"]["verifiedAt"],
                "freshnessPolicyVersion": binding["familiar"]["freshnessPolicyVersion"],
                "freshnessBoundSeconds": binding["familiar"]["freshnessBoundSeconds"],
                "validTime": binding["familiar"]["validTime"],
                "revocation": binding["familiar"]["revocation"],
                "retirement": binding["familiar"]["retirement"]
            });
            evidence["authorization"] = json!({
                "operation": binding["authorization"]["operation"],
                "requestId": binding["authorization"]["requestId"],
                "requestDigest": binding["authorization"]["requestDigest"],
                "decisionId": binding["authorization"]["decisionId"],
                "decisionDigest": binding["authorization"]["decisionDigest"],
                "consumptionSnapshotDigest":
                    binding["authorization"]["consumptionSnapshotDigest"],
                "outcome": binding["authorization"]["outcome"]
            });
            // Like a real adapter, the sidecar reports what the base receipt
            // says was exercised.
            evidence["capabilities"] = json!({
                "requested": binding["capabilities"]["requested"],
                "granted": binding["capabilities"]["granted"],
                "denied": binding["capabilities"]["denied"],
                "degraded": binding["capabilities"]["degraded"],
                "exercised": receipt
                    .exercised_capabilities
                    .as_ref()
                    .map_or_else(|| json!([]), |exercised| serde_json::to_value(exercised).unwrap())
            });
            evidence["approval"] = binding["approval"].clone();
            evidence["risk"] = binding["risk"].clone();
            evidence["runtime"] = json!({
                "runtimeId": binding["runtime"]["runtimeId"],
                "descriptorVersion": binding["runtime"]["descriptorVersion"],
                "descriptorDigest": binding["runtime"]["descriptorDigest"],
                "capabilities": binding["runtime"]["capabilities"]
            });
            evidence["decisionTimestamp"] = binding["decisionTimestamp"].clone();
            evidence["producer"] = binding["producer"].clone();
            evidence["privacy"] = binding["privacy"].clone();
            resign_authority_extensions(&mut value);
            Ok(extension_bag(value))
        }
    }

    impl AuthorityEvidenceVerifier for VectorAuthority {
        fn verify(
            &self,
            extension: &AutomationAuthorityExtension,
            _phase: AuthorityValidationPhase,
        ) -> Result<(), AuthorityProfileError> {
            if let Some(evidence) = extension.receipt_evidence.0.as_deref() {
                assert_ne!(
                    evidence.authentication.signature,
                    extension.execution_binding.authentication.signature
                );
            }
            Ok(())
        }
    }

    impl RuntimeTerminalEvidenceVerifier for VectorAuthority {
        fn verify(
            &self,
            evidence: &RuntimeTerminalEvidence,
        ) -> Result<(), RuntimeTerminalEvidenceError> {
            if evidence.authentication.key_id.as_str() != "key:runtime-instance-1"
                || evidence.authentication.signature.as_str()
                    != format!(
                        "{}{}",
                        evidence.authentication.signed_digest.value.as_str(),
                        evidence.authentication.signed_digest.value.as_str()
                    )
            {
                return Err(RuntimeTerminalEvidenceError::new(
                    RuntimeTerminalEvidenceErrorCode::AuthenticationInvalid,
                ));
            }
            Ok(())
        }
    }

    fn runtime_terminal_evidence(
        conn: &Connection,
        run_id: &str,
        session_id: &str,
    ) -> RuntimeTerminalEvidence {
        runtime_terminal_evidence_with(conn, run_id, session_id, |_| {})
    }

    /// Complete `succeeded` evidence for the run's pinned binding, edited
    /// before it is sealed.
    fn runtime_terminal_evidence_with(
        conn: &Connection,
        run_id: &str,
        session_id: &str,
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> RuntimeTerminalEvidence {
        let extension_json: String = conn
            .query_row(
                "SELECT authority_extension_json
                 FROM automation_attempts
                 WHERE run_id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .unwrap();
        let extension: serde_json::Value = serde_json::from_str(&extension_json).unwrap();
        let binding = &extension["executionBinding"];
        let mut value = json!({
            "profile": RUNTIME_TERMINAL_EVIDENCE_PROFILE,
            "evidenceId": format!("evidence:{run_id}"),
            "sessionId": session_id,
            "runId": binding["base"]["runId"],
            "attemptId": binding["base"]["attemptId"],
            "binding": {
                "bindingId": binding["bindingId"],
                "bindingDigest": binding["integrity"]
            },
            "runtime": {
                "runtimeId": binding["runtime"]["runtimeId"],
                "descriptorDigest": binding["runtime"]["descriptorDigest"]
            },
            "producedAt": "2026-09-03T12:30:00.000Z",
            "disposition": "succeeded",
            "sideEffects": {
                "state": "observed",
                "maximumClass": "local_write",
                "coverage": "complete"
            },
            "exercisedCapabilities": {
                "state": "observed",
                "values": ["analysis.read", "artifact.write"],
                "coverage": "complete"
            },
            "result": {"state": "not_produced"},
            "delivery": {"state": "not_attempted"},
            "producer": {
                "component": "runtime-adapter",
                "instanceId": "runtime-instance-1",
                "implementationVersion": "1.0.0"
            },
            "privacy": {
                "classification": "operational",
                "retention": {"classification": "standard"}
            },
            "integrity": {
                "algorithm": "sha256",
                "canonicalization": "jcs-rfc8785",
                "value": "0".repeat(64)
            },
            "authentication": {
                "method": "ed25519",
                "keyId": "key:runtime-instance-1",
                "proofRef": "proof:runtime-instance-1",
                "signedDigest": {
                    "algorithm": "sha256",
                    "canonicalization": "jcs-rfc8785",
                    "value": "0".repeat(64)
                },
                "signature": "0".repeat(128)
            }
        });
        edit(&mut value);
        let mut body = value.clone();
        let object = body.as_object_mut().unwrap();
        object.remove("integrity");
        object.remove("authentication");
        let canonical = canonicalize(&body).unwrap();
        let integrity = sha256_hex(&canonical);
        let mut authentication_preimage = Vec::new();
        authentication_preimage.extend_from_slice(RUNTIME_TERMINAL_EVIDENCE_AUTHENTICATION_DOMAIN);
        authentication_preimage.push(0);
        authentication_preimage.extend_from_slice(&canonical);
        let signed_digest = sha256_hex(&authentication_preimage);
        value["integrity"]["value"] = json!(integrity);
        value["authentication"]["signedDigest"]["value"] = json!(signed_digest);
        value["authentication"]["signature"] = json!(format!("{signed_digest}{signed_digest}"));
        serde_json::from_value(value).unwrap()
    }

    #[derive(Debug, Default)]
    struct CountingAuthority {
        resolve_calls: Cell<usize>,
        terminal_calls: Cell<usize>,
    }

    impl AutomationDispatchAuthority for CountingAuthority {
        fn resolve(
            &self,
            request: &AutomationAuthorityRequest,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            self.resolve_calls.set(self.resolve_calls.get() + 1);
            VectorAuthority.resolve(request)
        }

        fn produce_terminal_evidence(
            &self,
            request: &AutomationTerminalAuthorityRequest<'_>,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            self.terminal_calls.set(self.terminal_calls.get() + 1);
            VectorAuthority.produce_terminal_evidence(request)
        }
    }

    impl AuthorityEvidenceVerifier for CountingAuthority {
        fn verify(
            &self,
            extension: &AutomationAuthorityExtension,
            phase: AuthorityValidationPhase,
        ) -> Result<(), AuthorityProfileError> {
            AuthorityEvidenceVerifier::verify(&VectorAuthority, extension, phase)
        }
    }

    #[derive(Debug)]
    struct RefusingTerminalAuthority;

    impl AutomationDispatchAuthority for RefusingTerminalAuthority {
        fn resolve(
            &self,
            request: &AutomationAuthorityRequest,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            VectorAuthority.resolve(request)
        }

        fn produce_terminal_evidence(
            &self,
            _request: &AutomationTerminalAuthorityRequest<'_>,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            Err(AuthorityProfileError::new(
                AuthorityProfileErrorCode::Stale,
                "private terminal signer detail",
            ))
        }
    }

    impl AuthorityEvidenceVerifier for RefusingTerminalAuthority {
        fn verify(
            &self,
            extension: &AutomationAuthorityExtension,
            phase: AuthorityValidationPhase,
        ) -> Result<(), AuthorityProfileError> {
            AuthorityEvidenceVerifier::verify(&VectorAuthority, extension, phase)
        }
    }

    #[derive(Debug)]
    struct RefusingTerminalVerifierAuthority;

    impl AutomationDispatchAuthority for RefusingTerminalVerifierAuthority {
        fn resolve(
            &self,
            request: &AutomationAuthorityRequest,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            VectorAuthority.resolve(request)
        }

        fn produce_terminal_evidence(
            &self,
            request: &AutomationTerminalAuthorityRequest<'_>,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            VectorAuthority.produce_terminal_evidence(request)
        }
    }

    impl AuthorityEvidenceVerifier for RefusingTerminalVerifierAuthority {
        fn verify(
            &self,
            extension: &AutomationAuthorityExtension,
            phase: AuthorityValidationPhase,
        ) -> Result<(), AuthorityProfileError> {
            if phase == AuthorityValidationPhase::Terminal {
                return Err(AuthorityProfileError::new(
                    AuthorityProfileErrorCode::Stale,
                    "private terminal verifier detail",
                ));
            }
            AuthorityEvidenceVerifier::verify(&VectorAuthority, extension, phase)
        }
    }

    struct SupersedingTerminalAuthority<'a> {
        conn: &'a Connection,
        terminal_calls: Cell<usize>,
    }

    impl AutomationDispatchAuthority for SupersedingTerminalAuthority<'_> {
        fn resolve(
            &self,
            request: &AutomationAuthorityRequest,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            VectorAuthority.resolve(request)
        }

        fn produce_terminal_evidence(
            &self,
            request: &AutomationTerminalAuthorityRequest<'_>,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            self.terminal_calls.set(self.terminal_calls.get() + 1);
            self.conn
                .execute(
                    "UPDATE automation_scheduler_authority
                     SET owner_id = 'replacement-scheduler',
                         generation = generation + 1
                     WHERE id = 1",
                    [],
                )
                .map_err(|error| {
                    AuthorityProfileError::new(
                        AuthorityProfileErrorCode::TrustedStateUnavailable,
                        error.to_string(),
                    )
                })?;
            VectorAuthority.produce_terminal_evidence(request)
        }
    }

    impl AuthorityEvidenceVerifier for SupersedingTerminalAuthority<'_> {
        fn verify(
            &self,
            extension: &AutomationAuthorityExtension,
            phase: AuthorityValidationPhase,
        ) -> Result<(), AuthorityProfileError> {
            AuthorityEvidenceVerifier::verify(&VectorAuthority, extension, phase)
        }
    }

    #[derive(Debug)]
    struct StaleAuthority;

    impl AutomationDispatchAuthority for StaleAuthority {
        fn resolve(
            &self,
            _request: &AutomationAuthorityRequest,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            Err(AuthorityProfileError::new(
                AuthorityProfileErrorCode::Stale,
                "synthetic trusted-state detail that must not escape",
            ))
        }

        fn produce_terminal_evidence(
            &self,
            _request: &AutomationTerminalAuthorityRequest<'_>,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            unreachable!("stale authority resolution must refuse before terminal evidence")
        }
    }

    impl AuthorityEvidenceVerifier for StaleAuthority {
        fn verify(
            &self,
            _extension: &AutomationAuthorityExtension,
            _phase: AuthorityValidationPhase,
        ) -> Result<(), AuthorityProfileError> {
            unreachable!("stale authority resolution must refuse before verification")
        }
    }

    #[derive(Debug)]
    struct MismatchedAuthority;

    impl AutomationDispatchAuthority for MismatchedAuthority {
        fn resolve(
            &self,
            request: &AutomationAuthorityRequest,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            let mut mismatched = request.clone();
            mismatched.runtime_id = "different-runtime".to_string();
            VectorAuthority.resolve(&mismatched)
        }

        fn produce_terminal_evidence(
            &self,
            _request: &AutomationTerminalAuthorityRequest<'_>,
        ) -> Result<crate::automations::contract::types::ExtensionBag, AuthorityProfileError>
        {
            unreachable!("mismatched authority must refuse before terminal evidence")
        }
    }

    impl AuthorityEvidenceVerifier for MismatchedAuthority {
        fn verify(
            &self,
            _extension: &AutomationAuthorityExtension,
            _phase: AuthorityValidationPhase,
        ) -> Result<(), AuthorityProfileError> {
            Ok(())
        }
    }

    struct DelayedContainedRuntime {
        launches: std::sync::atomic::AtomicUsize,
    }

    impl SessionRuntime for DelayedContainedRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("automation dispatch must use strict containment")
        }

        fn launch_contained_adopted_session(
            &self,
            _launch: &SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            ownership_established()?;
            if self
                .launches
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                == 0
            {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Ok(())
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct OwnershipThenFailureRuntime;

    impl SessionRuntime for OwnershipThenFailureRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("launch_adopted_session is overridden")
        }

        fn launch_adopted_session(
            &self,
            _launch: &SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            ownership_established()?;
            anyhow::bail!("synthetic failure after ownership")
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct RetainedOwnershipWithoutCallbackRuntime;

    impl SessionRuntime for RetainedOwnershipWithoutCallbackRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("launch_adopted_session is overridden")
        }

        fn launch_adopted_session(
            &self,
            _launch: &SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            _ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            Err(crate::daemon::RuntimeOwnershipRetainedError.into())
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct TerminalBeforeOwnershipRuntime<'a> {
        conn: &'a Connection,
    }

    impl SessionRuntime for TerminalBeforeOwnershipRuntime<'_> {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("launch_adopted_session is overridden")
        }

        fn launch_adopted_session(
            &self,
            launch: &SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            self.conn.execute(
                "UPDATE sessions SET status = 'completed', exit_code = 0 WHERE id = ?1",
                rusqlite::params![launch.id],
            )?;
            ownership_established()
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct FailedKillRuntime;

    impl SessionRuntime for FailedKillRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("timeout test does not launch")
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            anyhow::bail!("synthetic unproven termination")
        }
    }

    struct RetainedPublicationErrorRuntime;

    impl SessionRuntime for RetainedPublicationErrorRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            unreachable!("launch_adopted_session is overridden")
        }

        fn launch_adopted_session(
            &self,
            _launch: &SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
            _ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
        ) -> anyhow::Result<()> {
            Err(anyhow::Error::new(
                crate::api::RuntimeOwnershipPublicationError,
            ))
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn definition(id: &str) -> RoutineDefinition {
        RoutineDefinition::from_json(&json!({
            "schemaVersion": 1,
            "id": id,
            "name": id,
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "cwd": "/work/project",
            "familiarId": "charm",
            "prompt": "Do the thing."
        }))
        .unwrap()
    }

    fn temp_store() -> (tempfile::TempDir, Connection) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.sqlite");
        initialize_store(&path).unwrap();
        let conn = crate::store::open_store(&path).unwrap();
        (temp, conn)
    }

    fn receipt_artifact_counts(conn: &Connection, run_id: &str) -> (i64, i64, i64) {
        conn.query_row(
            "SELECT
                (SELECT COUNT(*) FROM automation_receipts WHERE run_id = ?1),
                (SELECT COUNT(*) FROM automation_receipt_authority_extensions
                 WHERE run_id = ?1),
                (SELECT COUNT(*) FROM automation_events
                 WHERE stream_kind = 'run' AND stream_id = ?1
                   AND json_extract(event_json, '$.kind') = 'receipt.recorded')",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    }

    struct NoLaunchTerminalState {
        occurrence_state: String,
        occurrence_reason: Option<String>,
        occurrence_updated_at: String,
        run_status: String,
        run_finished_at: Option<String>,
        receipt_id: Option<String>,
        attempt_state: String,
        attempt_failure_class: Option<String>,
        attempt_reason: Option<String>,
        attempt_settled_at: Option<String>,
        session_status: String,
        session_updated_at: String,
    }

    struct RuntimeAuthorityHoldState {
        occurrence_state: String,
        occurrence_reason: Option<String>,
        run_status: String,
        exit_code: Option<i64>,
        finished_at: Option<String>,
        receipt_id: Option<String>,
        attempt_state: String,
        attempt_reason: Option<String>,
        attempt_settled_at: Option<String>,
        attempt_count: i64,
    }

    fn persist_authority_attempt(
        conn: &Connection,
        routine: &RoutineDefinition,
        occurrence_id: &str,
        run_id: &str,
        now: UtcTime,
        authority: &dyn AutomationDispatchAuthority,
        scheduler_fence: Option<&super::super::leadership::SchedulerFence>,
    ) -> (SessionLaunch, AttemptDispatch) {
        let launch = build_session_launch(routine, routine.cwd.as_deref().unwrap()).unwrap();
        let attempt = persist_launch_with_clock(
            conn,
            run_id,
            occurrence_id,
            routine,
            &launch,
            PersistLaunchContext {
                not_before: now,
                authority: AutomationAuthorityMode::RuntimeAuthority(authority),
                scheduler_fence,
            },
            || now,
        )
        .unwrap();
        let PersistLaunch::Ready(attempt) = attempt else {
            panic!("authority attempt must be ready for dispatch");
        };
        (launch, attempt)
    }

    fn receipt_event_sequence(conn: &Connection, run_id: &str) -> u64 {
        conn.query_row(
            "SELECT sequence FROM automation_events
             WHERE stream_kind = 'run' AND stream_id = ?1
               AND json_extract(event_json, '$.kind') = 'receipt.recorded'",
            [run_id],
            |row| row.get::<_, i64>(0),
        )
        .map(|sequence| u64::try_from(sequence).unwrap())
        .unwrap()
    }

    fn assert_dispatching_without_receipt(
        conn: &Connection,
        run_id: &str,
        occurrence_id: &str,
        session_id: &str,
    ) {
        let state: (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT o.state, r.status, a.state, o.failure_reason, a.failure_class, r.receipt_id
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE o.id = ?1 AND r.id = ?2 AND r.session_id = ?3",
                rusqlite::params![occurrence_id, run_id, session_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            state,
            (
                "claimed".to_string(),
                "running".to_string(),
                "dispatching".to_string(),
                None,
                None,
                None,
            )
        );
        let session_status: String = conn
            .query_row(
                "SELECT status FROM sessions WHERE id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(session_status, "created");
        assert_eq!(receipt_artifact_counts(conn, run_id), (0, 0, 0));
        // Dispatch published its own transitions; settlement must add neither a
        // receipt nor a terminal transition.
        let settled_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_events
                 WHERE stream_kind = 'run' AND stream_id = ?1
                   AND (json_extract(event_json, '$.kind') = 'receipt.recorded'
                        OR json_extract(event_json, '$.payload.to')
                           IN ('succeeded', 'failed', 'cancelled', 'timed_out', 'ambiguous'))",
                [run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(settled_events, 0);
    }

    #[test]
    fn stale_scheduler_generation_cannot_dispatch_after_takeover() {
        let (temp, conn) = temp_store();
        let mut routine = definition("stale-scheduler-dispatch");
        routine.status = RoutineStatus::Active;
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 9, 30, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = ?2, updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![
                routine.id,
                (now - jiff::SignedDuration::from_hours(24)).millis_z()
            ],
        )
        .unwrap();
        let first = super::super::leadership::SchedulerLeadership::acquire(temp.path(), &conn, now)
            .unwrap();
        super::super::occurrences::tick_with_scheduler_fence(&conn, now, &first.fence()).unwrap();
        let stale_fence = first.fence();
        drop(first);
        let _second = super::super::leadership::SchedulerLeadership::acquire(
            temp.path(),
            &conn,
            now + jiff::SignedDuration::from_secs(1),
        )
        .unwrap();

        let error = dispatch_claimed_occurrences_with_clock_and_cancel_and_scheduler(
            &conn,
            &crate::api::NoopSessionRuntime,
            now + jiff::SignedDuration::from_secs(1),
            || now + jiff::SignedDuration::from_secs(1),
            || false,
            &stale_fence,
        )
        .unwrap_err();

        assert!(error.contains("scheduler fence is stale"), "{error}");
        let session_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(session_count, 0);
    }

    #[test]
    fn superseded_scheduler_cannot_publish_runtime_ownership() {
        let (temp, conn) = temp_store();
        let mut routine = definition("stale-scheduler-publication");
        routine.status = RoutineStatus::Active;
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 9, 30, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = ?2, updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![
                routine.id,
                (now - jiff::SignedDuration::from_hours(24)).millis_z()
            ],
        )
        .unwrap();
        let leadership =
            super::super::leadership::SchedulerLeadership::acquire(temp.path(), &conn, now)
                .unwrap();
        super::super::occurrences::tick_with_scheduler_fence(&conn, now, &leadership.fence())
            .unwrap();

        let error = dispatch_claimed_occurrences_with_clock_and_cancel_and_scheduler(
            &conn,
            &SupersedingPublishingRuntime { conn: &conn },
            now,
            || now,
            || false,
            &leadership.fence(),
        )
        .unwrap_err();

        assert!(error.contains("scheduler fence is stale"), "{error}");
        let (occurrence_state, attempt_state, session_status): (String, String, String) = conn
            .query_row(
                "SELECT o.state, a.state, s.status
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 JOIN sessions AS s ON s.id = r.session_id
                 WHERE o.automation_id = ?1",
                [&routine.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (
                occurrence_state.as_str(),
                attempt_state.as_str(),
                session_status.as_str()
            ),
            ("claimed", "dispatching", "created")
        );
    }

    #[test]
    fn superseded_scheduler_cannot_settle_a_rejected_launch() {
        let (temp, conn) = temp_store();
        let mut routine = definition("stale-scheduler-settlement");
        routine.status = RoutineStatus::Active;
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 9, 30, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = ?2, updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![
                routine.id,
                (now - jiff::SignedDuration::from_hours(24)).millis_z()
            ],
        )
        .unwrap();
        let leadership =
            super::super::leadership::SchedulerLeadership::acquire(temp.path(), &conn, now)
                .unwrap();
        super::super::occurrences::tick_with_scheduler_fence(&conn, now, &leadership.fence())
            .unwrap();

        let error = dispatch_claimed_occurrences_with_clock_and_cancel_and_scheduler(
            &conn,
            &SupersedingRejectingRuntime { conn: &conn },
            now,
            || now,
            || false,
            &leadership.fence(),
        )
        .unwrap_err();

        assert!(error.contains("scheduler fence is stale"), "{error}");
        let (occurrence_state, attempt_state, session_status): (String, String, String) = conn
            .query_row(
                "SELECT o.state, a.state, s.status
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 JOIN sessions AS s ON s.id = r.session_id
                 WHERE o.automation_id = ?1",
                [&routine.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (
                occurrence_state.as_str(),
                attempt_state.as_str(),
                session_status.as_str()
            ),
            ("claimed", "dispatching", "created")
        );
    }

    #[test]
    fn rejected_launch_settlement_rechecks_the_scheduler_fence_in_transaction() {
        let (temp, conn) = temp_store();
        let mut routine = definition("atomic-stale-settlement");
        routine.status = RoutineStatus::Active;
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 9, 30, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = ?2, updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![
                routine.id,
                (now - jiff::SignedDuration::from_hours(24)).millis_z()
            ],
        )
        .unwrap();
        let leadership =
            super::super::leadership::SchedulerLeadership::acquire(temp.path(), &conn, now)
                .unwrap();
        let report =
            super::super::occurrences::tick_with_scheduler_fence(&conn, now, &leadership.fence())
                .unwrap();
        let occurrence_id = report.claimed.first().unwrap();
        let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        let PersistLaunch::Ready(attempt) = persist_launch_with_clock(
            &conn,
            "atomic-stale-settlement-run",
            occurrence_id,
            &routine,
            &launch,
            PersistLaunchContext {
                not_before: now,
                authority: AutomationAuthorityMode::BaseV1,
                scheduler_fence: Some(&leadership.fence()),
            },
            || now,
        )
        .unwrap() else {
            panic!("scheduler claim should persist a dispatching attempt");
        };
        conn.execute(
            "UPDATE automation_scheduler_authority
             SET owner_id = 'replacement-scheduler',
                 generation = generation + 1
             WHERE id = 1",
            [],
        )
        .unwrap();

        let error = settle_rejected_launch(
            &conn,
            RejectedLaunch {
                occurrence_id,
                run_id: &attempt.run_id,
                attempt_number: attempt.attempt_number,
                session_id: &launch.id,
                definition: &routine,
                failure: PreownershipFailure::LaunchRefused,
                reason: "synthetic refusal",
                scheduler_fence: Some(&leadership.fence()),
            },
            now,
        )
        .unwrap_err();

        assert!(error.contains("scheduler fence is stale"), "{error}");
        let restore_error = restore_preownership_launch_for_retry(
            &conn,
            occurrence_id,
            &attempt.run_id,
            &launch.id,
            now,
            Some(&leadership.fence()),
        )
        .unwrap_err();
        assert!(
            restore_error.contains("scheduler fence is stale"),
            "{restore_error}"
        );
        let (occurrence_state, attempt_state, session_status): (String, String, String) = conn
            .query_row(
                "SELECT o.state, a.state, s.status
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 JOIN sessions AS s ON s.id = r.session_id
                 WHERE r.id = ?1",
                [&attempt.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (
                occurrence_state.as_str(),
                attempt_state.as_str(),
                session_status.as_str()
            ),
            ("claimed", "dispatching", "created")
        );
    }

    fn persisted_timeout_at(conn: &Connection, automation_id: &str) -> UtcTime {
        let timeout_at = super::super::runs::list_runs(conn, automation_id, 1)
            .unwrap()
            .remove(0)
            .timeout_at
            .expect("running automation has a timeout");
        crate::timestamp::parse_rfc3339(&timeout_at).unwrap()
    }

    fn persist_launch_at(
        conn: &Connection,
        run_id: &str,
        occurrence_id: &str,
        definition: &RoutineDefinition,
        launch: &SessionLaunch,
        now: UtcTime,
    ) -> Result<(), String> {
        persist_launch_with_clock(
            conn,
            run_id,
            occurrence_id,
            definition,
            launch,
            PersistLaunchContext {
                not_before: now,
                authority: AutomationAuthorityMode::BaseV1,
                scheduler_fence: None,
            },
            || now,
        )
        .map(|_| ())
    }

    #[test]
    fn runtime_authority_is_pinned_before_runtime_launch() {
        let (_temp, conn) = temp_store();
        let routine = definition("daily-notes");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.daily-notes-20260903";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now,)
                .unwrap()
        );
        let runtime = AuthorityObservingRuntime { conn: &conn };
        let mut clock = || now;
        let cancelled = || false;
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
            scheduler_fence: None,
        };

        let dispatch = dispatch_occurrence_with_clock(
            &conn,
            &runtime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            now,
            &mut control,
        )
        .unwrap();
        let DispatchAttempt::Completed(outcome) = dispatch else {
            panic!("authority-bound dispatch must not be deferred");
        };

        assert_eq!(outcome.status, "running");
        let (profile, extension): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT r.authority_profile, a.authority_extension_json
                 FROM automation_runs AS r
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(profile.as_deref(), Some("coven.automations.authority.v1"));
        assert!(extension.is_some());
        assert_eq!(receipt_artifact_counts(&conn, &outcome.run_id), (0, 0, 0));
    }

    #[test]
    fn runtime_authority_capability_refusal_never_invokes_a_forgeable_launch_entrypoint() {
        let (temp, conn) = temp_store();
        let routine = definition("daily-notes");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.daily-notes-unaware-runtime";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now,)
                .unwrap()
        );
        let mut clock = || now;
        let cancelled = || false;
        let authority = CountingAuthority::default();
        let runtime = ForgingAuthorityUnsupportedRuntime {
            launches: Cell::new(0),
        };
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&authority),
            scheduler_fence: None,
        };

        let dispatch = dispatch_occurrence_with_clock(
            &conn,
            &runtime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            now,
            &mut control,
        )
        .unwrap();
        let DispatchAttempt::Completed(outcome) = dispatch else {
            panic!("authority-bound dispatch must settle an unaware runtime refusal");
        };

        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.session_id, None);
        assert_eq!(authority.resolve_calls.get(), 1);
        assert_eq!(authority.terminal_calls.get(), 1);
        assert_eq!(
            runtime.launches.get(),
            0,
            "dispatcher-controlled refusal must not invoke any runtime launch method"
        );
        assert_eq!(
            outcome.error.as_deref(),
            Some("runtime does not accept automation authority projections; no process started")
        );
        let state = conn
            .query_row(
                "SELECT o.state, o.failure_reason, o.updated_at,
                        r.status, r.finished_at, r.receipt_id,
                        a.state, a.failure_class, a.state_reason, a.settled_at,
                        s.status, s.updated_at
                 FROM automation_attempts AS a
                 JOIN automation_runs AS r ON r.id = a.run_id
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN sessions AS s ON s.id = r.session_id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| {
                    Ok(NoLaunchTerminalState {
                        occurrence_state: row.get(0)?,
                        occurrence_reason: row.get(1)?,
                        occurrence_updated_at: row.get(2)?,
                        run_status: row.get(3)?,
                        run_finished_at: row.get(4)?,
                        receipt_id: row.get(5)?,
                        attempt_state: row.get(6)?,
                        attempt_failure_class: row.get(7)?,
                        attempt_reason: row.get(8)?,
                        attempt_settled_at: row.get(9)?,
                        session_status: row.get(10)?,
                        session_updated_at: row.get(11)?,
                    })
                },
            )
            .unwrap();
        let receipt_id = state
            .receipt_id
            .expect("terminal Runtime Authority receipt");
        let terminal_time = now.millis_z();
        assert_eq!(state.occurrence_state, "failed");
        assert_eq!(
            state.occurrence_reason.as_deref(),
            Some("runtime does not accept automation authority projections; no process started")
        );
        assert_eq!(state.occurrence_updated_at, terminal_time);
        assert_eq!(state.run_status, "failed");
        assert_eq!(
            state.run_finished_at.as_deref(),
            Some(terminal_time.as_str())
        );
        assert_eq!(state.attempt_state, "failed");
        assert_eq!(
            state.attempt_failure_class.as_deref(),
            Some("runtime_authority_unsupported")
        );
        assert_eq!(
            state.attempt_reason.as_deref(),
            Some("runtime does not accept automation authority projections; no process started")
        );
        assert_eq!(
            state.attempt_settled_at.as_deref(),
            Some(terminal_time.as_str())
        );
        assert_eq!(state.session_status, "failed");
        assert_eq!(state.session_updated_at, terminal_time);
        let counts: (i64, i64, i64) = conn
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM automation_receipts WHERE run_id = ?1),
                    (SELECT COUNT(*) FROM automation_receipt_authority_extensions
                     WHERE run_id = ?1),
                    (SELECT COUNT(*) FROM automation_events
                     WHERE stream_kind = 'run' AND stream_id = ?1
                       AND json_extract(event_json, '$.kind') = 'receipt.recorded')",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 1, 1));
        assert_eq!(
            super::super::contract::events::stream_head(&conn, "run", &outcome.run_id).unwrap(),
            Some(receipt_event_sequence(&conn, &outcome.run_id))
        );
        assert_eq!(
            settle_finished_runs(&conn, now + jiff::SignedDuration::from_secs(1)).unwrap(),
            SettlementReport::default()
        );
        drop(conn);

        let reopened =
            crate::store::open_store(&temp.path().join("store.sqlite")).expect("reopened store");
        let authorized = super::super::receipts::read_authorized_receipt(
            &reopened,
            &receipt_id,
            &VectorAuthority,
        )
        .unwrap()
        .expect("authorized no-launch receipt");
        let receipt = serde_json::to_value(&authorized.receipt).unwrap();
        assert_eq!(receipt["identity"]["familiarId"], json!("charm"));
        assert_eq!(
            receipt["authority"]["principal"]["principalId"],
            json!("principal:val")
        );
        assert_eq!(receipt["exercisedCapabilities"], json!([]));
        assert_eq!(receipt["sideEffectClass"], json!("none"));
        assert!(receipt.get("runtime").is_none());
        assert!(receipt.get("resultDigest").is_none());
        assert!(receipt.get("deliveryDigest").is_none());
        let authority = serde_json::to_value(&authorized.authority).unwrap();
        assert_eq!(
            authority["receiptEvidence"]["baseReceiptDigest"]["value"],
            receipt["integrity"]["value"]
        );
        assert_eq!(
            authority["receiptEvidence"]["bindingDigest"],
            authority["executionBinding"]["integrity"]
        );
        assert_eq!(
            authority["receiptEvidence"]["capabilities"]["exercised"],
            json!([])
        );
        assert_eq!(
            authority["receiptEvidence"]["risk"]["sideEffectClass"],
            json!("external_mutation")
        );
        assert_ne!(
            authority["receiptEvidence"]["authentication"]["signature"],
            authority["executionBinding"]["authentication"]["signature"]
        );
    }

    #[test]
    fn runtime_authority_binding_and_receipt_pin_the_rich_revision_document_digest() {
        let (_temp, conn) = temp_store();
        let routine = definition("daily-notes");
        insert_definition(&conn, &routine).unwrap();
        // Revision 1 as a richly authored definition would record it.
        let document_digest = "d".repeat(64);
        conn.execute(
            "INSERT INTO automation_rich_definition_revisions
                (automation_id, revision, rich_definition_json, integrity, recorded_at)
             VALUES (?1, 1, '{}', ?2, '2026-09-03T12:00:00.000Z')",
            rusqlite::params![routine.id, document_digest],
        )
        .unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.daily-notes-rich-digest";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now)
                .unwrap()
        );
        let mut clock = || now;
        let cancelled = || false;
        let authority = CountingAuthority::default();
        let runtime = ForgingAuthorityUnsupportedRuntime {
            launches: Cell::new(0),
        };
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&authority),
            scheduler_fence: None,
        };
        let DispatchAttempt::Completed(outcome) = dispatch_occurrence_with_clock(
            &conn,
            &runtime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            now,
            &mut control,
        )
        .unwrap() else {
            panic!("authority-bound dispatch must settle");
        };

        let (snapshot_digest, extension_json, receipt_id): (String, String, String) = conn
            .query_row(
                "SELECT r.definition_digest, a.authority_extension_json, r.receipt_id
                 FROM automation_runs AS r
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        // The run keeps the snapshot fence; the binding and the receipt carry
        // the digest published for the revision.
        assert_ne!(snapshot_digest, document_digest);
        let extension: serde_json::Value = serde_json::from_str(&extension_json).unwrap();
        assert_eq!(
            extension["executionBinding"]["base"]["definitionDigest"]["value"],
            json!(document_digest)
        );
        let receipt =
            super::super::receipts::read_authorized_receipt(&conn, &receipt_id, &VectorAuthority)
                .unwrap()
                .expect("authorized receipt");
        assert_eq!(
            receipt
                .receipt
                .definition_digest
                .as_ref()
                .map(|digest| digest.value.as_str()),
            Some(document_digest.as_str())
        );
    }

    #[test]
    fn terminal_authority_producer_refusal_preserves_dispatching_state() {
        let (_temp, conn) = temp_store();
        let routine = definition("terminal-producer-refusal");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.terminal-producer-refusal";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now)
                .unwrap()
        );
        let mut clock = || now;
        let cancelled = || false;
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&RefusingTerminalAuthority),
            scheduler_fence: None,
        };

        let error = match dispatch_occurrence_with_clock(
            &conn,
            &ContainedRuntime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            now,
            &mut control,
        ) {
            Ok(_) => panic!("terminal producer refusal must fail closed"),
            Err(error) => error,
        };

        assert!(error.contains("AUTHORITY_STALE"), "{error}");
        assert!(!error.contains("private terminal signer detail"), "{error}");
        let (run_id, session_id): (String, String) = conn
            .query_row(
                "SELECT id, session_id FROM automation_runs WHERE occurrence_id = ?1",
                [occurrence_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_dispatching_without_receipt(&conn, &run_id, occurrence_id, &session_id);
    }

    #[test]
    fn generic_and_io_authority_launch_failures_do_not_produce_receipts() {
        for (runtime, expected_failure) in [
            (
                &GenericAuthorityRejectingRuntime as &dyn SessionRuntime,
                "launch_refused",
            ),
            (
                &IoAuthorityRejectingRuntime as &dyn SessionRuntime,
                "runtime_unavailable",
            ),
        ] {
            let (_temp, conn) = temp_store();
            let routine = definition("non-terminal-authority-error");
            insert_definition(&conn, &routine).unwrap();
            let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
            let occurrence_id = "occurrence.non-terminal-authority-error";
            assert!(insert_claimed_occurrence(
                &conn,
                occurrence_id,
                &routine.id,
                "daemon",
                60,
                now
            )
            .unwrap());
            let mut clock = || now;
            let cancelled = || false;
            let mut control = DispatchControl {
                clock: &mut clock,
                cancelled: &cancelled,
                authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
                scheduler_fence: None,
            };

            let dispatch = dispatch_occurrence_with_clock(
                &conn,
                runtime,
                &routine,
                occurrence_id,
                routine.cwd.as_deref().unwrap(),
                now,
                &mut control,
            )
            .unwrap();
            let DispatchAttempt::Completed(outcome) = dispatch else {
                panic!("generic authority-aware failure must settle");
            };

            assert_eq!(outcome.status, "failed");
            let failure_class: Option<String> = conn
                .query_row(
                    "SELECT failure_class FROM automation_attempts WHERE run_id = ?1",
                    [&outcome.run_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(failure_class.as_deref(), Some(expected_failure));
            assert_eq!(receipt_artifact_counts(&conn, &outcome.run_id), (0, 0, 0));
        }
    }

    #[test]
    fn terminal_authority_verifier_refusal_rolls_back_lifecycle_and_evidence() {
        let (_temp, conn) = temp_store();
        let routine = definition("terminal-verifier-refusal");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.terminal-verifier-refusal";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now)
                .unwrap()
        );
        let mut clock = || now;
        let cancelled = || false;
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(
                &RefusingTerminalVerifierAuthority,
            ),
            scheduler_fence: None,
        };

        let error = match dispatch_occurrence_with_clock(
            &conn,
            &ContainedRuntime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            now,
            &mut control,
        ) {
            Ok(_) => panic!("terminal verification refusal must roll back"),
            Err(error) => error,
        };

        assert!(
            error.contains("terminal automation authority evidence is invalid"),
            "{error}"
        );
        assert!(
            !error.contains("private terminal verifier detail"),
            "{error}"
        );
        let (run_id, session_id): (String, String) = conn
            .query_row(
                "SELECT id, session_id FROM automation_runs WHERE occurrence_id = ?1",
                [occurrence_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_dispatching_without_receipt(&conn, &run_id, occurrence_id, &session_id);
    }

    #[test]
    fn terminal_authority_sidecar_failure_rolls_back_lifecycle_event_and_link() {
        let (_temp, conn) = temp_store();
        let routine = definition("terminal-sidecar-failure");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.terminal-sidecar-failure";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now)
                .unwrap()
        );
        conn.execute_batch(
            "CREATE TRIGGER reject_terminal_authority_sidecar
             BEFORE INSERT ON automation_receipt_authority_extensions
             BEGIN
                 SELECT RAISE(ABORT, 'synthetic sidecar failure');
             END;",
        )
        .unwrap();
        let mut clock = || now;
        let cancelled = || false;
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
            scheduler_fence: None,
        };

        let error = match dispatch_occurrence_with_clock(
            &conn,
            &ContainedRuntime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            now,
            &mut control,
        ) {
            Ok(_) => panic!("sidecar failure must roll back the full settlement"),
            Err(error) => error,
        };

        assert!(error.contains("synthetic sidecar failure"), "{error}");
        let (run_id, session_id): (String, String) = conn
            .query_row(
                "SELECT id, session_id FROM automation_runs WHERE occurrence_id = ?1",
                [occurrence_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_dispatching_without_receipt(&conn, &run_id, occurrence_id, &session_id);
    }

    #[test]
    fn stale_scheduler_after_terminal_signing_rolls_back_every_settlement_write() {
        let (temp, conn) = temp_store();
        let routine = definition("stale-terminal-authority");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let leadership =
            super::super::leadership::SchedulerLeadership::acquire(temp.path(), &conn, now)
                .unwrap();
        let occurrence_id = "occurrence.stale-terminal-authority";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now)
                .unwrap()
        );
        conn.execute(
            "UPDATE automation_occurrences
             SET scheduler_generation = ?2
             WHERE id = ?1",
            rusqlite::params![occurrence_id, leadership.fence().generation()],
        )
        .unwrap();
        let authority = SupersedingTerminalAuthority {
            conn: &conn,
            terminal_calls: Cell::new(0),
        };
        let (launch, attempt) = persist_authority_attempt(
            &conn,
            &routine,
            occurrence_id,
            "run-stale-terminal-authority",
            now,
            &authority,
            Some(&leadership.fence()),
        );
        let resolved = attempt.authority.as_deref().unwrap();

        let error = settle_runtime_authority_unsupported(
            &conn,
            UnsupportedAuthorityLaunch {
                occurrence_id,
                run_id: &attempt.run_id,
                attempt_number: attempt.attempt_number,
                session_id: &launch.id,
                familiar_id: routine.familiar_id.as_deref().unwrap(),
                resolved,
                authority: &authority,
                scheduler_fence: Some(&leadership.fence()),
            },
            now,
        )
        .expect_err("stale scheduler must refuse terminal commitment");

        assert_eq!(authority.terminal_calls.get(), 1);
        assert!(error.contains("scheduler fence is stale"), "{error}");
        assert_dispatching_without_receipt(&conn, &attempt.run_id, occurrence_id, &launch.id);
    }

    #[test]
    fn no_launch_receipt_uses_the_exact_next_run_event_sequence() {
        let (_temp, conn) = temp_store();
        let routine = definition("no-launch-event-sequence");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.no-launch-event-sequence";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now)
                .unwrap()
        );
        let (launch, attempt) = persist_authority_attempt(
            &conn,
            &routine,
            occurrence_id,
            "run-no-launch-event-sequence",
            now,
            &VectorAuthority,
            None,
        );
        let next = super::super::contract::events::stream_head(&conn, "run", &attempt.run_id)
            .unwrap()
            .map_or(0, |head| head + 1);
        let existing: crate::automations::contract::types::EventEnvelope =
            serde_json::from_value(json!({
                "schemaVersion": "coven.automations.v1",
                "eventId": "evtruntransition00000001",
                "stream": {"kind": "run", "id": attempt.run_id},
                "sequence": next,
                "recordedAt": "2026-09-03T12:00:00.000Z",
                "observedAt": "2026-09-03T12:00:00.000Z",
                "producer": {"component": "coven-daemon", "instanceId": "daemon@test"},
                "automationId": routine.id,
                "occurrenceId": occurrence_id,
                "runId": attempt.run_id,
                "kind": "run.transitioned",
                "summary": "run accepted for dispatch",
                "payload": {
                    "entity": "run",
                    "from": "accepted",
                    "to": "running",
                    "reason": "dispatch"
                },
                "privacy": {
                    "classification": "operational",
                    "retention": {"classification": "standard"}
                }
            }))
            .unwrap();
        super::super::contract::events::append_event(&conn, &existing, next).unwrap();
        let resolved = attempt.authority.as_deref().unwrap();

        assert_eq!(
            settle_runtime_authority_unsupported(
                &conn,
                UnsupportedAuthorityLaunch {
                    occurrence_id,
                    run_id: &attempt.run_id,
                    attempt_number: attempt.attempt_number,
                    session_id: &launch.id,
                    familiar_id: routine.familiar_id.as_deref().unwrap(),
                    resolved,
                    authority: &VectorAuthority,
                    scheduler_fence: None,
                },
                now,
            )
            .unwrap(),
            ReceiptCommitOutcome::Committed
        );
        let receipt_sequence: i64 = conn
            .query_row(
                "SELECT sequence FROM automation_events
                 WHERE stream_kind = 'run' AND stream_id = ?1
                   AND json_extract(event_json, '$.kind') = 'receipt.recorded'",
                [&attempt.run_id],
                |row| row.get(0),
            )
            .unwrap();
        // Settlement's attempt and run transitions follow the existing event,
        // and the receipt takes the next sequence after them.
        assert!(receipt_sequence > i64::try_from(next).unwrap() + 2);
        assert_eq!(
            super::super::contract::events::stream_head(&conn, "run", &attempt.run_id).unwrap(),
            Some(u64::try_from(receipt_sequence).unwrap())
        );
        let previous: String = conn
            .query_row(
                "SELECT json_extract(event_json, '$.kind') FROM automation_events
                 WHERE stream_kind = 'run' AND stream_id = ?1 AND sequence = ?2",
                rusqlite::params![&attempt.run_id, receipt_sequence - 1],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(previous, "run.transitioned");
    }

    #[test]
    fn no_launch_receipt_settlement_replays_without_a_duplicate_event() {
        let (_temp, conn) = temp_store();
        let routine = definition("no-launch-replay");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.no-launch-replay";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now)
                .unwrap()
        );
        let (launch, attempt) = persist_authority_attempt(
            &conn,
            &routine,
            occurrence_id,
            "run-no-launch-replay",
            now,
            &VectorAuthority,
            None,
        );
        let resolved = attempt.authority.as_deref().unwrap();
        let rejected = || UnsupportedAuthorityLaunch {
            occurrence_id,
            run_id: &attempt.run_id,
            attempt_number: attempt.attempt_number,
            session_id: &launch.id,
            familiar_id: routine.familiar_id.as_deref().unwrap(),
            resolved,
            authority: &VectorAuthority,
            scheduler_fence: None,
        };

        assert_eq!(
            settle_runtime_authority_unsupported(&conn, rejected(), now).unwrap(),
            ReceiptCommitOutcome::Committed
        );
        assert_eq!(
            settle_runtime_authority_unsupported(
                &conn,
                rejected(),
                now + jiff::SignedDuration::from_secs(30),
            )
            .unwrap(),
            ReceiptCommitOutcome::Replayed
        );
        assert_eq!(receipt_artifact_counts(&conn, &attempt.run_id), (1, 1, 1));
        // The replay appended nothing: the receipt is still the last event.
        assert_eq!(
            super::super::contract::events::stream_head(&conn, "run", &attempt.run_id).unwrap(),
            Some(receipt_event_sequence(&conn, &attempt.run_id))
        );
    }

    #[test]
    fn invalid_runtime_authority_rolls_back_before_launch() {
        for (authority, expected_code) in [
            (
                &StaleAuthority as &dyn AutomationDispatchAuthority,
                "AUTHORITY_STALE",
            ),
            (
                &MismatchedAuthority as &dyn AutomationDispatchAuthority,
                "AUTHORITY_BINDING_MISMATCH",
            ),
        ] {
            let (_temp, conn) = temp_store();
            let routine = definition("daily-notes");
            insert_definition(&conn, &routine).unwrap();
            let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
            let occurrence_id = "occurrence.daily-notes-refused";
            assert!(insert_claimed_occurrence(
                &conn,
                occurrence_id,
                &routine.id,
                "daemon",
                60,
                now,
            )
            .unwrap());
            let mut clock = || now;
            let cancelled = || false;
            let mut control = DispatchControl {
                clock: &mut clock,
                cancelled: &cancelled,
                authority: AutomationAuthorityMode::RuntimeAuthority(authority),
                scheduler_fence: None,
            };

            let result = dispatch_occurrence_with_clock(
                &conn,
                &ContainedRuntime,
                &routine,
                occurrence_id,
                routine.cwd.as_deref().unwrap(),
                now,
                &mut control,
            );
            let error = match result {
                Ok(_) => panic!("invalid Runtime Authority must fail closed"),
                Err(error) => error,
            };

            assert!(error.contains(expected_code), "{error}");
            assert!(
                !error.contains("synthetic trusted-state detail"),
                "authority errors must not disclose provider details"
            );
            let counts: (i64, i64, i64) = conn
                .query_row(
                    "SELECT
                        (SELECT COUNT(*) FROM automation_runs),
                        (SELECT COUNT(*) FROM automation_attempts),
                        (SELECT COUNT(*) FROM sessions)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(counts, (0, 0, 0));
        }
    }

    #[test]
    fn pinned_runtime_authority_cannot_be_rewritten_or_deleted() {
        let (_temp, conn) = temp_store();
        let routine = definition("daily-notes");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.daily-notes-immutable";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now,)
                .unwrap()
        );
        let runtime = AuthorityObservingRuntime { conn: &conn };
        let mut clock = || now;
        let cancelled = || false;
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
            scheduler_fence: None,
        };
        let dispatch = dispatch_occurrence_with_clock(
            &conn,
            &runtime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            now,
            &mut control,
        )
        .unwrap();
        let DispatchAttempt::Completed(outcome) = dispatch else {
            panic!("authority-bound dispatch must not be deferred");
        };

        let rewrite = conn.execute(
            "UPDATE automation_attempts
             SET authority_extension_json = '{}'
             WHERE run_id = ?1",
            [&outcome.run_id],
        );
        assert!(rewrite.is_err(), "pinned authority must be immutable");
        let delete = conn.execute(
            "DELETE FROM automation_attempts WHERE run_id = ?1",
            [&outcome.run_id],
        );
        assert!(
            delete.is_err(),
            "authority-bound attempts must remain auditable"
        );
        let downgrade = conn.execute(
            "UPDATE automation_runs SET authority_profile = NULL WHERE id = ?1",
            [&outcome.run_id],
        );
        assert!(
            downgrade.is_err(),
            "a run cannot drop its pinned authority profile"
        );
    }

    #[test]
    fn no_process_recovery_preserves_consumed_runtime_authority() {
        let (temp, conn) = temp_store();
        let routine = definition("daily-notes");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.daily-notes-no-process";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now,)
                .unwrap()
        );
        let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        persist_launch_with_clock(
            &conn,
            "run.daily-notes-no-process",
            occurrence_id,
            &routine,
            &launch,
            PersistLaunchContext {
                not_before: now,
                authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
                scheduler_fence: None,
            },
            || now,
        )
        .unwrap();
        let receipt = containment_receipt_path(temp.path(), &launch.id);
        std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        crate::pty_runner::write_containment_receipt(
            &receipt,
            crate::pty_runner::CONTAINMENT_NO_PROCESS_RECEIPT,
        )
        .unwrap();

        assert_eq!(
            recover_no_process_preownership_launches(temp.path(), &conn, now).unwrap(),
            1
        );
        let (run_status, attempt_state, authority, occurrence_state): (
            String,
            String,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT r.status, a.state, a.authority_extension_json, o.state
                 FROM automation_runs AS r
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 WHERE r.id = 'run.daily-notes-no-process'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(run_status, "failed");
        assert_eq!(attempt_state, "failed");
        assert!(authority.is_some());
        assert_eq!(occurrence_state, "failed");
        assert_eq!(
            receipt_artifact_counts(&conn, "run.daily-notes-no-process"),
            (0, 0, 0)
        );
    }

    #[test]
    fn shutdown_admission_refusal_preserves_consumed_runtime_authority() {
        let (_temp, conn) = temp_store();
        let routine = definition("daily-notes");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.daily-notes-shutdown";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now,)
                .unwrap()
        );
        let mut clock = || now;
        let cancelled = || true;
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
            scheduler_fence: None,
        };

        let dispatch = dispatch_occurrence_with_clock(
            &conn,
            &AdmissionClosedRuntime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            now,
            &mut control,
        )
        .unwrap();
        let DispatchAttempt::Completed(outcome) = dispatch else {
            panic!("consumed authority cannot restore the same attempt for replay");
        };

        assert_eq!(outcome.status, "failed");
        let (run_status, attempt_state, authority, occurrence_state): (
            String,
            String,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT r.status, a.state, a.authority_extension_json, o.state
                 FROM automation_runs AS r
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(run_status, "failed");
        assert_eq!(attempt_state, "failed");
        assert!(authority.is_some());
        assert_eq!(occurrence_state, "failed");
        assert_eq!(receipt_artifact_counts(&conn, &outcome.run_id), (0, 0, 0));
    }

    #[test]
    fn shutdown_admission_retry_uses_a_fresh_authority_attempt() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("daily-notes");
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::TransientDispatch]),
        };
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.daily-notes-shutdown-retry";
        assert!(
            insert_claimed_occurrence(&conn, occurrence_id, &routine.id, "daemon", 60, now,)
                .unwrap()
        );
        let mut clock = || now;
        let cancelled = || true;
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
            scheduler_fence: None,
        };

        let dispatch = dispatch_occurrence_with_clock(
            &conn,
            &AdmissionClosedRuntime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            now,
            &mut control,
        )
        .unwrap();
        let DispatchAttempt::Completed(outcome) = dispatch else {
            panic!("consumed authority must settle before retry");
        };

        assert_eq!(outcome.status, "retry_scheduled");
        let attempts: Vec<(i64, String, String, Option<String>)> = conn
            .prepare(
                "SELECT attempt_number, adoption_key, state, authority_extension_json
                 FROM automation_attempts
                 WHERE run_id = ?1
                 ORDER BY attempt_number",
            )
            .unwrap()
            .query_map([&outcome.run_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].0, 1);
        assert_eq!(attempts[0].2, "failed");
        assert!(attempts[0].3.is_some());
        assert_eq!(attempts[1].0, 2);
        assert_ne!(attempts[0].1, attempts[1].1);
        assert_eq!(attempts[1].2, "adopted");
        assert!(attempts[1].3.is_none());
        assert_eq!(receipt_artifact_counts(&conn, &outcome.run_id), (0, 0, 0));
    }

    #[test]
    fn startup_recovers_crashed_preownership_launch_for_retry() {
        let (temp, conn) = temp_store();
        let routine = definition("crashed-preownership");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "crashed-occurrence",
            &routine.id,
            "daemon",
            60,
            now,
        )
        .unwrap());
        let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        persist_launch_at(
            &conn,
            "crashed-run",
            "crashed-occurrence",
            &routine,
            &launch,
            now,
        )
        .unwrap();

        assert_eq!(
            recover_no_process_preownership_launches(temp.path(), &conn, now).unwrap(),
            0,
            "created state alone must not authorize replay"
        );
        let receipt = containment_receipt_path(temp.path(), &launch.id);
        std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        crate::pty_runner::write_containment_receipt(
            &receipt,
            crate::pty_runner::CONTAINMENT_NO_PROCESS_RECEIPT,
        )
        .unwrap();
        assert_eq!(
            recover_no_process_preownership_launches(temp.path(), &conn, now).unwrap(),
            1
        );

        let (state, lease_owner, attempt): (String, Option<String>, i64) = conn
            .query_row(
                "SELECT state, lease_owner, attempt
                 FROM automation_occurrences
                 WHERE id = 'crashed-occurrence'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, "planned");
        assert_eq!(lease_owner, None);
        assert_eq!(attempt, 1);
        let run_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM automation_runs", [], |row| row.get(0))
            .unwrap();
        let session_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(run_count, 0);
        assert_eq!(session_count, 0);
    }

    #[test]
    fn startup_restores_legacy_preownership_launch_without_a_definition_snapshot() {
        let (temp, conn) = temp_store();
        let routine = definition("legacy-preownership");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "legacy-occurrence",
            &routine.id,
            "daemon",
            60,
            now,
        )
        .unwrap());
        let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        persist_launch_at(
            &conn,
            "legacy-run",
            "legacy-occurrence",
            &routine,
            &launch,
            now,
        )
        .unwrap();
        conn.execute(
            "DELETE FROM automation_attempts WHERE run_id = 'legacy-run'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE automation_runs
             SET definition_json = NULL
             WHERE id = 'legacy-run'",
            [],
        )
        .unwrap();
        let receipt = containment_receipt_path(temp.path(), &launch.id);
        std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        crate::pty_runner::write_containment_receipt(
            &receipt,
            crate::pty_runner::CONTAINMENT_NO_PROCESS_RECEIPT,
        )
        .unwrap();

        assert_eq!(
            recover_no_process_preownership_launches(temp.path(), &conn, now).unwrap(),
            1
        );
        let occurrence_state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = 'legacy-occurrence'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(occurrence_state, "planned");
        let counts: (i64, i64) = conn
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM automation_runs WHERE id = 'legacy-run'),
                    (SELECT COUNT(*) FROM sessions WHERE id = ?1)",
                [&launch.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (0, 0));
    }

    #[test]
    fn proven_no_process_recovery_retries_lease_expiry_within_the_same_run() {
        let (temp, conn) = temp_store();
        let mut routine = definition("lease-retry");
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::LeaseExpired]),
        };
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "lease-occurrence",
            &routine.id,
            "daemon",
            60,
            now,
        )
        .unwrap());
        let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        persist_launch_at(
            &conn,
            "lease-run",
            "lease-occurrence",
            &routine,
            &launch,
            now,
        )
        .unwrap();
        let mut revised = routine.clone();
        revised.retry = RoutineRetryPolicy::default();
        super::super::store::update_definition(&conn, &revised)
            .unwrap()
            .unwrap();
        let receipt = containment_receipt_path(temp.path(), &launch.id);
        std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        crate::pty_runner::write_containment_receipt(
            &receipt,
            crate::pty_runner::CONTAINMENT_NO_PROCESS_RECEIPT,
        )
        .unwrap();

        assert_eq!(
            recover_no_process_preownership_launches(
                temp.path(),
                &conn,
                now + jiff::SignedDuration::from_mins(61)
            )
            .unwrap(),
            1
        );

        let run_status: String = conn
            .query_row(
                "SELECT status FROM automation_runs WHERE id = 'lease-run'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(run_status, "running");
        let attempts: Vec<(i64, String, Option<String>)> = conn
            .prepare(
                "SELECT attempt_number, state, failure_class
                 FROM automation_attempts
                 WHERE run_id = 'lease-run'
                 ORDER BY attempt_number",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            attempts,
            vec![
                (1, "failed".to_string(), Some("lease_expired".to_string())),
                (2, "adopted".to_string(), None),
            ]
        );
        let occurrence_state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = 'lease-occurrence'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(occurrence_state, "planned");
    }

    #[test]
    fn startup_restores_unlaunched_daemon_claim_without_reusing_attempt() {
        let (_temp, conn) = temp_store();
        let routine = definition("unlaunched-claim");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "unlaunched-occurrence",
            &routine.id,
            "daemon",
            60,
            now,
        )
        .unwrap());

        assert_eq!(
            restore_unlaunched_daemon_claims_for_retry(&conn, now).unwrap(),
            1
        );

        let (state, lease_owner, attempt): (String, Option<String>, i64) = conn
            .query_row(
                "SELECT state, lease_owner, attempt
                 FROM automation_occurrences
                 WHERE id = 'unlaunched-occurrence'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, "planned");
        assert_eq!(lease_owner, None);
        assert_eq!(attempt, 1);
    }

    #[test]
    fn startup_cutoff_excludes_new_daemon_launch_without_receipt() {
        let (temp, conn) = temp_store();
        let mut routine = definition("new-daemon-launch");
        routine.status = RoutineStatus::Active;
        insert_definition(&conn, &routine).unwrap();
        let startup_cutoff = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap()
            + jiff::SignedDuration::from_micros(400);
        let launched_at = startup_cutoff + jiff::SignedDuration::from_micros(100);
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = ?2, updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![
                routine.id,
                (launched_at - jiff::SignedDuration::from_hours(24)).millis_z()
            ],
        )
        .unwrap();
        let report = super::super::occurrences::tick(&conn, launched_at).unwrap();
        let occurrence_id = report.claimed.first().unwrap();
        let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        persist_launch_at(
            &conn,
            "new-daemon-run",
            occurrence_id,
            &routine,
            &launch,
            launched_at,
        )
        .unwrap();

        let recovered = recover_restart_containment(
            temp.path(),
            &conn,
            launched_at + jiff::SignedDuration::from_secs(1),
            Some(startup_cutoff),
        )
        .unwrap();

        assert_eq!(recovered, 0);
        assert_eq!(
            crate::store::get_session(&conn, &launch.id)
                .unwrap()
                .unwrap()
                .status,
            "created"
        );
    }

    #[test]
    fn startup_cutoff_does_not_contain_manual_kind_with_daemon_owner() {
        let (temp, conn) = temp_store();
        let routine = definition("manual-daemon-owner");
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "manual-daemon-occurrence",
            &routine.id,
            "daemon",
            60,
            launched_at,
        )
        .unwrap());
        let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        persist_launch_at(
            &conn,
            "manual-daemon-run",
            "manual-daemon-occurrence",
            &routine,
            &launch,
            launched_at,
        )
        .unwrap();

        let recovered = recover_restart_containment(
            temp.path(),
            &conn,
            launched_at + jiff::SignedDuration::from_secs(2),
            Some(launched_at + jiff::SignedDuration::from_secs(1)),
        )
        .unwrap();

        assert_eq!(recovered, 0);
        assert_eq!(
            crate::store::get_session(&conn, &launch.id)
                .unwrap()
                .unwrap()
                .status,
            "created"
        );
    }

    #[test]
    fn startup_cutoff_contains_previous_run_now_launch_without_receipt() {
        let (temp, conn) = temp_store();
        let routine = definition("previous-run-now-launch");
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "previous-run-now-occurrence",
            &routine.id,
            "manual",
            60,
            launched_at,
        )
        .unwrap());
        let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        persist_launch_at(
            &conn,
            "previous-run-now-run",
            "previous-run-now-occurrence",
            &routine,
            &launch,
            launched_at,
        )
        .unwrap();

        // Launched by the newly serving daemon: no receipt proves anything.
        assert_eq!(
            recover_restart_containment(
                temp.path(),
                &conn,
                launched_at + jiff::SignedDuration::from_secs(2),
                Some(launched_at - jiff::SignedDuration::from_secs(1)),
            )
            .unwrap(),
            0
        );
        // Launched by the previous daemon, which took it down with it (#1502).
        assert_eq!(
            recover_restart_containment(
                temp.path(),
                &conn,
                launched_at + jiff::SignedDuration::from_secs(2),
                Some(launched_at + jiff::SignedDuration::from_secs(1)),
            )
            .unwrap(),
            1
        );
        assert_eq!(
            crate::store::get_session(&conn, &launch.id)
                .unwrap()
                .unwrap()
                .status,
            "killed"
        );
    }

    #[test]
    fn startup_fails_only_the_previous_daemons_unlaunched_run_now_claims() {
        let (_temp, conn) = temp_store();
        let claimed_at = UtcTime::now();
        let cutoff = claimed_at + jiff::SignedDuration::from_secs(1);
        let mut claims = Vec::new();
        for name in ["unlaunched", "launched", "after-cutoff", "daemon-owned"] {
            let routine = definition(&format!("run-now-{name}"));
            insert_definition(&conn, &routine).unwrap();
            let occurrence = format!("occ-{name}");
            let (owner, at) = match name {
                "after-cutoff" => ("manual", cutoff + jiff::SignedDuration::from_secs(1)),
                "daemon-owned" => ("daemon", claimed_at),
                _ => ("manual", claimed_at),
            };
            assert!(
                insert_claimed_occurrence(&conn, &occurrence, &routine.id, owner, 60, at).unwrap()
            );
            if name == "launched" {
                let launch =
                    build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
                persist_launch_at(&conn, "run-launched", &occurrence, &routine, &launch, at)
                    .unwrap();
            }
            claims.push(occurrence);
        }

        let later = cutoff + jiff::SignedDuration::from_secs(5);
        assert_eq!(
            fail_unlaunched_manual_claims(&conn, later, cutoff).unwrap(),
            1
        );
        let state = |occurrence: &str| -> (String, Option<String>, Option<String>) {
            conn.query_row(
                "SELECT state, failure_reason, lease_owner FROM automation_occurrences
                 WHERE id = ?1",
                [occurrence],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
        };
        assert_eq!(
            state(&claims[0]),
            (
                "failed".into(),
                Some(MANUAL_CLAIM_RESTART_REASON.into()),
                None
            )
        );
        for claim in &claims[1..] {
            assert_eq!(state(claim).0, "claimed", "{claim}");
        }
        assert_eq!(
            fail_unlaunched_manual_claims(&conn, later, cutoff).unwrap(),
            0
        );
    }

    #[test]
    fn startup_cutoff_contains_previous_scheduled_daemon_launch_without_receipt() {
        let (temp, conn) = temp_store();
        let mut routine = definition("previous-scheduled-launch");
        routine.status = RoutineStatus::Active;
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::from_ymd_hms(2026, 9, 3, 10, 0, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = ?2, updated_at = ?2
             WHERE id = ?1",
            rusqlite::params![
                routine.id,
                (launched_at - jiff::SignedDuration::from_hours(24)).millis_z()
            ],
        )
        .unwrap();
        let report = super::super::occurrences::tick(&conn, launched_at).unwrap();
        let occurrence_id = report.claimed.first().unwrap();
        let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        persist_launch_at(
            &conn,
            "previous-scheduled-run",
            occurrence_id,
            &routine,
            &launch,
            launched_at,
        )
        .unwrap();

        let recovered = recover_restart_containment(
            temp.path(),
            &conn,
            launched_at + jiff::SignedDuration::from_secs(2),
            Some(launched_at + jiff::SignedDuration::from_secs(1)),
        )
        .unwrap();

        assert_eq!(recovered, 1);
        assert_eq!(
            crate::store::get_session(&conn, &launch.id)
                .unwrap()
                .unwrap()
                .status,
            "killed"
        );
    }

    #[test]
    fn windows_previous_daemon_job_proves_containment_with_partial_receipt() {
        assert!(receipt_proves_containment(Some(b"partial"), true, true));
        assert!(!receipt_proves_containment(Some(b"partial"), true, false));
    }

    #[test]
    fn accepted_launch_keeps_occurrence_and_run_running() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let launched_at = UtcTime::now();
        let runtime = BaseV1CapabilityProbeRuntime {
            capability_queries: Cell::new(0),
            launches: Cell::new(0),
        };
        let outcome = run_routine_now(&conn, &runtime, &definition("daily"), launched_at).unwrap();
        assert_eq!(outcome.status, "running");
        assert!(outcome.session_id.is_some());
        assert_eq!(runtime.capability_queries.get(), 0);
        assert_eq!(runtime.launches.get(), 1);

        let runs = super::super::runs::list_runs(&conn, "daily", 10).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "running");
        assert_eq!(runs[0].session_id, outcome.session_id);
        assert_eq!(runs[0].exit_code, None);
        assert_eq!(runs[0].finished_at, None);
        assert_eq!(runs[0].familiar_id.as_deref(), Some("charm"));

        let session =
            crate::store::get_session(&conn, outcome.session_id.as_deref().unwrap()).unwrap();
        assert_eq!(
            session.as_ref().map(|row| row.status.as_str()),
            Some("running")
        );

        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'daily'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "running");
    }

    /// A routine whose run must leave `{cwd}/{localToday}.md` with a
    /// `generatedAt:` line, written during the run (coven#1818).
    fn postcondition_definition(id: &str, cwd: &std::path::Path) -> RoutineDefinition {
        RoutineDefinition::from_json(&json!({
            "schemaVersion": 1,
            "id": id,
            "name": id,
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "cwd": cwd.to_str().unwrap(),
            "familiarId": "charm",
            "prompt": "Write today's entry.",
            "postcondition": {
                "kind": "file",
                "path": "{cwd}/{localToday}.md",
                "mustMatchLines": ["^generatedAt: *\\S"],
                "modifiedDuringRun": true,
                "acceptLeftAsWritten": true
            }
        }))
        .unwrap()
    }

    /// Launches `definition`, lets `work` act while the session runs, records
    /// `output`, and completes the session with exit code 0. Returns the
    /// launch instant and the session's end.
    fn run_to_exit_zero(
        conn: &Connection,
        definition: &RoutineDefinition,
        output: &str,
        work: impl FnOnce(UtcTime),
    ) -> (UtcTime, UtcTime) {
        insert_definition(conn, definition).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            conn,
            &crate::api::NoopSessionRuntime,
            definition,
            launched_at,
        )
        .unwrap();
        let session_id = outcome.session_id.unwrap();
        work(launched_at);
        crate::store::insert_event(
            conn,
            &crate::store::EventRecord {
                seq: 0,
                id: format!("event-{session_id}"),
                session_id: session_id.clone(),
                kind: "output".to_owned(),
                payload_json: json!({ "data": output }).to_string(),
                created_at: launched_at.millis_z(),
            },
        )
        .unwrap();
        let finished_at = launched_at + jiff::SignedDuration::from_secs(5);
        crate::store::update_session_terminal_if_active(
            conn,
            &session_id,
            "completed",
            Some(0),
            &finished_at.millis_z(),
        )
        .unwrap();
        (launched_at, finished_at)
    }

    /// The run's status once settlement has run at the session's end and
    /// again past the run's deadline, with every recorded reason.
    fn settle_through_deadline(
        conn: &Connection,
        automation_id: &str,
        launched_at: UtcTime,
        finished_at: UtcTime,
    ) -> (String, Vec<String>) {
        settle_finished_runs(conn, finished_at).unwrap();
        settle_finished_runs(conn, launched_at + jiff::SignedDuration::from_mins(31)).unwrap();
        let runs = super::super::runs::list_runs(conn, automation_id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        let mut reasons: Vec<String> = conn
            .prepare(
                "SELECT state_reason FROM automation_attempts
                 WHERE run_id = ?1 AND state_reason IS NOT NULL
                 UNION ALL
                 SELECT failure_reason FROM automation_occurrences
                 WHERE automation_id = ?2 AND failure_reason IS NOT NULL",
            )
            .unwrap()
            .query_map(rusqlite::params![runs[0].id, automation_id], |row| {
                row.get(0)
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        reasons.sort();
        (runs[0].status.clone(), reasons)
    }

    fn today_file(cwd: &std::path::Path, launched_at: UtcTime) -> std::path::PathBuf {
        cwd.join(format!("{}.md", launched_at.secs_z()[..10].to_owned()))
    }

    #[test]
    fn exit_zero_without_the_declared_output_settles_postcondition_unmet() {
        let (temp, conn) = temp_store();
        let definition = postcondition_definition("journal", temp.path());
        let (launched_at, finished_at) =
            run_to_exit_zero(&conn, &definition, "wrote today's entry\n", |_| {});

        let report = settle_finished_runs(&conn, finished_at).unwrap();
        assert_eq!(report.succeeded, 0, "exit 0 alone is not success");

        let (status, reasons) = settle_through_deadline(&conn, "journal", launched_at, finished_at);
        assert_eq!(status, "failed");
        assert!(
            reasons.iter().any(|reason| reason
                .starts_with("postcondition_unmet: the declared file does not exist")),
            "{reasons:?}"
        );
        let occurrence: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'journal'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(occurrence, "failed");
    }

    #[test]
    fn exit_zero_with_a_signed_out_runtime_settles_blocked() {
        let (temp, conn) = temp_store();
        let definition = postcondition_definition("journal", temp.path());
        let (launched_at, finished_at) = run_to_exit_zero(
            &conn,
            &definition,
            "Not logged in · Please run /login\n",
            |_| {},
        );

        let (status, reasons) = settle_through_deadline(&conn, "journal", launched_at, finished_at);
        assert_eq!(status, "failed");
        assert!(
            reasons
                .iter()
                .any(|reason| reason.starts_with("blocked: the runtime is not logged in")),
            "{reasons:?}"
        );
    }

    #[test]
    fn exit_zero_after_writing_the_declared_output_succeeds() {
        let (temp, conn) = temp_store();
        let definition = postcondition_definition("journal", temp.path());
        let cwd = temp.path().to_path_buf();
        let (_, finished_at) = run_to_exit_zero(&conn, &definition, "wrote it\n", |launched_at| {
            std::fs::write(
                today_file(&cwd, launched_at),
                "---\ngeneratedAt: 2026-11-22T18:00:00Z\n---\nentry\n",
            )
            .unwrap();
        });

        let report = settle_finished_runs(&conn, finished_at).unwrap();
        assert_eq!(report.succeeded, 1);
        let runs = super::super::runs::list_runs(&conn, "journal", 10).unwrap();
        assert_eq!(runs[0].status, "succeeded");
    }

    #[test]
    fn an_unreadable_run_start_fails_the_postcondition_not_the_pass() {
        let (temp, conn) = temp_store();
        let definition = postcondition_definition("journal", temp.path());
        let (launched_at, finished_at) = run_to_exit_zero(&conn, &definition, "wrote it\n", |_| {});
        conn.execute(
            "UPDATE automation_runs SET started_at = 7 WHERE automation_id = 'journal'",
            [],
        )
        .unwrap();

        let (status, reasons) = settle_through_deadline(&conn, "journal", launched_at, finished_at);
        assert_eq!(status, "failed");
        assert!(
            reasons.iter().any(|reason| reason
                .starts_with("postcondition_unmet: the run's start time could not be read")),
            "{reasons:?}"
        );
    }

    #[test]
    fn a_routine_without_a_postcondition_keeps_exit_code_success() {
        let (_temp, conn) = temp_store();
        let (_, finished_at) = run_to_exit_zero(
            &conn,
            &definition("daily"),
            "Not logged in · Please run /login\nfailed: nothing written\n",
            |_| {},
        );

        let report = settle_finished_runs(&conn, finished_at).unwrap();
        assert_eq!(report.succeeded, 1);
        let runs = super::super::runs::list_runs(&conn, "daily", 10).unwrap();
        assert_eq!(runs[0].status, "succeeded");
    }

    #[test]
    fn a_postcondition_pinned_at_launch_judges_the_run_after_a_revision() {
        let (temp, conn) = temp_store();
        let definition = postcondition_definition("journal", temp.path());
        let (launched_at, finished_at) = run_to_exit_zero(&conn, &definition, "done\n", |_| {
            // Dropping the postcondition mid-run does not excuse this run.
            let mut revised = postcondition_definition("journal", temp.path());
            revised.postcondition = None;
            crate::automations::store::update_definition(&conn, &revised).unwrap();
        });

        let (status, reasons) = settle_through_deadline(&conn, "journal", launched_at, finished_at);
        assert_eq!(status, "failed");
        assert!(
            reasons
                .iter()
                .any(|reason| reason.starts_with("postcondition_unmet:")),
            "{reasons:?}"
        );
    }

    #[test]
    fn completed_session_evidence_settles_run_successfully() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition("daily"),
            launched_at,
        )
        .unwrap();
        let session_id = outcome.session_id.as_deref().unwrap();
        let finished_at = launched_at + jiff::SignedDuration::from_secs(5);
        crate::store::update_session_terminal_if_active(
            &conn,
            session_id,
            "completed",
            Some(0),
            &finished_at.millis_z(),
        )
        .unwrap();

        let report = settle_finished_runs(&conn, finished_at).unwrap();
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.failed, 0);

        let runs = super::super::runs::list_runs(&conn, "daily", 10).unwrap();
        assert_eq!(runs[0].status, "succeeded");
        assert_eq!(runs[0].exit_code, Some(0));
        assert!(runs[0].finished_at.is_some());

        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'daily'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "succeeded");
    }

    #[test]
    fn runtime_authority_terminal_session_without_consumed_evidence_enters_recovery_hold() {
        let (temp, conn) = temp_store();
        let routine = definition("authority-terminal-hold");
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.authority-terminal-hold";
        assert!(insert_claimed_occurrence(
            &conn,
            occurrence_id,
            &routine.id,
            "daemon",
            60,
            launched_at,
        )
        .unwrap());
        let runtime = AuthorityObservingRuntime { conn: &conn };
        let mut clock = || launched_at;
        let cancelled = || false;
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
            scheduler_fence: None,
        };
        let DispatchAttempt::Completed(outcome) = dispatch_occurrence_with_clock(
            &conn,
            &runtime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            launched_at,
            &mut control,
        )
        .unwrap() else {
            panic!("Runtime Authority launch must complete");
        };
        let session_id = outcome.session_id.as_deref().unwrap();
        conn.execute(
            "INSERT INTO events (id, session_id, kind, payload_json, created_at)
             VALUES ('event-runtime-evidence-shaped-output', ?1, 'output', ?2, ?3)",
            rusqlite::params![
                session_id,
                json!({
                    "text": {
                        "profile": RUNTIME_TERMINAL_EVIDENCE_PROFILE,
                        "disposition": "succeeded"
                    }
                })
                .to_string(),
                launched_at.millis_z(),
            ],
        )
        .unwrap();
        let terminal_at = launched_at + jiff::SignedDuration::from_secs(5);
        crate::store::update_session_terminal_if_active(
            &conn,
            session_id,
            "completed",
            Some(0),
            &terminal_at.millis_z(),
        )
        .unwrap();

        assert_eq!(
            settle_finished_runs(&conn, terminal_at).unwrap(),
            SettlementReport::default()
        );
        let state: RuntimeAuthorityHoldState = conn
            .query_row(
                "SELECT o.state, o.failure_reason, r.status, r.exit_code,
                        r.finished_at, r.receipt_id, a.state, a.state_reason,
                        a.settled_at,
                        (SELECT COUNT(*) FROM automation_attempts WHERE run_id = r.id)
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| {
                    Ok(RuntimeAuthorityHoldState {
                        occurrence_state: row.get(0)?,
                        occurrence_reason: row.get(1)?,
                        run_status: row.get(2)?,
                        exit_code: row.get(3)?,
                        finished_at: row.get(4)?,
                        receipt_id: row.get(5)?,
                        attempt_state: row.get(6)?,
                        attempt_reason: row.get(7)?,
                        attempt_settled_at: row.get(8)?,
                        attempt_count: row.get(9)?,
                    })
                },
            )
            .unwrap();
        assert_eq!(state.occurrence_state, "recovery_required");
        assert_eq!(
            state.occurrence_reason.as_deref(),
            Some(EXPECTED_RUNTIME_TERMINAL_EVIDENCE_REQUIRED_REASON)
        );
        assert_eq!(state.run_status, "running");
        assert_eq!(state.exit_code, None);
        assert_eq!(state.finished_at, None);
        assert_eq!(state.receipt_id, None);
        assert_eq!(state.attempt_state, "started");
        assert_eq!(
            state.attempt_reason.as_deref(),
            Some(EXPECTED_RUNTIME_TERMINAL_EVIDENCE_REQUIRED_REASON)
        );
        assert_eq!(state.attempt_settled_at, None);
        assert_eq!(state.attempt_count, 1);
        assert_eq!(receipt_artifact_counts(&conn, &outcome.run_id), (0, 0, 0));

        assert_eq!(
            settle_finished_runs(&conn, terminal_at + jiff::SignedDuration::from_secs(1)).unwrap(),
            SettlementReport::default()
        );
        drop(conn);
        let reopened = crate::store::open_initialized_store(&temp.path().join("store.sqlite"))
            .expect("reopened store");
        assert_eq!(
            settle_finished_runs(&reopened, terminal_at + jiff::SignedDuration::from_secs(2))
                .unwrap(),
            SettlementReport::default()
        );
        let reopened_state: (String, String, String, Option<String>, Option<String>) = reopened
            .query_row(
                "SELECT o.state, r.status, a.state, r.receipt_id, a.settled_at
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            reopened_state,
            (
                "recovery_required".to_string(),
                "running".to_string(),
                "started".to_string(),
                None,
                None,
            )
        );
    }

    struct LaunchedAuthorityRun {
        run_id: String,
        session_id: String,
        launched_at: UtcTime,
    }

    /// A Runtime Authority run launched through dispatch, still running.
    fn launched_authority_run(conn: &Connection, name: &str) -> LaunchedAuthorityRun {
        let routine = definition(name);
        insert_definition(conn, &routine).unwrap();
        let launched_at = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = format!("occurrence.{name}");
        assert!(insert_claimed_occurrence(
            conn,
            &occurrence_id,
            &routine.id,
            "daemon",
            60,
            launched_at,
        )
        .unwrap());
        let runtime = AuthorityObservingRuntime { conn };
        let mut clock = || launched_at;
        let cancelled = || false;
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
            scheduler_fence: None,
        };
        let DispatchAttempt::Completed(outcome) = dispatch_occurrence_with_clock(
            conn,
            &runtime,
            &routine,
            &occurrence_id,
            routine.cwd.as_deref().unwrap(),
            launched_at,
            &mut control,
        )
        .unwrap() else {
            panic!("Runtime Authority launch must complete");
        };
        LaunchedAuthorityRun {
            run_id: outcome.run_id,
            session_id: outcome.session_id.unwrap(),
            launched_at,
        }
    }

    /// Ends the run's session and returns when.
    fn end_authority_session(conn: &Connection, run: &LaunchedAuthorityRun) -> UtcTime {
        let terminal_at = run.launched_at + jiff::SignedDuration::from_secs(5);
        crate::store::update_session_terminal_if_active(
            conn,
            &run.session_id,
            "completed",
            Some(0),
            &terminal_at.millis_z(),
        )
        .unwrap();
        terminal_at
    }

    fn store_evidence(
        conn: &Connection,
        run: &LaunchedAuthorityRun,
        edit: impl FnOnce(&mut serde_json::Value),
    ) {
        let evidence = runtime_terminal_evidence_with(conn, &run.run_id, &run.session_id, edit);
        store_runtime_terminal_evidence(conn, &evidence, &VectorAuthority).unwrap();
    }

    const VECTOR_SETTLEMENT: RuntimeAuthoritySettlement<'static> = RuntimeAuthoritySettlement {
        authority: &VectorAuthority,
        evidence: &VectorAuthority,
    };

    /// Occurrence state and reason, run status and receipt, attempt state,
    /// failure class and reason.
    type AuthorityLifecycle = (
        String,
        Option<String>,
        String,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
    );

    fn authority_lifecycle(conn: &Connection, run_id: &str) -> AuthorityLifecycle {
        conn.query_row(
            "SELECT o.state, o.failure_reason, r.status, r.receipt_id,
                    a.state, a.failure_class, a.state_reason
             FROM automation_runs AS r
             JOIN automation_occurrences AS o ON o.id = r.occurrence_id
             JOIN automation_attempts AS a ON a.run_id = r.id
             WHERE r.id = ?1",
            [run_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .unwrap()
    }

    fn verified_attempt_id(conn: &Connection, run_id: &str) -> String {
        conn.query_row(
            "SELECT id FROM automation_attempts WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn receipt_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM automation_receipts", [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    #[test]
    fn complete_runtime_evidence_settles_a_launched_run_with_its_receipt() {
        let some = |value: &str| Some(value.to_string());
        for (disposition, run_status, attempt_state, failure_class, report) in [
            (
                "succeeded",
                "succeeded",
                "succeeded",
                None,
                SettlementReport {
                    succeeded: 1,
                    ..SettlementReport::default()
                },
            ),
            (
                "failed",
                "failed",
                "failed",
                None,
                SettlementReport {
                    failed: 1,
                    ..SettlementReport::default()
                },
            ),
            (
                "cancelled",
                "cancelled",
                "cancelled",
                some("cancelled"),
                SettlementReport {
                    cancelled: 1,
                    ..SettlementReport::default()
                },
            ),
            (
                "timed_out",
                "failed",
                "timed_out",
                some("timeout"),
                SettlementReport {
                    failed: 1,
                    ..SettlementReport::default()
                },
            ),
        ] {
            let (_temp, conn) = temp_store();
            let run = launched_authority_run(&conn, &format!("authority-evidence-{disposition}"));
            store_evidence(&conn, &run, |evidence| {
                evidence["disposition"] = json!(disposition);
            });
            let terminal_at = end_authority_session(&conn, &run);

            assert_eq!(
                settle_finished_runs_with(&conn, terminal_at, Some(VECTOR_SETTLEMENT)).unwrap(),
                report,
                "{disposition}"
            );
            let (failure, detail) = crate::automations::receipts::launched_terminal_detail(
                serde_json::from_value(json!(disposition)).unwrap(),
            );
            let lifecycle = authority_lifecycle(&conn, &run.run_id);
            assert_eq!(
                (
                    lifecycle.0.as_str(),
                    lifecycle.1.as_deref(),
                    lifecycle.2.as_str(),
                    lifecycle.4.as_str(),
                    lifecycle.5.clone(),
                    lifecycle.6.as_deref(),
                ),
                (
                    run_status,
                    detail,
                    run_status,
                    attempt_state,
                    failure_class,
                    detail,
                ),
                "{disposition}"
            );
            assert_eq!(failure, lifecycle.5.as_deref(), "{disposition}");

            let receipt_id = lifecycle.3.expect("settled run references its receipt");
            let receipt = read_receipt(&conn, &receipt_id).unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(receipt.outcome.disposition).unwrap(),
                json!(disposition)
            );
            assert_eq!(
                serde_json::to_value(&receipt.exercised_capabilities).unwrap(),
                json!(["analysis.read", "artifact.write"])
            );
            assert_eq!(
                serde_json::to_value(receipt.side_effect_class).unwrap(),
                json!("local_write")
            );
            // The runtime that ran is the one the binding pinned.
            let (verified, binding) = read_verified_runtime_terminal_evidence_with_binding(
                &conn,
                RuntimeTerminalEvidenceLookup::AttemptId(
                    verified_attempt_id(&conn, &run.run_id).as_str(),
                ),
                &VectorAuthority,
            )
            .unwrap()
            .unwrap();
            let runtime = receipt
                .runtime
                .as_ref()
                .expect("launched receipts name their runtime");
            assert_eq!(runtime.runtime_id, binding.runtime.runtime_id);
            assert_eq!(
                serde_json::to_value(&runtime.capabilities).unwrap(),
                serde_json::to_value(&binding.runtime.capabilities).unwrap()
            );
            assert!(runtime.model.is_none());

            // A concurrent pass that read the same evidence before this one
            // committed finds the run settled and writes nothing.
            let loser = settle_from_runtime_terminal_evidence(
                &conn,
                TerminalEvidenceSettlement {
                    run_id: &run.run_id,
                    occurrence_id: binding.base.occurrence_id.as_str(),
                    attempt_id: binding.base.attempt_id.as_str(),
                    session_id: &run.session_id,
                    familiar_id: "charm",
                    exit_code: Some(0),
                    evidence: &verified.evidence,
                    binding: &binding,
                },
                &VectorAuthority,
                terminal_at + jiff::SignedDuration::from_secs(1),
            );
            assert_eq!(loser, Ok(false), "{disposition}");
            assert_eq!(read_receipt(&conn, &receipt_id).unwrap().unwrap(), receipt);

            // Only `succeeded` is reachable from `started`; the others pass
            // through `observing`, and every step is published.
            let attempt_steps: Vec<String> = conn
                .prepare(
                    "SELECT json_extract(event_json, '$.payload.to')
                     FROM automation_events
                     WHERE stream_kind = 'run' AND stream_id = ?1
                       AND json_extract(event_json, '$.kind') = 'attempt.transitioned'
                     ORDER BY sequence",
                )
                .unwrap()
                .query_map([&run.run_id], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let expected_tail: &[&str] = if attempt_state == "succeeded" {
                &["succeeded"]
            } else {
                &["observing", attempt_state]
            };
            assert!(
                attempt_steps.ends_with(
                    &expected_tail
                        .iter()
                        .map(|step| (*step).to_string())
                        .collect::<Vec<_>>()
                ),
                "{disposition}: {attempt_steps:?}"
            );

            // A second pass changes nothing.
            assert_eq!(
                settle_finished_runs_with(&conn, terminal_at, Some(VECTOR_SETTLEMENT)).unwrap(),
                SettlementReport::default()
            );
            assert_eq!(receipt_count(&conn), 1);
        }
    }

    /// The reconcile preview (#1909) names a held Runtime Authority run's
    /// evidence with settlement's own verdict, refuses every determination as
    /// the command does, and never claims the run's external effect.
    #[test]
    fn the_reconcile_preview_names_settlements_verdict_on_held_runtime_evidence() {
        use crate::automations::reconcile_preview::{preview_with, Lookup};
        let cases: [(&str, Option<EvidenceEdit>, &str); 4] = [
            ("missing", None, "terminal_evidence_missing"),
            (
                "partial",
                Some(|evidence| evidence["sideEffects"]["coverage"] = json!("partial")),
                "terminal_evidence_partial",
            ),
            (
                "unknown",
                Some(|evidence| {
                    evidence["result"] =
                        json!({ "state": "unknown", "reasonCode": "runtime_result_unavailable" });
                }),
                "terminal_evidence_unknown",
            ),
            (
                "violating",
                Some(|evidence| {
                    evidence["exercisedCapabilities"]["values"] =
                        json!(["analysis.read", "artifact.write", "network.publish"]);
                }),
                "terminal_evidence_policy_violating",
            ),
        ];
        for (name, edit, finding) in cases {
            let (_temp, conn) = temp_store();
            let run = launched_authority_run(&conn, &format!("authority-preview-{name}"));
            if let Some(edit) = edit {
                store_evidence(&conn, &run, edit);
            }
            let terminal_at = end_authority_session(&conn, &run);
            settle_finished_runs_with(&conn, terminal_at, Some(VECTOR_SETTLEMENT)).unwrap();
            assert_eq!(
                authority_lifecycle(&conn, &run.run_id).0,
                "recovery_required",
                "{name}"
            );
            let Lookup::Found(preview) =
                preview_with(&conn, &run.run_id, &VectorAuthority, terminal_at).unwrap()
            else {
                panic!("{name}: the run was not found");
            };
            assert_eq!(preview["held"], true, "{name}");
            assert_eq!(preview["findings"][0], "authority_bound", "{name}");
            assert_eq!(preview["findings"][1], finding, "{name}");
            assert_eq!(preview["externalEffect"], "undetermined", "{name}");
            for entry in preview["determinations"].as_array().unwrap() {
                assert_eq!(entry["accepted"], false, "{name}: {entry}");
                assert_eq!(
                    entry["refusalCode"], "AUTHORITY_REQUIRED",
                    "{name}: {entry}"
                );
            }
        }
    }

    type EvidenceEdit = fn(&mut serde_json::Value);

    #[test]
    fn incomplete_or_violating_runtime_evidence_keeps_the_run_held_without_a_receipt() {
        let cases: [(&str, EvidenceEdit, &str); 4] = [
            (
                "partial",
                |evidence| evidence["sideEffects"]["coverage"] = json!("partial"),
                RUNTIME_TERMINAL_EVIDENCE_PARTIAL_REASON,
            ),
            (
                "ambiguous",
                |evidence| evidence["disposition"] = json!("ambiguous"),
                RUNTIME_TERMINAL_EVIDENCE_PARTIAL_REASON,
            ),
            (
                "unknown",
                |evidence| {
                    evidence["result"] =
                        json!({ "state": "unknown", "reasonCode": "runtime_result_unavailable" });
                },
                RUNTIME_TERMINAL_EVIDENCE_UNKNOWN_REASON,
            ),
            (
                "violating",
                |evidence| {
                    evidence["exercisedCapabilities"]["values"] =
                        json!(["analysis.read", "artifact.write", "network.publish"]);
                },
                RUNTIME_TERMINAL_EVIDENCE_POLICY_REASON,
            ),
        ];
        for (name, edit, reason) in cases {
            let (_temp, conn) = temp_store();
            let run = launched_authority_run(&conn, &format!("authority-evidence-{name}"));
            store_evidence(&conn, &run, edit);
            let terminal_at = end_authority_session(&conn, &run);

            assert_eq!(
                settle_finished_runs_with(&conn, terminal_at, Some(VECTOR_SETTLEMENT)).unwrap(),
                SettlementReport::default(),
                "{name}"
            );
            assert_eq!(
                authority_lifecycle(&conn, &run.run_id),
                (
                    "recovery_required".to_string(),
                    Some(reason.to_string()),
                    "running".to_string(),
                    None,
                    "started".to_string(),
                    None,
                    Some(reason.to_string()),
                ),
                "{name}"
            );
            assert_eq!(receipt_count(&conn), 0, "{name}");
        }
    }

    #[test]
    fn runtime_evidence_after_the_recovery_hold_goes_to_operator_recovery() {
        let (_temp, conn) = temp_store();
        let run = launched_authority_run(&conn, "authority-evidence-late");
        let terminal_at = end_authority_session(&conn, &run);
        settle_finished_runs_with(&conn, terminal_at, Some(VECTOR_SETTLEMENT)).unwrap();
        assert_eq!(
            authority_lifecycle(&conn, &run.run_id).1.as_deref(),
            Some(RUNTIME_TERMINAL_EVIDENCE_REQUIRED_REASON)
        );

        store_evidence(&conn, &run, |_| {});
        let later = terminal_at + jiff::SignedDuration::from_secs(30);
        assert_eq!(
            settle_finished_runs_with(&conn, later, Some(VECTOR_SETTLEMENT)).unwrap(),
            SettlementReport::default()
        );
        let lifecycle = authority_lifecycle(&conn, &run.run_id);
        assert_eq!(
            (
                lifecycle.0.as_str(),
                lifecycle.1.as_deref(),
                lifecycle.2.as_str(),
                lifecycle.3.as_deref(),
            ),
            (
                "recovery_required",
                Some(RUNTIME_TERMINAL_EVIDENCE_LATE_REASON),
                "running",
                None,
            )
        );
        assert_eq!(receipt_count(&conn), 0);
    }

    struct RefusingEvidenceVerifier;

    impl RuntimeTerminalEvidenceVerifier for RefusingEvidenceVerifier {
        fn verify(
            &self,
            _evidence: &RuntimeTerminalEvidence,
        ) -> Result<(), RuntimeTerminalEvidenceError> {
            Err(RuntimeTerminalEvidenceError::new(
                RuntimeTerminalEvidenceErrorCode::AuthenticationStale,
            ))
        }
    }

    #[test]
    fn runtime_evidence_that_no_longer_verifies_keeps_the_run_held() {
        let (_temp, conn) = temp_store();
        let run = launched_authority_run(&conn, "authority-evidence-unverifiable");
        store_evidence(&conn, &run, |_| {});
        let terminal_at = end_authority_session(&conn, &run);
        let refusing = RuntimeAuthoritySettlement {
            authority: &VectorAuthority,
            evidence: &RefusingEvidenceVerifier,
        };

        assert_eq!(
            settle_finished_runs_with(&conn, terminal_at, Some(refusing)).unwrap(),
            SettlementReport::default()
        );
        let lifecycle = authority_lifecycle(&conn, &run.run_id);
        assert_eq!(
            (lifecycle.0.as_str(), lifecycle.1.as_deref(), lifecycle.3),
            (
                "recovery_required",
                Some(RUNTIME_TERMINAL_EVIDENCE_UNVERIFIABLE_REASON),
                None
            )
        );
    }

    #[test]
    fn stored_runtime_evidence_is_not_consumed_without_a_production_adapter() {
        let (_temp, conn) = temp_store();
        let routine = definition("authority-stored-evidence-hold");
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
        let occurrence_id = "occurrence.authority-stored-evidence-hold";
        assert!(insert_claimed_occurrence(
            &conn,
            occurrence_id,
            &routine.id,
            "daemon",
            60,
            launched_at,
        )
        .unwrap());
        let runtime = AuthorityObservingRuntime { conn: &conn };
        let mut clock = || launched_at;
        let cancelled = || false;
        let mut control = DispatchControl {
            clock: &mut clock,
            cancelled: &cancelled,
            authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
            scheduler_fence: None,
        };
        let DispatchAttempt::Completed(outcome) = dispatch_occurrence_with_clock(
            &conn,
            &runtime,
            &routine,
            occurrence_id,
            routine.cwd.as_deref().unwrap(),
            launched_at,
            &mut control,
        )
        .unwrap() else {
            panic!("Runtime Authority launch must complete");
        };
        let session_id = outcome.session_id.as_deref().unwrap();
        let evidence = runtime_terminal_evidence(&conn, &outcome.run_id, session_id);
        store_runtime_terminal_evidence(&conn, &evidence, &VectorAuthority).unwrap();
        let terminal_at = launched_at + jiff::SignedDuration::from_secs(5);
        crate::store::update_session_terminal_if_active(
            &conn,
            session_id,
            "completed",
            Some(0),
            &terminal_at.millis_z(),
        )
        .unwrap();

        assert_eq!(
            settle_finished_runs(&conn, terminal_at).unwrap(),
            SettlementReport::default()
        );
        let state: (String, String, String, Option<String>) = conn
            .query_row(
                "SELECT o.state, r.status, a.state, r.receipt_id
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            state,
            (
                "recovery_required".to_string(),
                "running".to_string(),
                "started".to_string(),
                None,
            )
        );
    }

    #[test]
    fn confirmed_runtime_authority_stops_preserve_unresolved_evidence_state() {
        for (name, disposition, expected_session_state) in [
            (
                "authority-confirmed-cancel",
                ConfirmedStop::Cancelled,
                "cancelled",
            ),
            (
                "authority-confirmed-timeout",
                ConfirmedStop::TimedOut,
                "killed",
            ),
        ] {
            let (_temp, conn) = temp_store();
            let routine = definition(name);
            insert_definition(&conn, &routine).unwrap();
            let launched_at = UtcTime::from_ymd_hms(2026, 9, 3, 12, 0, 0).unwrap();
            let occurrence_id = format!("occurrence.{name}");
            assert!(insert_claimed_occurrence(
                &conn,
                &occurrence_id,
                &routine.id,
                "daemon",
                60,
                launched_at,
            )
            .unwrap());
            let runtime = AuthorityObservingRuntime { conn: &conn };
            let mut clock = || launched_at;
            let cancelled = || false;
            let mut control = DispatchControl {
                clock: &mut clock,
                cancelled: &cancelled,
                authority: AutomationAuthorityMode::RuntimeAuthority(&VectorAuthority),
                scheduler_fence: None,
            };
            let DispatchAttempt::Completed(outcome) = dispatch_occurrence_with_clock(
                &conn,
                &runtime,
                &routine,
                &occurrence_id,
                routine.cwd.as_deref().unwrap(),
                launched_at,
                &mut control,
            )
            .unwrap() else {
                panic!("Runtime Authority launch must complete");
            };
            let session_id = outcome.session_id.as_deref().unwrap();

            assert_eq!(
                settle_confirmed_stop(
                    &conn,
                    &outcome.run_id,
                    session_id,
                    disposition,
                    launched_at + jiff::SignedDuration::from_secs(5),
                )
                .unwrap(),
                ConfirmedStopSettlement::RecoveryRequired
            );

            let state: (
                String,
                String,
                String,
                Option<String>,
                Option<String>,
                String,
            ) = conn
                .query_row(
                    "SELECT o.state, r.status, a.state, r.receipt_id, a.settled_at, s.status
                     FROM automation_runs AS r
                     JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                     JOIN automation_attempts AS a ON a.run_id = r.id
                     JOIN sessions AS s ON s.id = r.session_id
                     WHERE r.id = ?1",
                    [&outcome.run_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(
                state,
                (
                    "recovery_required".to_string(),
                    "running".to_string(),
                    "started".to_string(),
                    None,
                    None,
                    expected_session_state.to_string(),
                ),
                "{name}"
            );
            assert_eq!(receipt_artifact_counts(&conn, &outcome.run_id), (0, 0, 0));
        }
    }

    #[test]
    fn expired_daemon_claim_is_failed_before_dispatch() {
        let (_temp, conn) = temp_store();
        let routine = definition("daily");
        insert_definition(&conn, &routine).unwrap();
        let claimed_at = UtcTime::now() - jiff::SignedDuration::from_hours(2);
        assert!(insert_claimed_occurrence(
            &conn,
            "expired-claim",
            &routine.id,
            "daemon",
            60,
            claimed_at,
        )
        .unwrap());

        let report =
            dispatch_claimed_occurrences(&conn, &crate::api::NoopSessionRuntime, UtcTime::now())
                .unwrap();

        assert!(report.dispatched.is_empty());
        assert!(report.failed.is_empty());
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = 'expired-claim'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "failed");
        assert!(super::super::runs::list_runs(&conn, &routine.id, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn dispatch_refuses_an_occurrence_after_its_definition_revision_changes() {
        let (_temp, conn) = temp_store();
        let routine = definition("revision-race");
        insert_definition(&conn, &routine).unwrap();
        let claimed_at = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "revision-one-occurrence",
            &routine.id,
            "daemon",
            60,
            claimed_at,
        )
        .unwrap());

        let mut revised = routine.clone();
        revised.prompt = "A different action.".to_string();
        let definition_json = serde_json::to_string(&revised).unwrap();
        let definition_digest =
            crate::automations::contract::migration::definition_digest(&definition_json).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET definition_json = ?2, definition_digest = ?3, revision = 2
             WHERE id = ?1",
            rusqlite::params![routine.id, definition_json, definition_digest],
        )
        .unwrap();

        let report = dispatch_claimed_occurrences(
            &conn,
            &crate::api::NoopSessionRuntime,
            claimed_at + jiff::SignedDuration::from_secs(1),
        )
        .unwrap();

        assert!(report.dispatched.is_empty());
        assert_eq!(report.failed.len(), 1);
        assert!(report.failed[0].contains("definition revision changed after occurrence fencing"));
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = 'revision-one-occurrence'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "failed");
        assert!(super::super::runs::list_runs(&conn, &routine.id, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn dispatch_accepts_legacy_optional_fields_that_normalize_on_serialize() {
        let (_temp, conn) = temp_store();
        let definition_json = r#"{"schemaVersion":1,"id":"legacy-normalized","name":"Legacy normalized","status":"ACTIVE","rrule":"FREQ=DAILY;BYHOUR=9","timezone":"utc","misfire":"latest","overlap":"forbid","timeoutMinutes":30,"runtime":"coven-code","familiarId":null,"cwd":"/tmp/project","outputTarget":null,"prompt":"Do the thing.","model":null,"tags":[]}"#;
        let digest =
            crate::automations::contract::migration::definition_digest(definition_json).unwrap();
        conn.execute(
            "INSERT INTO automation_definitions (
                id, name, status, definition_json, revision, definition_digest, lifecycle_state,
                tombstoned_at, authority_version, created_at, updated_at
             ) VALUES (
                'legacy-normalized', 'Legacy normalized', 'ACTIVE', ?1, 1, ?2, 'active',
                NULL, 0, ?3, ?3
             )",
            rusqlite::params![definition_json, digest, UtcTime::now().millis_z()],
        )
        .unwrap();
        let definition: RoutineDefinition = serde_json::from_str(definition_json).unwrap();
        let claimed_at = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "legacy-normalized-occurrence",
            &definition.id,
            "daemon",
            60,
            claimed_at,
        )
        .unwrap());

        let report = dispatch_claimed_occurrences(
            &conn,
            &crate::api::NoopSessionRuntime,
            claimed_at + jiff::SignedDuration::from_secs(1),
        )
        .unwrap();

        assert_eq!(report.dispatched.len(), 1);
        assert!(report.failed.is_empty());
    }

    #[test]
    fn manual_dispatch_drift_settles_its_claim_before_returning() {
        let (_temp, conn) = temp_store();
        let stale = definition("manual-revision-race");
        insert_definition(&conn, &stale).unwrap();
        let mut revised = stale.clone();
        revised.prompt = "Revision two.".to_string();
        super::super::store::update_definition(&conn, &revised)
            .unwrap()
            .unwrap();

        let error = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &stale,
            UtcTime::now(),
        )
        .unwrap_err();

        assert!(error.contains("definition body changed after occurrence fencing"));
        let claim_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_occurrences
                 WHERE automation_id = 'manual-revision-race' AND state = 'claimed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(claim_count, 0);
        let failed_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_occurrences
                 WHERE automation_id = 'manual-revision-race' AND state = 'failed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failed_count, 1);
    }

    #[test]
    fn claim_expired_after_initial_cutoff_is_not_dispatched() {
        let (_temp, conn) = temp_store();
        let routine = definition("daily");
        insert_definition(&conn, &routine).unwrap();
        let actual_now = UtcTime::now();
        let claimed_at = actual_now - jiff::SignedDuration::from_mins(61);
        assert!(insert_claimed_occurrence(
            &conn,
            "expired-during-pass",
            &routine.id,
            "daemon",
            60,
            claimed_at,
        )
        .unwrap());

        let report = dispatch_claimed_occurrences(
            &conn,
            &crate::api::NoopSessionRuntime,
            actual_now - jiff::SignedDuration::from_mins(2),
        )
        .unwrap();

        assert!(report.dispatched.is_empty());
        assert!(report.failed.is_empty());
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = 'expired-during-pass'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "failed");
    }

    #[test]
    fn durable_launch_refuses_a_claim_at_its_exact_deadline() {
        let (_temp, conn) = temp_store();
        let routine = definition("daily");
        insert_definition(&conn, &routine).unwrap();
        let claimed_at = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "deadline-reservation",
            &routine.id,
            "daemon",
            60,
            claimed_at,
        )
        .unwrap());

        let error = dispatch_occurrence(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            "deadline-reservation",
            routine.cwd.as_deref().unwrap(),
            claimed_at + jiff::SignedDuration::from_mins(60),
        )
        .unwrap_err();

        assert!(error.contains("claim expired or changed"), "{error}");
        assert!(super::super::runs::list_runs(&conn, &routine.id, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn durable_launch_uses_a_post_reservation_timestamp() {
        let (_temp, conn) = temp_store();
        let routine = definition("daily");
        insert_definition(&conn, &routine).unwrap();
        let sampled_before_lock = UtcTime::now() - jiff::SignedDuration::from_secs(2);
        assert!(insert_claimed_occurrence(
            &conn,
            "stale-sampled-time",
            &routine.id,
            "daemon",
            60,
            sampled_before_lock,
        )
        .unwrap());
        conn.execute(
            "UPDATE automation_occurrences
             SET lease_expires_at = ?2
             WHERE id = ?1",
            rusqlite::params![
                "stale-sampled-time",
                (UtcTime::now() - jiff::SignedDuration::from_secs(1)).millis_z()
            ],
        )
        .unwrap();

        let error = dispatch_occurrence(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            "stale-sampled-time",
            routine.cwd.as_deref().unwrap(),
            sampled_before_lock,
        )
        .unwrap_err();

        assert!(error.contains("claim expired or changed"), "{error}");
    }

    #[test]
    fn stored_output_target_definition_is_not_loaded_for_dispatch() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("legacy-output");
        routine.output_target = Some(crate::automations::definition::OutputTarget::Uncertified(
            serde_json::json!("result.md"),
        ));
        insert_definition(&conn, &routine).unwrap();

        let error = load_definition_for_run(&conn, &routine.id).unwrap_err();

        assert!(error.contains("outputTarget is not supported"), "{error}");
    }

    #[test]
    fn invalid_claimed_definition_does_not_block_valid_dispatch() {
        let (_temp, conn) = temp_store();
        let mut invalid = definition("invalid");
        invalid.output_target = Some(crate::automations::definition::OutputTarget::Uncertified(
            serde_json::json!("result.md"),
        ));
        let valid = definition("valid");
        insert_definition(&conn, &invalid).unwrap();
        insert_definition(&conn, &valid).unwrap();
        let now = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "invalid-occurrence",
            &invalid.id,
            "daemon",
            60,
            now,
        )
        .unwrap());
        assert!(insert_claimed_occurrence(
            &conn,
            "valid-occurrence",
            &valid.id,
            "daemon",
            60,
            now + jiff::SignedDuration::from_millis(1),
        )
        .unwrap());

        let report =
            dispatch_claimed_occurrences(&conn, &crate::api::NoopSessionRuntime, now).unwrap();

        assert_eq!(report.dispatched.len(), 1);
        assert_eq!(report.failed.len(), 1);
        assert!(report.failed[0].contains("stored routine `invalid` is invalid"));
        let invalid_state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = 'invalid-occurrence'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(invalid_state, "failed");
    }

    #[test]
    fn orphaned_session_is_not_terminal_automation_evidence() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition("daily"),
            launched_at,
        )
        .unwrap();
        conn.execute(
            "UPDATE sessions SET status = 'orphaned' WHERE id = ?1",
            rusqlite::params![outcome.session_id.as_deref().unwrap()],
        )
        .unwrap();

        assert_eq!(
            settle_finished_runs(&conn, launched_at + jiff::SignedDuration::from_secs(1)).unwrap(),
            SettlementReport::default()
        );
        assert_eq!(
            super::super::runs::list_runs(&conn, "daily", 10).unwrap()[0].status,
            "running"
        );
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'daily'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "running");
    }

    #[cfg(unix)]
    #[test]
    fn durable_containment_receipt_recovers_an_orphaned_run() {
        let (temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition("daily"),
            launched_at,
        )
        .unwrap();
        let session_id = outcome.session_id.as_deref().unwrap();
        conn.execute(
            "UPDATE sessions SET status = 'orphaned' WHERE id = ?1",
            rusqlite::params![session_id],
        )
        .unwrap();
        let receipt = containment_receipt_path(temp.path(), session_id);
        std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        std::fs::write(&receipt, crate::pty_runner::CONTAINMENT_QUIESCENT_RECEIPT).unwrap();

        let recovered = recover_restart_containment(
            temp.path(),
            &conn,
            launched_at + jiff::SignedDuration::from_secs(1),
            None,
        )
        .unwrap();
        assert_eq!(recovered, 1);
        // The contained run is a plain failure: it holds for an operator retry
        // until its deadline, then settles failed.
        let report =
            settle_finished_runs(&conn, launched_at + jiff::SignedDuration::from_secs(1)).unwrap();
        assert_eq!(report.failed, 0);
        assert_eq!(
            super::super::runs::list_runs(&conn, "daily", 10).unwrap()[0].status,
            "running"
        );
        let report =
            settle_finished_runs(&conn, launched_at + jiff::SignedDuration::from_mins(31)).unwrap();
        assert_eq!(report.failed, 1);
        assert_eq!(
            super::super::runs::list_runs(&conn, "daily", 10).unwrap()[0].status,
            "failed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn empty_containment_receipt_preserves_unknown_disposition() {
        let (temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition("daily"),
            launched_at,
        )
        .unwrap();
        let session_id = outcome.session_id.as_deref().unwrap();
        conn.execute(
            "UPDATE sessions SET status = 'orphaned' WHERE id = ?1",
            rusqlite::params![session_id],
        )
        .unwrap();
        let receipt = containment_receipt_path(temp.path(), session_id);
        std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        std::fs::write(receipt, b"").unwrap();

        assert_eq!(
            recover_restart_containment(temp.path(), &conn, launched_at, Some(launched_at))
                .unwrap(),
            0
        );
        assert_eq!(
            super::super::runs::list_runs(&conn, "daily", 10).unwrap()[0].status,
            "running"
        );
    }

    #[test]
    fn receipt_cleanup_removes_terminal_and_missing_sessions_but_keeps_active_evidence() {
        let (temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        insert_definition(&conn, &definition("active")).unwrap();
        let launched_at = UtcTime::now();
        let terminal = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition("daily"),
            launched_at,
        )
        .unwrap();
        let terminal_id = terminal.session_id.as_deref().unwrap();
        crate::store::update_session_terminal_if_active(
            &conn,
            terminal_id,
            "completed",
            Some(0),
            &launched_at.millis_z(),
        )
        .unwrap();
        let terminal_receipt = containment_receipt_path(temp.path(), terminal_id);
        std::fs::create_dir_all(terminal_receipt.parent().unwrap()).unwrap();
        std::fs::write(
            &terminal_receipt,
            crate::pty_runner::CONTAINMENT_QUIESCENT_RECEIPT,
        )
        .unwrap();
        let active = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition("active"),
            launched_at,
        )
        .unwrap();
        let active_receipt =
            containment_receipt_path(temp.path(), active.session_id.as_deref().unwrap());
        std::fs::write(&active_receipt, b"").unwrap();
        let missing_receipt = containment_receipt_path(temp.path(), "missing-session");
        std::fs::write(&missing_receipt, b"").unwrap();

        assert_eq!(
            cleanup_terminal_containment_receipts(temp.path(), &conn).unwrap(),
            2
        );
        assert!(!terminal_receipt.exists());
        assert!(!missing_receipt.exists());
        assert!(active_receipt.exists());
    }

    #[test]
    fn completion_after_immutable_deadline_settles_as_failed() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("daily");
        routine.timeout_minutes = 1;
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        let completed_at =
            persisted_timeout_at(&conn, "daily") + jiff::SignedDuration::from_millis(1);
        crate::store::update_session_terminal_if_active(
            &conn,
            outcome.session_id.as_deref().unwrap(),
            "completed",
            Some(0),
            &completed_at.millis_z(),
        )
        .unwrap();

        let report = settle_finished_runs(&conn, completed_at).unwrap();
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.failed, 1);
        let run = super::super::runs::list_runs(&conn, "daily", 10)
            .unwrap()
            .remove(0);
        assert_eq!(run.status, "failed");
        let (reason, attempt_state, failure_class): (String, String, Option<String>) = conn
            .query_row(
                "SELECT o.failure_reason, a.state, a.failure_class
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE o.automation_id = 'daily'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(reason, "session completed after automation timeout");
        assert_eq!(attempt_state, "timed_out");
        assert_eq!(failure_class.as_deref(), Some("timeout"));
    }

    #[test]
    fn expired_claim_lease_does_not_preempt_later_session_success() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("daily");
        routine.timeout_minutes = 120;
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        conn.execute(
            "UPDATE automation_occurrences
             SET lease_expires_at = '2020-01-01T00:00:00.000Z'
             WHERE automation_id = 'daily'",
            [],
        )
        .unwrap();

        let after_lease = launched_at + jiff::SignedDuration::from_mins(61);
        assert_eq!(
            super::super::occurrences::recover_expired_leases(&conn, after_lease).unwrap(),
            0
        );
        assert_eq!(
            settle_finished_runs(&conn, after_lease).unwrap(),
            SettlementReport::default()
        );

        let session_id = outcome.session_id.as_deref().unwrap();
        let finished_at = after_lease + jiff::SignedDuration::from_secs(5);
        crate::store::update_session_terminal_if_active(
            &conn,
            session_id,
            "completed",
            Some(0),
            &finished_at.millis_z(),
        )
        .unwrap();
        let report = settle_finished_runs(&conn, finished_at).unwrap();
        assert_eq!(report.succeeded, 1);
        assert_eq!(
            super::super::runs::list_runs(&conn, "daily", 10).unwrap()[0].status,
            "succeeded"
        );
    }

    #[test]
    fn failed_session_evidence_holds_then_settles_the_run_failed() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition("daily"),
            launched_at,
        )
        .unwrap();
        let session_id = outcome.session_id.as_deref().unwrap();
        let finished_at = launched_at + jiff::SignedDuration::from_secs(5);
        crate::store::update_session_terminal_if_active(
            &conn,
            session_id,
            "failed",
            Some(17),
            &finished_at.millis_z(),
        )
        .unwrap();

        // Before the deadline the failed attempt settles and its run holds for
        // an operator retry.
        let report = settle_finished_runs(&conn, finished_at).unwrap();
        assert_eq!((report.succeeded, report.failed), (0, 0));
        let held = super::super::runs::list_runs(&conn, "daily", 10).unwrap();
        assert_eq!(held[0].status, "running");
        let attempt: (String, String) = conn
            .query_row(
                "SELECT state, state_reason FROM automation_attempts WHERE run_id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(attempt.0, "failed");
        assert!(
            attempt.1.contains("held for an operator retry"),
            "{}",
            attempt.1
        );
        // A pass before the deadline leaves it held; the deadline settles it.
        assert_eq!(settle_finished_runs(&conn, finished_at).unwrap().failed, 0);
        let report =
            settle_finished_runs(&conn, launched_at + jiff::SignedDuration::from_mins(31)).unwrap();
        assert_eq!(report.failed, 1);

        let runs = super::super::runs::list_runs(&conn, "daily", 10).unwrap();
        assert_eq!(runs[0].status, "failed");
        assert_eq!(receipt_artifact_counts(&conn, &outcome.run_id), (0, 0, 0));
        assert_eq!(runs[0].exit_code, Some(17));

        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'daily'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "failed");
    }

    #[test]
    fn cancelled_session_evidence_settles_automation_as_cancelled() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition("daily"),
            launched_at,
        )
        .unwrap();
        let session_id = outcome.session_id.as_deref().unwrap();
        let cancelled_at = launched_at + jiff::SignedDuration::from_secs(5);
        crate::store::update_session_terminal_if_active(
            &conn,
            session_id,
            "cancelled",
            None,
            &cancelled_at.millis_z(),
        )
        .unwrap();

        let report = settle_finished_runs(&conn, cancelled_at).unwrap();
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.failed, 0);
        assert_eq!(report.cancelled, 1);

        let run = super::super::runs::list_runs(&conn, "daily", 10)
            .unwrap()
            .remove(0);
        assert_eq!(run.status, "cancelled");
        assert_eq!(run.exit_code, None);

        let (occurrence_state, attempt_state, failure_class): (String, String, Option<String>) =
            conn.query_row(
                "SELECT o.state, a.state, a.failure_class
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(occurrence_state, "cancelled");
        assert_eq!(attempt_state, "cancelled");
        assert_eq!(failure_class.as_deref(), Some("cancelled"));
    }

    #[test]
    fn completion_recorded_before_cancellation_remains_successful() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition("daily"),
            launched_at,
        )
        .unwrap();
        let session_id = outcome.session_id.as_deref().unwrap();
        let completed_at = launched_at + jiff::SignedDuration::from_secs(4);
        assert!(crate::store::update_session_terminal_if_active(
            &conn,
            session_id,
            "completed",
            Some(0),
            &completed_at.millis_z(),
        )
        .unwrap());
        assert!(!crate::store::update_session_terminal_if_active(
            &conn,
            session_id,
            "cancelled",
            None,
            &(completed_at + jiff::SignedDuration::from_secs(1)).millis_z(),
        )
        .unwrap());

        let report = settle_finished_runs(&conn, completed_at).unwrap();
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(report.cancelled, 0);

        let (run_status, occurrence_state, attempt_state): (String, String, String) = conn
            .query_row(
                "SELECT r.status, o.state, a.state
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(run_status, "succeeded");
        assert_eq!(occurrence_state, "succeeded");
        assert_eq!(attempt_state, "succeeded");
    }

    #[test]
    fn cancellation_after_deadline_preserves_timeout_disposition() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("daily");
        routine.timeout_minutes = 1;
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        let cancelled_at =
            persisted_timeout_at(&conn, "daily") + jiff::SignedDuration::from_millis(1);
        crate::store::update_session_terminal_if_active(
            &conn,
            outcome.session_id.as_deref().unwrap(),
            "cancelled",
            None,
            &cancelled_at.millis_z(),
        )
        .unwrap();

        let report = settle_finished_runs(&conn, cancelled_at).unwrap();
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.failed, 1);
        assert_eq!(report.cancelled, 0);

        let (run_status, occurrence_state, attempt_state, failure_class): (
            String,
            String,
            String,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT r.status, o.state, a.state, a.failure_class
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(run_status, "failed");
        assert_eq!(occurrence_state, "failed");
        assert_eq!(attempt_state, "timed_out");
        assert_eq!(failure_class.as_deref(), Some("timeout"));
    }

    #[test]
    fn failed_launch_holds_the_run_until_its_original_deadline() {
        let (_temp, conn) = temp_store();
        // Only an active routine's run can be retried, so only it is held.
        let mut routine = definition("daily");
        routine.status = RoutineStatus::Active;
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        let outcome = run_routine_now(&conn, &RejectingRuntime, &routine, now).unwrap();
        assert_eq!(outcome.status, "running");
        assert!(outcome.error.as_deref().unwrap().contains("synthetic"));

        let runs = super::super::runs::list_runs(&conn, "daily", 10).unwrap();
        assert_eq!(runs[0].status, "running");
        assert_eq!(receipt_artifact_counts(&conn, &outcome.run_id), (0, 0, 0));
        assert_eq!(
            settle_finished_runs(&conn, persisted_timeout_at(&conn, "daily"))
                .unwrap()
                .failed,
            1
        );
        assert_eq!(
            super::super::runs::list_runs(&conn, "daily", 10).unwrap()[0].status,
            "failed"
        );

        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'daily'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "failed");
    }

    #[test]
    fn held_failure_expires_after_its_unowned_session_is_sacrificed() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("sacrificed-hold");
        routine.status = RoutineStatus::Active;
        insert_definition(&conn, &routine).unwrap();
        let outcome = run_routine_now(&conn, &RejectingRuntime, &routine, UtcTime::now()).unwrap();
        let (session, before): (String, String) = conn
            .query_row(
                "SELECT r.session_id, a.settled_at FROM automation_runs r
             JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        crate::store::sacrifice_session(&conn, &session).unwrap();
        assert_eq!(
            settle_finished_runs(&conn, persisted_timeout_at(&conn, &routine.id))
                .unwrap()
                .failed,
            1
        );
        let states: (String, String, String, String) = conn
            .query_row(
                "SELECT r.status, o.state, a.state, a.settled_at FROM automation_runs r
             JOIN automation_occurrences o ON o.id = r.occurrence_id
             JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            states,
            ("failed".into(), "failed".into(), "failed".into(), before)
        );
    }

    #[test]
    fn delayed_launch_refusal_preserves_existing_recovery_ownership() {
        struct RefusalDuringRecovery<'a> {
            conn: &'a Connection,
            now: UtcTime,
        }
        impl SessionRuntime for RefusalDuringRecovery<'_> {
            fn launch_session(&self, launch: &SessionLaunch) -> anyhow::Result<()> {
                let run: String = self.conn.query_row(
                    "SELECT id FROM automation_runs WHERE session_id = ?1",
                    [&launch.id],
                    |row| row.get(0),
                )?;
                assert!(matches!(
                    claim_stop_fence(self.conn, &run, &launch.id, "recovery", None, None, self.now)
                        .unwrap(),
                    StopFenceClaim::Acquired
                ));
                anyhow::bail!("launch refused after recovery claimed the session");
            }
            fn send_input(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<()> {
                Ok(())
            }
            fn kill_session(&self, _: &str) -> anyhow::Result<()> {
                anyhow::bail!("unknown stop")
            }
        }
        let (_temp, conn) = temp_store();
        let routine = definition("delayed-refusal");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        let runtime = RefusalDuringRecovery { conn: &conn, now };
        let outcome = run_routine_now(&conn, &runtime, &routine, now).unwrap();
        assert_eq!(outcome.status, "running");
        let state = || {
            conn.query_row(
                "SELECT state FROM automation_attempts WHERE run_id = ?1",
                [&outcome.run_id],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
        };
        assert_eq!(
            state(),
            "dispatching",
            "a refusal cannot preempt the stop owner's disposition"
        );
        let session: String = conn
            .query_row(
                "SELECT session_id FROM automation_runs WHERE id = ?1",
                [&outcome.run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            crate::store::sacrifice_session(&conn, &session).is_err(),
            "unresolved stop evidence must remain available until reconciliation"
        );
        let expired = now + jiff::SignedDuration::from_secs(31);
        assert_eq!(
            settle_finished_runs(&conn, expired).unwrap(),
            SettlementReport::default()
        );
        assert_eq!(state(), "ambiguous");
        assert_eq!(settle_finished_runs(&conn, expired).unwrap().failed, 1);
        assert_eq!(state(), "ambiguous");
    }

    #[test]
    fn expired_recovery_fence_preserves_unknown_terminal_outcome() {
        // An expired timeout fence settles by the deadline rule instead
        // (`expired_timeout_fence_settles_by_the_deadline_rule`, #1489).
        for owner in ["recovery"] {
            let (_temp, conn) = temp_store();
            let routine = definition("expired-stop");
            insert_definition(&conn, &routine).unwrap();
            let now = UtcTime::now();
            let outcome =
                run_routine_now(&conn, &crate::api::NoopSessionRuntime, &routine, now).unwrap();
            let session = outcome.session_id.as_deref().unwrap();
            assert!(matches!(
                claim_stop_fence(&conn, &outcome.run_id, session, owner, None, None, now).unwrap(),
                StopFenceClaim::Acquired
            ));
            crate::store::update_session_terminal_if_active(
                &conn,
                session,
                "completed",
                Some(0),
                &now.rfc3339_offset(),
            )
            .unwrap();
            assert_eq!(
                settle_finished_runs(&conn, now).unwrap(),
                SettlementReport::default()
            );
            let expired = now + jiff::SignedDuration::from_secs(31);
            assert_eq!(
                settle_finished_runs(&conn, expired).unwrap(),
                SettlementReport::default()
            );
            let read_states = || {
                conn.query_row(
                    "SELECT r.status, o.state, a.state FROM automation_runs r
                 JOIN automation_occurrences o ON o.id = r.occurrence_id
                 JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = ?1",
                    [&outcome.run_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .unwrap()
            };
            let fences = || -> i64 {
                conn.query_row(
                    "SELECT COUNT(*) FROM automation_stop_fences WHERE run_id = ?1",
                    [&outcome.run_id],
                    |row| row.get(0),
                )
                .unwrap()
            };
            assert_eq!(
                read_states(),
                (
                    "running".into(),
                    "recovery_required".into(),
                    "ambiguous".into()
                ),
                "{owner}"
            );
            assert_eq!(fences(), 1, "{owner}: the unknown stop keeps its fence");
            assert_eq!(settle_finished_runs(&conn, expired).unwrap().failed, 1);
            assert_eq!(
                read_states(),
                ("failed".into(), "failed".into(), "ambiguous".into())
            );
            for machine in ["occurrence.v1", "run.v1"] {
                let before = if machine == "run.v1" {
                    "running"
                } else {
                    "recovery_required"
                };
                crate::automations::attempt_retry::assert_protocol_transition(
                    machine,
                    before,
                    "failed",
                    "terminal_evidence_after_ambiguous_stop",
                    "scheduler",
                );
            }
            assert_eq!(fences(), 0, "{owner}: settlement releases the fence");
        }
    }

    const DAMAGED_STOP_LEASES: [(&str, &str); 6] = [
        ("CAST(X'80' AS TEXT)", "text"),
        ("X'80'", "blob"),
        ("'not-a-lease'", "text"),
        ("17", "integer"),
        ("NULL", "null"),
        (
            "'2026-10-18T09:00:00.000Zxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'",
            "text",
        ),
    ];

    /// Two runs, the first holding a timeout stop fence whose lease is then
    /// damaged in place: text that is not RFC 3339, or a value that is not text.
    fn runs_with_one_damaged_stop_lease(
        conn: &Connection,
        damage: &str,
        now: UtcTime,
    ) -> [(String, String); 2] {
        let runs = ["damaged-lease", "healthy-lease"].map(|name| {
            let routine = definition(name);
            insert_definition(conn, &routine).unwrap();
            let outcome =
                run_routine_now(conn, &crate::api::NoopSessionRuntime, &routine, now).unwrap();
            (outcome.run_id, outcome.session_id.unwrap())
        });
        let (damaged_run, damaged_session) = &runs[0];
        assert!(matches!(
            claim_stop_fence(
                conn,
                damaged_run,
                damaged_session,
                "timeout",
                None,
                None,
                now
            )
            .unwrap(),
            StopFenceClaim::Acquired
        ));
        if matches!(damage, "NULL" | "17") {
            // These storage classes require a damaged schema: the real TEXT
            // NOT NULL column coerces integers and refuses NULL.
            conn.execute_batch(
                "CREATE TABLE damaged_stop_fences (
                    run_id TEXT PRIMARY KEY NOT NULL, session_id TEXT NOT NULL,
                    owner TEXT NOT NULL, operation_key TEXT, acquired_at TEXT NOT NULL,
                    execution_expires_at
                 );
                 INSERT INTO damaged_stop_fences SELECT * FROM automation_stop_fences;
                 DROP TABLE automation_stop_fences;
                 ALTER TABLE damaged_stop_fences RENAME TO automation_stop_fences;",
            )
            .unwrap();
        }
        conn.execute(
            &format!(
                "UPDATE automation_stop_fences SET execution_expires_at = {damage}
                 WHERE run_id = ?1"
            ),
            [damaged_run],
        )
        .unwrap();
        runs
    }

    #[test]
    fn unreadable_stop_lease_skips_only_its_run_during_settlement() {
        for (damage, storage) in DAMAGED_STOP_LEASES {
            let (_temp, conn) = temp_store();
            let now = UtcTime::now();
            let [(damaged_run, damaged_session), (healthy_run, healthy_session)] =
                runs_with_one_damaged_stop_lease(&conn, damage, now);
            let stored_type: String = conn.query_row(
                "SELECT typeof(execution_expires_at) FROM automation_stop_fences WHERE run_id = ?1",
                [&damaged_run], |row| row.get(0),
            ).unwrap();
            assert_eq!(stored_type, storage, "{damage}");
            for session in [&damaged_session, &healthy_session] {
                crate::store::update_session_terminal_if_active(
                    &conn,
                    session,
                    "completed",
                    Some(0),
                    &now.rfc3339_offset(),
                )
                .unwrap();
            }

            let report = settle_finished_runs(&conn, now).unwrap();
            assert_eq!(report.succeeded, 1, "{damage}");
            assert_eq!(report.skipped.len(), 1, "{damage}");
            assert!(report.skipped[0].contains(&damaged_run), "{damage}");
            let status = |run: &str| -> String {
                conn.query_row(
                    "SELECT status FROM automation_runs WHERE id = ?1",
                    [run],
                    |row| row.get(0),
                )
                .unwrap()
            };
            assert_eq!(status(&healthy_run), "succeeded", "{damage}");
            assert_eq!(status(&damaged_run), "running", "{damage}");
            let fences: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM automation_stop_fences WHERE run_id = ?1",
                    [&damaged_run],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(fences, 1, "{damage}: the damaged row is left for doctor");
        }
    }

    #[test]
    fn unreadable_stop_lease_skips_only_its_run_during_timeout_enforcement() {
        for (damage, storage) in DAMAGED_STOP_LEASES {
            let (_temp, conn) = temp_store();
            let now = UtcTime::now();
            let [(damaged_run, damaged_session), (healthy_run, healthy_session)] =
                runs_with_one_damaged_stop_lease(&conn, damage, now);
            let stored_type: String = conn.query_row(
                "SELECT typeof(execution_expires_at) FROM automation_stop_fences WHERE run_id = ?1",
                [&damaged_run], |row| row.get(0),
            ).unwrap();
            assert_eq!(stored_type, storage, "{damage}");
            assert!(matches!(
                claim_stop_fence(
                    &conn,
                    &damaged_run,
                    &damaged_session,
                    "timeout",
                    None,
                    None,
                    now
                )
                .unwrap(),
                StopFenceClaim::UnreadableLease(_)
            ));

            let past_deadline = now + jiff::SignedDuration::from_hours(1);
            let failures =
                enforce_run_timeouts(&conn, &crate::api::NoopSessionRuntime, past_deadline)
                    .unwrap();
            assert_eq!(failures.len(), 1, "{damage}: {failures:?}");
            assert!(failures[0].contains(&damaged_run), "{damage}");
            let session_status = |session: &str| -> String {
                conn.query_row(
                    "SELECT status FROM sessions WHERE id = ?1",
                    [session],
                    |row| row.get(0),
                )
                .unwrap()
            };
            assert_eq!(session_status(&healthy_session), "killed", "{damage}");
            assert_ne!(session_status(&damaged_session), "killed", "{damage}");
            settle_finished_runs(&conn, past_deadline).unwrap();
            let healthy_status: String = conn
                .query_row(
                    "SELECT status FROM automation_runs WHERE id = ?1",
                    [&healthy_run],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(healthy_status, "failed", "{damage}");
        }
    }

    #[derive(Default)]
    struct RecordingStops(RefCell<Vec<String>>);

    impl SessionRuntime for RecordingStops {
        fn launch_session(&self, _: &SessionLaunch) -> anyhow::Result<()> {
            panic!("the reconciliation fixture must not launch")
        }

        fn send_input(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<()> {
            panic!("the reconciliation fixture must not send input")
        }

        fn kill_session(&self, session_id: &str) -> anyhow::Result<()> {
            self.0.borrow_mut().push(session_id.to_owned());
            Ok(())
        }
    }

    #[test]
    fn unreadable_stop_lease_skips_only_its_run_during_abandoned_launch_recovery() {
        for (damage, _) in DAMAGED_STOP_LEASES {
            let (_temp, conn) = temp_store();
            let now = UtcTime::now();
            let [(damaged_run, damaged_session), (_, healthy_session)] =
                runs_with_one_damaged_stop_lease(&conn, damage, now);
            conn.execute_batch(
                "UPDATE sessions SET status = 'created';
                 UPDATE automation_stop_fences SET owner = 'recovery';
                 UPDATE automation_occurrences
                    SET state = 'claimed', lease_expires_at = '2020-01-01T00:00:00.000Z';",
            )
            .unwrap();
            let runtime = RecordingStops::default();
            let failures = recover_abandoned_launches(&conn, &runtime, now).unwrap();
            assert_eq!(failures.len(), 1, "{damage}: {failures:?}");
            assert!(failures[0].contains(&damaged_run));
            assert_eq!(*runtime.0.borrow(), [healthy_session], "{damage}");
            let state: String = conn
                .query_row(
                    "SELECT status FROM sessions WHERE id = ?1",
                    [&damaged_session],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state, "created", "{damage}: do not stop the damaged run");
        }
    }

    #[test]
    fn unreadable_stop_lease_keeps_cancellation_retryable_and_reconciles_other_runs() {
        use crate::automations::cancellation::{
            execute_run_cancellation, reconcile_expired_cancellations, CancellationExecution,
        };
        for (damage, _) in DAMAGED_STOP_LEASES {
            let (_temp, conn) = temp_store();
            let now = UtcTime::now();
            let runs = runs_with_one_damaged_stop_lease(&conn, damage, now);
            conn.execute(
                "UPDATE automation_stop_fences SET owner = 'cancellation',
                    operation_key = 'adopt:cancel:damaged'",
                [],
            )
            .unwrap();
            // Reserve both requests without stopping either session. Only the
            // healthy run's fence is then removed before the recovery pass.
            conn.execute(
                "INSERT INTO automation_stop_fences
                    (run_id, session_id, owner, operation_key, acquired_at, execution_expires_at)
                 VALUES (?1, ?2, 'cancellation', 'adopt:cancel:healthy', ?3, X'80')",
                rusqlite::params![runs[1].0, runs[1].1, now.rfc3339_offset()],
            )
            .unwrap();
            let runtime = RecordingStops::default();
            for ((run_id, session_id), key) in runs
                .iter()
                .zip(["adopt:cancel:damaged", "adopt:cancel:healthy"])
            {
                let attempt_id: String = conn
                    .query_row(
                        "SELECT id FROM automation_attempts WHERE run_id = ?1",
                        [run_id],
                        |row| row.get(0),
                    )
                    .unwrap();
                let answer = execute_run_cancellation(
                    &conn,
                    &runtime,
                    json!({
                        "action": "coven.automations.run.cancel.v1", "adoptionKey": key,
                        "runId": run_id, "attemptId": attempt_id,
                        "runtimeCorrelation": {"sessionId": session_id},
                        "scope": "run", "reason": "stop", "requestedBy": {"principalId": "operator"}
                    }),
                    now,
                )
                .unwrap();
                assert!(
                    matches!(answer, CancellationExecution::Rejected(error)
                    if error.code() == crate::automations::contract::error::ErrorCode::Internal),
                    "{damage}"
                );
            }
            assert!(runtime.0.borrow().is_empty());
            conn.execute(
                "DELETE FROM automation_stop_fences WHERE run_id = ?1",
                [&runs[1].0],
            )
            .unwrap();
            assert_eq!(
                reconcile_expired_cancellations(
                    &conn,
                    &runtime,
                    now + jiff::SignedDuration::from_secs(31),
                )
                .unwrap(),
                2,
                "{damage}"
            );
            assert_eq!(*runtime.0.borrow(), [runs[1].1.clone()], "{damage}");
            let damaged: (String, Option<String>) = conn
                .query_row(
                    "SELECT state, result_json FROM automation_cancellations
                 WHERE adoption_key = 'adopt:cancel:damaged'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(damaged, ("requested".into(), None), "{damage}");
            let states: Vec<String> = runs
                .iter()
                .map(|(run_id, _)| {
                    conn.query_row(
                        "SELECT status FROM automation_runs WHERE id = ?1",
                        [run_id],
                        |row| row.get(0),
                    )
                    .unwrap()
                })
                .collect();
            assert_eq!(states, ["running", "cancelled"], "{damage}");
        }
    }

    #[test]
    fn expired_timeout_fence_settles_by_the_deadline_rule() {
        for (status, exit_code) in [
            ("completed", Some(0)),
            ("failed", Some(1)),
            ("killed", None),
        ] {
            let (_temp, conn) = temp_store();
            let routine = definition("expired-timeout-stop");
            insert_definition(&conn, &routine).unwrap();
            let now = UtcTime::now();
            let outcome =
                run_routine_now(&conn, &crate::api::NoopSessionRuntime, &routine, now).unwrap();
            let session = outcome.session_id.as_deref().unwrap();
            let past_deadline = now + jiff::SignedDuration::from_mins(31);
            assert!(matches!(
                claim_stop_fence(
                    &conn,
                    &outcome.run_id,
                    session,
                    "timeout",
                    None,
                    None,
                    past_deadline
                )
                .unwrap(),
                StopFenceClaim::Acquired
            ));
            crate::store::update_session_terminal_if_active(
                &conn,
                session,
                status,
                exit_code,
                &past_deadline.rfc3339_offset(),
            )
            .unwrap();
            assert_eq!(
                settle_finished_runs(&conn, past_deadline).unwrap(),
                SettlementReport::default(),
                "{status}: a live timeout owner is still trusted"
            );
            let expired = past_deadline + jiff::SignedDuration::from_secs(31);
            assert_eq!(
                settle_finished_runs(&conn, expired).unwrap().failed,
                1,
                "{status}"
            );
            let states: (String, String, String) = conn
                .query_row(
                    "SELECT r.status, o.state, a.state FROM automation_runs r
                     JOIN automation_occurrences o ON o.id = r.occurrence_id
                     JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = ?1",
                    [&outcome.run_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                states,
                ("failed".into(), "failed".into(), "timed_out".into()),
                "{status}"
            );
            let fences: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM automation_stop_fences WHERE run_id = ?1",
                    [&outcome.run_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(fences, 0, "{status}: settlement releases the timeout fence");
            let held_for_recovery: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM automation_events
                     WHERE stream_kind = 'occurrence'
                       AND stream_id = (SELECT occurrence_id FROM automation_runs WHERE id = ?1)
                       AND event_json LIKE '%recovery_required%'",
                    [&outcome.run_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                held_for_recovery, 0,
                "{status}: no operator action is signalled"
            );
        }
    }

    #[test]
    fn expired_timeout_fence_keeps_the_deadline_rule_off_a_newer_attempt_elsewhere() {
        // Two live attempts: the older one on the fenced session and a newer
        // one bound to another session. Settlement updates the newer one, so
        // the deadline rule must not reach it through the older one's fence.
        let (_temp, conn) = temp_store();
        let routine = definition("expired-timeout-two-attempts");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        let outcome =
            run_routine_now(&conn, &crate::api::NoopSessionRuntime, &routine, now).unwrap();
        let session = outcome.session_id.as_deref().unwrap();
        conn.execute_batch(&format!(
            "CREATE TEMP TABLE other_session AS SELECT * FROM sessions WHERE id = '{session}';
             UPDATE other_session SET id = 'other-session';
             INSERT INTO sessions SELECT * FROM other_session;
             CREATE TEMP TABLE newer_attempt AS
                 SELECT * FROM automation_attempts WHERE run_id = '{run}';
             UPDATE newer_attempt SET id = 'newer-attempt', attempt_number = 2,
                 prior_attempt_number = 1, prior_disposition = 'failed',
                 adoption_key = 'newer-attempt-key', session_id = 'other-session',
                 state = 'started';
             INSERT INTO automation_attempts SELECT * FROM newer_attempt;",
            run = outcome.run_id
        ))
        .unwrap();
        let past_deadline = now + jiff::SignedDuration::from_mins(31);
        assert!(matches!(
            claim_stop_fence(
                &conn,
                &outcome.run_id,
                session,
                "timeout",
                None,
                None,
                past_deadline
            )
            .unwrap(),
            StopFenceClaim::Acquired
        ));
        crate::store::update_session_terminal_if_active(
            &conn,
            session,
            "killed",
            None,
            &past_deadline.rfc3339_offset(),
        )
        .unwrap();
        // Whatever the unknown-stop path decides, it must not settle the
        // newer attempt by the older attempt's deadline.
        let _ = settle_finished_runs(&conn, past_deadline + jiff::SignedDuration::from_secs(31));
        let newer: String = conn
            .query_row(
                "SELECT state FROM automation_attempts WHERE id = 'newer-attempt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(newer, "started");
        let timed_out: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_attempts
                 WHERE run_id = ?1 AND state = 'timed_out'",
                [&outcome.run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(timed_out, 0);
        let run_status: String = conn
            .query_row(
                "SELECT status FROM automation_runs WHERE id = ?1",
                [&outcome.run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(run_status, "running");
    }

    #[test]
    fn runtime_unavailable_retries_within_one_run_after_persisted_backoff() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("retryable");
        routine.status = RoutineStatus::Active;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::Exponential,
            backoff_seconds: Some(10),
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 4, 9, 0, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = '2026-09-03T08:00:00.000Z',
                 updated_at = '2026-09-03T08:00:00.000Z'
             WHERE id = 'retryable'",
            [],
        )
        .unwrap();
        let tick = super::super::occurrences::tick(&conn, now).unwrap();
        let occurrence_id = tick.claimed.first().unwrap().clone();
        let runtime = UnavailableThenContainedRuntime {
            launches: std::sync::atomic::AtomicUsize::new(0),
        };

        dispatch_claimed_occurrences_with_clock(&conn, &runtime, now, || now).unwrap();

        assert_eq!(
            settle_finished_runs(&conn, now).unwrap(),
            SettlementReport::default(),
            "a failed provisional session must not terminalize a run waiting to retry"
        );
        let occurrence_state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = ?1",
                [&occurrence_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(occurrence_state, "planned");
        let run_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_runs WHERE occurrence_id = ?1",
                [&occurrence_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(run_count, 1);
        let attempts: Vec<(i64, String, Option<String>, String)> = conn
            .prepare(
                "SELECT attempt_number, state, failure_class, not_before
                 FROM automation_attempts
                 ORDER BY attempt_number",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!([attempts[0].0, attempts[1].0], [1, 2]);
        assert_eq!(attempts[0].1, "failed");
        assert_eq!(attempts[0].2.as_deref(), Some("runtime_unavailable"));
        assert_eq!(attempts[1].1, "adopted");
        let retry_at = crate::timestamp::parse_rfc3339(&attempts[1].3).unwrap();
        assert!(retry_at > now);
        assert!(retry_at <= now + jiff::SignedDuration::from_secs(20));

        let early_tick =
            super::super::occurrences::tick(&conn, retry_at - jiff::SignedDuration::from_millis(1))
                .unwrap();
        assert!(early_tick.claimed.is_empty());
        let due_tick = super::super::occurrences::tick(&conn, retry_at).unwrap();
        assert_eq!(due_tick.claimed, vec![occurrence_id.clone()]);
        let retry_fence: (i64, i64) = conn
            .query_row(
                "SELECT o.attempt, a.occurrence_fence_generation
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE o.id = ?1 AND a.attempt_number = 2",
                [&occurrence_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(retry_fence.0, retry_fence.1);
        dispatch_claimed_occurrences_with_clock(&conn, &runtime, retry_at, || retry_at).unwrap();

        let run_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_runs WHERE occurrence_id = ?1",
                [&occurrence_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(run_count, 1);
        let second_state: String = conn
            .query_row(
                "SELECT state FROM automation_attempts
                 WHERE run_id = (
                     SELECT id FROM automation_runs WHERE occurrence_id = ?1
                 ) AND attempt_number = 2",
                [&occurrence_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(second_state, "started");
    }

    #[test]
    fn manual_retry_continues_while_the_definition_remains_paused() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("manual-retry");
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let runtime = UnavailableThenContainedRuntime {
            launches: std::sync::atomic::AtomicUsize::new(0),
        };
        let now = UtcTime::now();

        let first = run_routine_now(&conn, &runtime, &routine, now).unwrap();
        assert_eq!(first.status, "retry_scheduled");
        let tick = super::super::occurrences::tick(&conn, now + jiff::SignedDuration::from_secs(1))
            .unwrap();
        assert_eq!(tick.claimed.len(), 1);
        dispatch_claimed_occurrences_with_clock(
            &conn,
            &runtime,
            now + jiff::SignedDuration::from_secs(1),
            || now + jiff::SignedDuration::from_secs(1),
        )
        .unwrap();

        let counts: (i64, i64) = conn
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM automation_runs),
                    (SELECT COUNT(*) FROM automation_attempts)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 2));
    }

    #[test]
    fn retry_uses_the_definition_snapshot_pinned_when_the_run_started() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("pinned-retry");
        routine.status = RoutineStatus::Active;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 4, 9, 0, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = '2026-09-03T08:00:00.000Z',
                 updated_at = '2026-09-03T08:00:00.000Z'
             WHERE id = 'pinned-retry'",
            [],
        )
        .unwrap();
        let runtime = UnavailableThenRecordingRuntime {
            launches: std::sync::atomic::AtomicUsize::new(0),
            prompts: std::sync::Mutex::new(Vec::new()),
        };
        let first = super::super::occurrences::tick(&conn, now).unwrap();
        dispatch_claimed_occurrences_with_clock(&conn, &runtime, now, || now).unwrap();
        let mut revised = routine.clone();
        revised.prompt = "Do the revised thing.".to_string();
        super::super::store::update_definition(&conn, &revised)
            .unwrap()
            .unwrap();
        assert_eq!(
            super::super::occurrences::tick(&conn, now).unwrap().claimed,
            first.claimed
        );

        let report = dispatch_claimed_occurrences_with_clock(&conn, &runtime, now, || now).unwrap();

        assert_eq!(report.dispatched.len(), 1);
        assert_eq!(
            *runtime.prompts.lock().unwrap(),
            vec!["Do the thing.".to_string(), "Do the thing.".to_string()]
        );
    }

    #[test]
    fn retry_backoff_is_deterministic_and_bounded() {
        let policy = RoutineRetryPolicy {
            max_attempts: 4,
            backoff_policy: BackoffPolicy::Exponential,
            backoff_seconds: Some(10),
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };

        let first = retry_delay_seconds(&policy, "run-stable", 2);
        assert_eq!(first, retry_delay_seconds(&policy, "run-stable", 2));
        assert!((1..=10).contains(&first));
        let second = retry_delay_seconds(&policy, "run-stable", 3);
        assert!((1..=20).contains(&second));
    }

    #[test]
    fn retry_backoff_starts_when_the_preownership_failure_is_observed() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("failure-clock");
        routine.status = RoutineStatus::Active;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::Fixed,
            backoff_seconds: Some(60),
            retryable_classes: BTreeSet::from([RetryableClass::TransientDispatch]),
        };
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 4, 9, 0, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = '2026-09-03T08:00:00.000Z',
                 updated_at = '2026-09-03T08:00:00.000Z'
             WHERE id = 'failure-clock'",
            [],
        )
        .unwrap();
        let tick = super::super::occurrences::tick(&conn, now).unwrap();
        assert_eq!(tick.claimed.len(), 1);
        let failure_at = now + jiff::SignedDuration::from_secs(50);
        let calls = Cell::new(0_u8);

        dispatch_claimed_occurrences_with_clock(&conn, &TimedOutRuntime, now, || {
            let call = calls.get();
            calls.set(call + 1);
            if call >= 3 {
                failure_at
            } else {
                now
            }
        })
        .unwrap();

        let not_before: String = conn
            .query_row(
                "SELECT not_before
                 FROM automation_attempts
                 WHERE attempt_number = 2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            crate::timestamp::parse_rfc3339(&not_before).unwrap(),
            failure_at + jiff::SignedDuration::from_secs(60)
        );
    }

    #[test]
    fn preownership_io_failures_are_classified_without_retrying_unknown_errors() {
        let transient = anyhow::Error::from(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "dispatch queue timed out",
        ));
        assert_eq!(
            classify_preownership_failure(&transient),
            PreownershipFailure::Retryable(RetryableClass::TransientDispatch)
        );
        assert_eq!(
            classify_preownership_failure(&anyhow::anyhow!("unknown launch failure")),
            PreownershipFailure::LaunchRefused
        );
    }

    #[test]
    fn preownership_hold_requires_a_deadline_and_remaining_attempts() {
        for (attempt_number, has_deadline, elapsed_minutes) in
            [(1, true, 30), (10, true, 0), (1, false, 0)]
        {
            let (_temp, conn) = temp_store();
            let routine = definition("hold-budget");
            insert_definition(&conn, &routine).unwrap();
            let now = UtcTime::now();
            assert!(insert_claimed_occurrence(
                &conn,
                "budget-occurrence",
                &routine.id,
                "daemon",
                60,
                now
            )
            .unwrap());
            let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
            persist_launch_at(
                &conn,
                "budget-run",
                "budget-occurrence",
                &routine,
                &launch,
                now,
            )
            .unwrap();
            conn.execute(
                "UPDATE automation_attempts SET attempt_number = ?1,
                    prior_attempt_number = CASE WHEN ?1 > 1 THEN ?1 - 1 END,
                    prior_disposition = CASE WHEN ?1 > 1 THEN 'failed' END
                 WHERE run_id = 'budget-run'",
                [attempt_number],
            )
            .unwrap();
            if !has_deadline {
                conn.execute(
                    "UPDATE automation_runs SET timeout_at = NULL WHERE id = 'budget-run'",
                    [],
                )
                .unwrap();
            }
            let status = settle_rejected_launch(
                &conn,
                RejectedLaunch {
                    occurrence_id: "budget-occurrence",
                    run_id: "budget-run",
                    attempt_number,
                    session_id: &launch.id,
                    definition: &routine,
                    failure: PreownershipFailure::LaunchRefused,
                    reason: "launch refused",
                    scheduler_fence: None,
                },
                now + jiff::SignedDuration::from_mins(elapsed_minutes),
            )
            .unwrap();
            assert_eq!(
                status, "failed",
                "attempt={attempt_number}, deadline={has_deadline}, elapsed={elapsed_minutes}"
            );
            let states: (String, String, String) = conn
                .query_row(
                    "SELECT r.status, o.state, a.state FROM automation_runs r
                 JOIN automation_occurrences o ON o.id = r.occurrence_id
                 JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = 'budget-run'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(states, ("failed".into(), "failed".into(), "failed".into()));
        }
    }

    #[test]
    fn operator_hold_after_launch_failure_allows_explicit_retry_unless_quarantined() {
        use super::super::attempt_retry::{execute_attempt_retry, RetryExecution, RETRY_ACTION};
        for (runtime, quarantined) in [
            (&UnavailableRuntime as &dyn SessionRuntime, true),
            (&RejectingRuntime as &dyn SessionRuntime, false),
        ] {
            let (_temp, conn) = temp_store();
            let mut routine = definition("operator-launch-hold");
            routine.status = RoutineStatus::Active;
            routine.retry = RoutineRetryPolicy {
                max_attempts: 1,
                backoff_policy: BackoffPolicy::None,
                backoff_seconds: None,
                retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
            };
            insert_definition(&conn, &routine).unwrap();
            let now = UtcTime::now();
            let outcome = run_routine_now(&conn, runtime, &routine, now).unwrap();
            let request = |key| {
                json!({"action": RETRY_ACTION, "adoptionKey": key,
                "runId": outcome.run_id, "priorAttemptNumber": 1, "priorDisposition": "failed"})
            };
            if quarantined {
                // Exhaustion quarantined the routine, so no operator retry can
                // be admitted: the run settles at once with its failure class
                // instead of blocking the routine until its deadline (#1793).
                assert_eq!(outcome.status, "failed");
                let settled: (String, String, String, Option<String>) = conn
                    .query_row(
                        "SELECT r.status, o.state, a.state, a.failure_class
                         FROM automation_runs r
                         JOIN automation_occurrences o ON o.id = r.occurrence_id
                         JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = ?1",
                        [&outcome.run_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .unwrap();
                assert_eq!(
                    settled,
                    (
                        "failed".into(),
                        "failed".into(),
                        "failed".into(),
                        Some("runtime_unavailable".into())
                    )
                );
                assert!(is_retry_quarantined(&conn, &routine.id).unwrap());
                assert!(
                    super::super::runs::clear_retry_quarantine(&conn, &routine.id, now).unwrap()
                );
                assert!(matches!(
                    execute_attempt_retry(&conn, request("adopt:retry:settled"), now).unwrap(),
                    RetryExecution::Rejected(_)
                ));
                continue;
            }
            assert_eq!(
                outcome.status, "running",
                "failed launch must retain an operator retry window"
            );
            assert!(outcome.session_id.is_none());
            let (occurrence, state, attempt): (String, String, String) = conn
                .query_row(
                    "SELECT o.id, o.state, a.state FROM automation_runs r
                 JOIN automation_occurrences o ON o.id = r.occurrence_id
                 JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = ?1",
                    [&outcome.run_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!((state.as_str(), attempt.as_str()), ("claimed", "failed"));
            assert!(!is_retry_quarantined(&conn, &routine.id).unwrap());
            // A graceful shutdown inside the hold window keeps the claim retryable.
            assert_eq!(
                mark_active_attempts_for_restart_reconciliation(&conn, now).unwrap(),
                0
            );
            assert!(matches!(
                execute_attempt_retry(&conn, request("adopt:retry:launch-hold"), now).unwrap(),
                RetryExecution::Success { .. }
            ));
            let after: String = conn
                .query_row(
                    "SELECT state FROM automation_occurrences WHERE id = ?1",
                    [&occurrence],
                    |row| row.get(0),
                )
                .unwrap();
            super::super::attempt_retry::assert_operator_retry_transition(&state, &after);
            assert_eq!(
                super::super::occurrences::claim_due_occurrence(
                    &conn,
                    &routine.id,
                    "daemon",
                    60,
                    now
                )
                .unwrap(),
                Some(occurrence)
            );
            assert_eq!(
                dispatch_claimed_occurrences_with_clock(&conn, &ContainedRuntime, now, || now)
                    .unwrap()
                    .dispatched,
                [outcome.run_id]
            );
        }
    }

    #[test]
    fn exhausted_lease_recovery_settles_the_run_of_a_quarantined_routine() {
        let (temp, conn) = temp_store();
        // Exhaustion quarantines the routine, and no operator retry of a
        // quarantined routine is admitted, so recovery settles the run with
        // its failure class instead of holding it until its deadline (#1793).
        let mut routine = definition("operator-lease-hold");
        routine.status = RoutineStatus::Active;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 1,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::LeaseExpired]),
        };
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "held-lease-occurrence",
            &routine.id,
            "daemon",
            60,
            now
        )
        .unwrap());
        let launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        persist_launch_at(
            &conn,
            "held-lease-run",
            "held-lease-occurrence",
            &routine,
            &launch,
            now,
        )
        .unwrap();
        let receipt = containment_receipt_path(temp.path(), &launch.id);
        std::fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        crate::pty_runner::write_containment_receipt(
            &receipt,
            crate::pty_runner::CONTAINMENT_NO_PROCESS_RECEIPT,
        )
        .unwrap();
        let recovered_at = now + jiff::SignedDuration::from_secs(61);
        assert_eq!(
            recover_no_process_preownership_launches(temp.path(), &conn, recovered_at).unwrap(),
            1
        );
        let state: (String, String, String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT r.status, o.state, a.state, a.failure_class, o.lease_owner
             FROM automation_runs r
             JOIN automation_occurrences o ON o.id = r.occurrence_id
             JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = 'held-lease-run'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            state,
            (
                "failed".into(),
                "failed".into(),
                "failed".into(),
                Some("lease_expired".into()),
                None
            )
        );
        assert!(is_retry_quarantined(&conn, &routine.id).unwrap());
    }

    #[test]
    fn exhausted_retry_quarantines_the_routine_until_explicit_release() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("exhausted");
        routine.status = RoutineStatus::Active;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 4, 9, 0, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = '2026-09-03T08:00:00.000Z',
                 updated_at = '2026-09-03T08:00:00.000Z'
             WHERE id = 'exhausted'",
            [],
        )
        .unwrap();
        let first = super::super::occurrences::tick(&conn, now).unwrap();
        assert_eq!(first.claimed.len(), 1);
        dispatch_claimed_occurrences_with_clock(&conn, &UnavailableRuntime, now, || now).unwrap();
        let retry = super::super::occurrences::tick(&conn, now).unwrap();
        assert_eq!(retry.claimed, first.claimed);

        dispatch_claimed_occurrences_with_clock(&conn, &UnavailableRuntime, now, || now).unwrap();

        let state: (String, String, i64, Option<String>) = conn
            .query_row(
                "SELECT o.state, r.status, q.consecutive_exhaustions, q.quarantined_at
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_retry_state AS q ON q.automation_id = o.automation_id
                 WHERE o.id = ?1",
                [&first.claimed[0]],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        // Quarantined, so the exhausted run settles instead of being held
        // for a retry it cannot get (#1793).
        assert_eq!(state.0, "failed");
        assert_eq!(state.1, "failed");
        assert_eq!(state.2, 1);
        assert!(state.3.is_some());
        let quarantined_tick =
            super::super::occurrences::tick(&conn, now + jiff::SignedDuration::from_hours(24))
                .unwrap();
        assert!(quarantined_tick.planned.is_empty());
        assert!(quarantined_tick.claimed.is_empty());
        let blocked = run_routine_now(&conn, &UnavailableRuntime, &routine, now).unwrap();
        assert_eq!(blocked.status, "failed");
        assert!(blocked.error.unwrap().contains("quarantined"));

        assert!(super::super::runs::clear_retry_quarantine(
            &conn,
            "exhausted",
            now + jiff::SignedDuration::from_mins(1)
        )
        .unwrap());
        // Nothing was held, so nothing is left to settle at the deadline and
        // the released routine's next occurrence runs.
        assert_eq!(
            settle_finished_runs(&conn, now + jiff::SignedDuration::from_mins(30))
                .unwrap()
                .failed,
            0
        );
        let released =
            super::super::occurrences::tick(&conn, now + jiff::SignedDuration::from_hours(24))
                .unwrap();
        assert_eq!(released.planned.len(), 1);
        assert_eq!(released.claimed.len(), 1);
    }

    #[test]
    fn retryable_failure_at_max_attempts_one_quarantines_immediately() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("single-attempt-exhausted");
        routine.retry = RoutineRetryPolicy {
            max_attempts: 1,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();

        let outcome = run_routine_now(&conn, &UnavailableRuntime, &routine, now).unwrap();

        // Quarantined, so the run is not held for a retry it cannot get (#1793).
        assert_eq!(outcome.status, "failed");
        assert!(
            super::super::runs::is_retry_quarantined(&conn, "single-attempt-exhausted").unwrap()
        );
        let exhaustion_count: i64 = conn
            .query_row(
                "SELECT consecutive_exhaustions
                 FROM automation_retry_state
                 WHERE automation_id = 'single-attempt-exhausted'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(exhaustion_count, 1);
    }

    #[test]
    fn shutdown_before_retry_ownership_preserves_the_run_and_pending_attempt() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("retry-shutdown");
        routine.status = RoutineStatus::Active;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 4, 9, 0, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = '2026-09-03T08:00:00.000Z',
                 updated_at = '2026-09-03T08:00:00.000Z'
             WHERE id = 'retry-shutdown'",
            [],
        )
        .unwrap();
        let first = super::super::occurrences::tick(&conn, now).unwrap();
        dispatch_claimed_occurrences_with_clock(&conn, &UnavailableRuntime, now, || now).unwrap();
        assert_eq!(
            super::super::occurrences::tick(&conn, now).unwrap().claimed,
            first.claimed
        );
        let cancellation_checks = std::sync::atomic::AtomicUsize::new(0);

        dispatch_claimed_occurrences_with_clock_and_cancel(
            &conn,
            &AdmissionClosedRuntime,
            now,
            || now,
            || cancellation_checks.fetch_add(1, std::sync::atomic::Ordering::AcqRel) > 0,
        )
        .unwrap();

        let run_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM automation_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(run_count, 1);
        let pending: (String, i64) = conn
            .query_row(
                "SELECT state, dispatch_generation
                 FROM automation_attempts
                 WHERE attempt_number = 2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(pending, ("adopted".to_string(), 1));
        let occurrence_state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = ?1",
                [&first.claimed[0]],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(occurrence_state, "planned");
    }

    #[test]
    fn claimed_retry_without_a_new_session_is_restored_after_restart() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("retry-restart");
        routine.status = RoutineStatus::Active;
        routine.timeout_minutes = 120;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 9, 4, 9, 0, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = '2026-09-03T08:00:00.000Z',
                 updated_at = '2026-09-03T08:00:00.000Z'
             WHERE id = 'retry-restart'",
            [],
        )
        .unwrap();
        let first = super::super::occurrences::tick(&conn, now).unwrap();
        dispatch_claimed_occurrences_with_clock(&conn, &UnavailableRuntime, now, || now).unwrap();
        assert_eq!(
            super::super::occurrences::tick(&conn, now).unwrap().claimed,
            first.claimed
        );

        assert_eq!(
            restore_unlaunched_daemon_claims_for_retry(
                &conn,
                now + jiff::SignedDuration::from_mins(61)
            )
            .unwrap(),
            1
        );

        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = ?1",
                [&first.claimed[0]],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "planned");
        assert_eq!(
            super::super::occurrences::tick(&conn, now + jiff::SignedDuration::from_mins(61))
                .unwrap()
                .claimed,
            first.claimed
        );
    }

    #[test]
    fn failure_after_runtime_ownership_remains_nonterminal() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let outcome = run_routine_now(
            &conn,
            &OwnershipThenFailureRuntime,
            &definition("daily"),
            UtcTime::now(),
        )
        .unwrap();
        assert_eq!(outcome.status, "running");
        assert!(outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("after ownership")));

        let runs = super::super::runs::list_runs(&conn, "daily", 10).unwrap();
        assert_eq!(runs[0].status, "running");
        assert!(runs[0].finished_at.is_none());

        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'daily'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "running");
    }

    #[test]
    fn retained_runtime_ownership_without_callback_remains_nonterminal() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let outcome = run_routine_now(
            &conn,
            &RetainedOwnershipWithoutCallbackRuntime,
            &definition("daily"),
            UtcTime::now(),
        )
        .unwrap();
        assert_eq!(outcome.status, "running");
        assert!(outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("runtime ownership")));

        let runs = super::super::runs::list_runs(&conn, "daily", 10).unwrap();
        assert_eq!(runs[0].status, "running");
        assert!(runs[0].finished_at.is_none());
        let session = crate::store::get_session(
            &conn,
            runs[0].session_id.as_deref().expect("linked session"),
        )
        .unwrap()
        .expect("persisted session");
        assert_eq!(session.status, "running");

        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'daily'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "running");
    }

    #[test]
    fn retained_ownership_after_publication_error_remains_nonterminal() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let outcome = run_routine_now(
            &conn,
            &RetainedPublicationErrorRuntime,
            &definition("daily"),
            UtcTime::now(),
        )
        .unwrap();
        assert_eq!(outcome.status, "running");
        assert!(outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("could not be published")));

        let run = super::super::runs::list_runs(&conn, "daily", 10)
            .unwrap()
            .remove(0);
        assert_eq!(run.status, "running");
        let session = crate::store::get_session(&conn, run.session_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(session.status, "running");
    }

    #[test]
    fn terminal_session_before_ownership_publication_reconciles_successfully() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &TerminalBeforeOwnershipRuntime { conn: &conn },
            &definition("daily"),
            launched_at,
        )
        .unwrap();
        assert_eq!(outcome.status, "running");

        let report =
            settle_finished_runs(&conn, launched_at + jiff::SignedDuration::from_secs(1)).unwrap();
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.failed, 0);

        let runs = super::super::runs::list_runs(&conn, "daily", 10).unwrap();
        assert_eq!(runs[0].status, "succeeded");
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE automation_id = 'daily'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "succeeded");
    }

    #[test]
    fn manual_run_claims_the_occurrence_it_just_created() {
        let (_temp, conn) = temp_store();
        insert_definition(&conn, &definition("daily")).unwrap();
        let now = UtcTime::now();
        let old_scheduled_for = (now - jiff::SignedDuration::from_hours(1)).millis_z();
        conn.execute(
            "INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, state, attempt, created_at, updated_at)
             VALUES ('scheduled-earlier', 'daily', ?1, 'planned', 0, ?1, ?1)",
            rusqlite::params![old_scheduled_for],
        )
        .unwrap();

        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition("daily"),
            now,
        )
        .unwrap();
        assert_eq!(outcome.status, "running");
        let old_state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = 'scheduled-earlier'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_state, "planned");
    }

    #[test]
    fn daemon_dispatch_never_touches_a_manual_claim() {
        let (temp, conn) = temp_store();
        let routine = definition("daily");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        assert!(insert_claimed_occurrence(
            &conn,
            "manual-occurrence",
            &routine.id,
            "manual",
            60,
            now,
        )
        .unwrap());
        let daemon_conn = crate::store::open_store(&temp.path().join("store.sqlite")).unwrap();

        let report =
            dispatch_claimed_occurrences(&daemon_conn, &crate::api::NoopSessionRuntime, now)
                .unwrap();
        assert!(report.dispatched.is_empty());
        assert!(report.failed.is_empty());
        let state: String = conn
            .query_row(
                "SELECT state FROM automation_occurrences WHERE id = 'manual-occurrence'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "claimed");
    }

    #[test]
    fn batch_dispatch_assigns_each_run_its_own_launch_timestamp() {
        let (_temp, conn) = temp_store();
        let first = definition("first");
        let second = definition("second");
        insert_definition(&conn, &first).unwrap();
        insert_definition(&conn, &second).unwrap();
        let now = UtcTime::now();
        for routine in [&first, &second] {
            assert!(insert_claimed_occurrence(
                &conn,
                &format!("{}-occurrence", routine.id),
                &routine.id,
                "daemon",
                60,
                now,
            )
            .unwrap());
        }

        let runtime = DelayedContainedRuntime {
            launches: std::sync::atomic::AtomicUsize::new(0),
        };
        let report = dispatch_claimed_occurrences(&conn, &runtime, now).unwrap();
        assert_eq!(report.dispatched.len(), 2);
        let mut statement = conn
            .prepare("SELECT started_at FROM automation_runs ORDER BY started_at ASC")
            .unwrap();
        let started: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let first_started = crate::timestamp::parse_rfc3339(&started[0]).unwrap();
        let second_started = crate::timestamp::parse_rfc3339(&started[1]).unwrap();
        assert!(
            second_started - first_started >= jiff::SignedDuration::from_millis(20),
            "serial launches shared or truncated their dispatch timestamp: {started:?}"
        );
    }

    #[test]
    fn overlap_forbid_rejects_a_second_manual_run_atomically() {
        let (_temp, conn) = temp_store();
        let routine = definition("daily");
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        let first = run_routine_now(&conn, &crate::api::NoopSessionRuntime, &routine, now).unwrap();
        assert_eq!(first.status, "running");

        let second = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            now + jiff::SignedDuration::from_secs(1),
        )
        .unwrap();
        assert_eq!(second.status, "failed");
        assert!(second
            .error
            .as_deref()
            .is_some_and(|error| error.contains("overlap is forbidden")));

        let occurrence_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_occurrences WHERE automation_id = 'daily'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(occurrence_count, 1);
        assert_eq!(
            super::super::runs::list_runs(&conn, "daily", 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn stale_definition_cannot_create_a_manual_occurrence_after_tombstone() {
        let (_temp, conn) = temp_store();
        let routine = definition("tombstoned");
        insert_definition(&conn, &routine).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET revision = 2,
                 tombstoned_at = '2026-09-03T09:00:00.000Z',
                 updated_at = '2026-09-03T09:00:00.000Z'
             WHERE id = 'tombstoned'",
            [],
        )
        .unwrap();

        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            UtcTime::now(),
        )
        .unwrap();

        assert_eq!(outcome.status, "failed");
        let occurrence_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_occurrences
                 WHERE automation_id = 'tombstoned'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(occurrence_count, 0);
    }

    #[test]
    fn unproven_preownership_stop_enters_recovery_without_a_second_kill() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("daily");
        routine.timeout_minutes = 120;
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        let launched_at = now - jiff::SignedDuration::from_mins(61);
        let occurrence_id = "abandoned-occurrence";
        let session_id = "abandoned-session";
        let run_id = "abandoned-run";
        assert!(insert_claimed_occurrence(
            &conn,
            occurrence_id,
            &routine.id,
            "daemon",
            60,
            launched_at,
        )
        .unwrap());
        let mut launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        launch.id = session_id.to_string();
        persist_launch_at(&conn, run_id, occurrence_id, &routine, &launch, launched_at).unwrap();

        assert_eq!(
            crate::store::mark_stale_created_sessions_failed(
                &conn,
                &now.millis_z(),
                &now.millis_z(),
            )
            .unwrap(),
            0,
            "generic stale recovery must defer correlated automation sessions"
        );
        let failures = recover_abandoned_launches(&conn, &FailedKillRuntime, now).unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            super::super::occurrences::recover_expired_leases(&conn, now).unwrap(),
            0,
            "lease age cannot settle a launch with unproven process disposition"
        );
        assert_eq!(
            crate::store::get_session(&conn, session_id)
                .unwrap()
                .unwrap()
                .status,
            "created"
        );
        assert!(
            recover_abandoned_launches(&conn, &crate::api::NoopSessionRuntime, now)
                .unwrap()
                .is_empty()
        );
        let report = settle_finished_runs(&conn, now).unwrap();
        assert_eq!(report.failed, 0);

        let run = super::super::runs::list_runs(&conn, "daily", 10)
            .unwrap()
            .remove(0);
        assert_eq!(run.status, "running");
        let session = crate::store::get_session(&conn, session_id)
            .unwrap()
            .unwrap();
        assert_eq!(session.status, "created");
        let recovery_state: (String, String) = conn
            .query_row(
                "SELECT o.state, a.state
                 FROM automation_occurrences AS o
                 JOIN automation_attempts AS a ON a.occurrence_id = o.id
                 WHERE o.id = ?1",
                rusqlite::params![occurrence_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(recovery_state.0, "recovery_required");
        assert_eq!(recovery_state.1, "ambiguous");
    }

    #[test]
    fn abandoned_launch_recovery_defers_to_a_cancellation_stop_owner() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("daily");
        routine.timeout_minutes = 120;
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        let launched_at = now - jiff::SignedDuration::from_mins(61);
        assert!(insert_claimed_occurrence(
            &conn,
            "fenced-abandoned-occurrence",
            &routine.id,
            "daemon",
            60,
            launched_at,
        )
        .unwrap());
        let mut launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        launch.id = "fenced-abandoned-session".to_string();
        persist_launch_at(
            &conn,
            "fenced-abandoned-run",
            "fenced-abandoned-occurrence",
            &routine,
            &launch,
            launched_at,
        )
        .unwrap();
        let attempt_id: String = conn
            .query_row(
                "SELECT id FROM automation_attempts WHERE run_id = 'fenced-abandoned-run'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let adoption_key = "adopt:cancel:fenced-abandoned:0001";
        let execution_expires_at = (now + jiff::SignedDuration::from_secs(30)).millis_z();
        conn.execute(
            "INSERT INTO automation_command_reservations (
                 adoption_key, request_digest, command, reserved_at
             ) VALUES (?1, 'digest', 'run.cancel.v1', ?2)",
            rusqlite::params![adoption_key, launched_at.rfc3339_offset()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_cancellations (
                 adoption_key, request_digest, automation_id, run_id, attempt_id,
                 session_id, scope, requested_by_json, reason, state, requested_at,
                 execution_expires_at
             ) VALUES (?1, 'digest', ?2, ?3, ?4, ?5, 'run',
                       '{\"principalId\":\"operator\"}', 'reason', 'requested',
                       ?6, ?7)",
            rusqlite::params![
                adoption_key,
                routine.id,
                "fenced-abandoned-run",
                attempt_id,
                "fenced-abandoned-session",
                launched_at.rfc3339_offset(),
                execution_expires_at
            ],
        )
        .unwrap();
        assert!(matches!(
            claim_stop_fence(
                &conn,
                "fenced-abandoned-run",
                "fenced-abandoned-session",
                "cancellation",
                Some(adoption_key),
                Some(&execution_expires_at),
                now,
            )
            .unwrap(),
            StopFenceClaim::Acquired
        ));

        assert!(
            recover_abandoned_launches(&conn, &crate::api::NoopSessionRuntime, now)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::store::get_session(&conn, "fenced-abandoned-session")
                .unwrap()
                .unwrap()
                .status,
            "created"
        );
    }

    #[test]
    fn preownership_launch_is_expired_at_its_exact_deadline() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("daily");
        routine.timeout_minutes = 120;
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        let launched_at = now - jiff::SignedDuration::from_mins(60);
        assert!(insert_claimed_occurrence(
            &conn,
            "deadline-occurrence",
            &routine.id,
            "daemon",
            60,
            launched_at,
        )
        .unwrap());
        let mut launch = build_session_launch(&routine, routine.cwd.as_deref().unwrap()).unwrap();
        launch.id = "deadline-session".to_string();
        persist_launch_at(
            &conn,
            "deadline-run",
            "deadline-occurrence",
            &routine,
            &launch,
            launched_at,
        )
        .unwrap();

        assert!(
            recover_abandoned_launches(&conn, &crate::api::NoopSessionRuntime, now)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::store::get_session(&conn, "deadline-session")
                .unwrap()
                .unwrap()
                .status,
            "killed"
        );
    }

    #[test]
    fn timeout_kills_session_and_settles_once() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("daily");
        routine.timeout_minutes = 1;
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        let timed_out_at = persisted_timeout_at(&conn, "daily");

        let failures =
            enforce_run_timeouts(&conn, &crate::api::NoopSessionRuntime, timed_out_at).unwrap();
        assert!(failures.is_empty());
        let session = crate::store::get_session(
            &conn,
            outcome.session_id.as_deref().expect("linked session"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(session.status, "killed");

        let report = settle_finished_runs(&conn, timed_out_at).unwrap();
        assert_eq!(
            report,
            SettlementReport::default(),
            "the timeout path must own the only terminal settlement"
        );
        let run = super::super::runs::list_runs(&conn, "daily", 10)
            .unwrap()
            .remove(0);
        assert_eq!(run.status, "failed");
        let (attempt_state, failure_class): (String, Option<String>) = conn
            .query_row(
                "SELECT state, failure_class
                 FROM automation_attempts
                 WHERE run_id = ?1",
                [run.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(attempt_state, "timed_out");
        assert_eq!(failure_class.as_deref(), Some("timeout"));
    }

    #[test]
    fn timeout_settles_dispatching_attempt_before_session_ownership_publication() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("dispatching-timeout");
        routine.timeout_minutes = 1;
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        let session_id = outcome.session_id.as_deref().expect("linked session");
        conn.execute(
            "UPDATE automation_attempts
             SET state = 'dispatching', session_id = NULL
             WHERE run_id = ?1",
            [&outcome.run_id],
        )
        .unwrap();
        let timed_out_at = persisted_timeout_at(&conn, &routine.id);

        assert!(
            enforce_run_timeouts(&conn, &crate::api::NoopSessionRuntime, timed_out_at)
                .unwrap()
                .is_empty()
        );
        let state: (String, String, String, Option<String>) = conn
            .query_row(
                "SELECT r.status, o.state, a.state, a.session_id
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            state,
            (
                "failed".into(),
                "failed".into(),
                "timed_out".into(),
                Some(session_id.to_string())
            )
        );
    }

    #[test]
    fn retry_wait_cannot_outlive_the_run_timeout() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("retry-timeout");
        routine.timeout_minutes = 1;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::Fixed,
            backoff_seconds: Some(120),
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(&conn, &UnavailableRuntime, &routine, launched_at).unwrap();
        assert_eq!(outcome.status, "retry_scheduled");
        let timed_out_at = persisted_timeout_at(&conn, &routine.id);

        assert!(
            enforce_run_timeouts(&conn, &crate::api::NoopSessionRuntime, timed_out_at)
                .unwrap()
                .is_empty()
        );

        let state: (String, String, String) = conn
            .query_row(
                "SELECT o.state, r.status, a.state
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1 AND a.attempt_number = 2",
                [outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            state,
            ("failed".into(), "failed".into(), "timed_out".into())
        );
        let tick = super::super::occurrences::tick(
            &conn,
            timed_out_at + jiff::SignedDuration::from_mins(2),
        )
        .unwrap();
        assert!(tick.claimed.is_empty());
    }

    #[test]
    fn claimed_retry_that_reaches_dispatch_at_timeout_settles_atomically() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("retry-dispatch-timeout");
        routine.timeout_minutes = 1;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(&conn, &UnavailableRuntime, &routine, launched_at).unwrap();
        assert_eq!(outcome.status, "retry_scheduled");
        let timed_out_at = persisted_timeout_at(&conn, &routine.id);
        let claimed_at = timed_out_at - jiff::SignedDuration::from_millis(1);
        let tick = super::super::occurrences::tick(&conn, claimed_at).unwrap();
        assert_eq!(tick.claimed.len(), 1);

        let report = dispatch_claimed_occurrences_with_clock(
            &conn,
            &crate::api::NoopSessionRuntime,
            claimed_at,
            || timed_out_at,
        )
        .unwrap();

        assert!(report.dispatched.is_empty());
        let state: (String, String, String) = conn
            .query_row(
                "SELECT o.state, r.status, a.state
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1 AND a.attempt_number = 2",
                [outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            state,
            ("failed".into(), "failed".into(), "timed_out".into())
        );
    }

    #[test]
    fn retry_crossing_timeout_inside_persistence_settles_atomically() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("retry-persist-timeout");
        routine.timeout_minutes = 1;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(&conn, &UnavailableRuntime, &routine, launched_at).unwrap();
        assert_eq!(outcome.status, "retry_scheduled");
        let timed_out_at = persisted_timeout_at(&conn, &routine.id);
        let before_timeout = timed_out_at - jiff::SignedDuration::from_millis(1);
        let tick = super::super::occurrences::tick(&conn, before_timeout).unwrap();
        assert_eq!(tick.claimed.len(), 1);
        let calls = Cell::new(0_u8);

        let report = dispatch_claimed_occurrences_with_clock(
            &conn,
            &crate::api::NoopSessionRuntime,
            before_timeout,
            || {
                let call = calls.get();
                calls.set(call + 1);
                if call >= 2 {
                    timed_out_at
                } else {
                    before_timeout
                }
            },
        )
        .unwrap();

        assert!(report.dispatched.is_empty());
        let state: (String, String, String) = conn
            .query_row(
                "SELECT o.state, r.status, a.state
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1 AND a.attempt_number = 2",
                [outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            state,
            ("failed".into(), "failed".into(), "timed_out".into())
        );
    }

    #[test]
    fn retry_crossing_claim_expiry_inside_persistence_is_restored() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("retry-persist-lease");
        routine.timeout_minutes = 120;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(&conn, &UnavailableRuntime, &routine, launched_at).unwrap();
        assert_eq!(outcome.status, "retry_scheduled");
        let claimed_at = launched_at + jiff::SignedDuration::from_secs(1);
        let tick = super::super::occurrences::tick(&conn, claimed_at).unwrap();
        assert_eq!(tick.claimed.len(), 1);
        let after_lease = claimed_at + jiff::SignedDuration::from_mins(61);
        let calls = Cell::new(0_u8);

        dispatch_claimed_occurrences_with_clock(
            &conn,
            &crate::api::NoopSessionRuntime,
            claimed_at,
            || {
                let call = calls.get();
                calls.set(call + 1);
                if call >= 2 {
                    after_lease
                } else {
                    claimed_at
                }
            },
        )
        .unwrap();

        let state: (String, String, String) = conn
            .query_row(
                "SELECT o.state, r.status, a.state
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1 AND a.attempt_number = 2",
                [outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            state,
            ("planned".into(), "running".into(), "adopted".into())
        );
    }

    #[test]
    fn deleting_definition_does_not_disable_running_deadline() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("daily");
        routine.timeout_minutes = 1;
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        assert!(super::super::store::remove_definition_for_test(&conn, "daily").unwrap());

        let timed_out_at = persisted_timeout_at(&conn, "daily");
        assert!(
            enforce_run_timeouts(&conn, &crate::api::NoopSessionRuntime, timed_out_at)
                .unwrap()
                .is_empty()
        );
        let session = crate::store::get_session(
            &conn,
            outcome.session_id.as_deref().expect("linked session"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(session.status, "killed");
    }

    #[test]
    fn unproven_timeout_termination_remains_running() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("daily");
        routine.timeout_minutes = 1;
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        let timed_out_at = persisted_timeout_at(&conn, "daily");

        let failures = enforce_run_timeouts(&conn, &FailedKillRuntime, timed_out_at).unwrap();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("termination is unproven"));

        let session = crate::store::get_session(
            &conn,
            outcome.session_id.as_deref().expect("linked session"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(session.status, "running");
        let run = super::super::runs::list_runs(&conn, "daily", 10)
            .unwrap()
            .remove(0);
        assert_eq!(run.status, "running");
    }

    #[test]
    fn unproven_timeout_stop_enters_recovery_without_automatic_retry() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("timeout-recovery");
        routine.timeout_minutes = 1;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        let timed_out_at = persisted_timeout_at(&conn, &routine.id);

        let failures = enforce_run_timeouts(&conn, &FailedKillRuntime, timed_out_at).unwrap();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("termination is unproven"));

        let lifecycle: (String, String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT o.state, a.state, a.failure_class, a.state_reason
                 FROM automation_occurrences AS o
                 JOIN automation_runs AS r ON r.occurrence_id = o.id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            lifecycle,
            (
                "recovery_required".to_string(),
                "ambiguous".to_string(),
                Some("ambiguous_evidence".to_string()),
                Some("timeout stop was not confirmed".to_string()),
            )
        );
        let attempts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_attempts WHERE run_id = ?1",
                [&outcome.run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            attempts, 1,
            "an unconfirmed timeout stop must not become an automatic retry"
        );
        assert_eq!(
            crate::store::get_session(
                &conn,
                outcome.session_id.as_deref().expect("linked session"),
            )
            .unwrap()
            .expect("persisted session")
            .status,
            "running",
            "an unconfirmed stop must not be represented as a stopped session"
        );
    }

    #[test]
    fn timeout_wins_over_late_completion_without_opening_a_retry() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("timeout-race");
        routine.timeout_minutes = 1;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        let timed_out_at = persisted_timeout_at(&conn, &routine.id);

        assert!(
            enforce_run_timeouts(&conn, &crate::api::NoopSessionRuntime, timed_out_at)
                .unwrap()
                .is_empty()
        );
        assert!(
            !crate::store::update_session_terminal_if_active(
                &conn,
                outcome.session_id.as_deref().expect("linked session"),
                "completed",
                Some(0),
                &(timed_out_at + jiff::SignedDuration::from_millis(1)).millis_z(),
            )
            .unwrap(),
            "a late completion must lose to the already-recorded timeout stop"
        );
        assert_eq!(
            settle_finished_runs(&conn, timed_out_at).unwrap(),
            SettlementReport::default(),
            "a losing completion observation must not produce a second settlement"
        );

        let lifecycle: (String, String, String, Option<String>) = conn
            .query_row(
                "SELECT r.status, o.state, a.state, a.failure_class
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            lifecycle,
            (
                "failed".to_string(),
                "failed".to_string(),
                "timed_out".to_string(),
                Some("timeout".to_string()),
            )
        );
        let attempts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_attempts WHERE run_id = ?1",
                [&outcome.run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            attempts, 1,
            "a timeout must remain a timeout unless persisted policy explicitly permits retry"
        );
    }

    #[test]
    fn timeout_stop_acknowledgement_releases_a_fence_after_natural_completion() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("timeout-ack-race");
        routine.timeout_minutes = 1;
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        let outcome =
            run_routine_now(&conn, &crate::api::NoopSessionRuntime, &routine, now).unwrap();
        let runtime = TerminalOnStop {
            conn: &conn,
            at: now + jiff::SignedDuration::from_secs(30),
            acknowledged: true,
        };
        assert!(
            enforce_run_timeouts(&conn, &runtime, persisted_timeout_at(&conn, &routine.id))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            settle_finished_runs(&conn, persisted_timeout_at(&conn, &routine.id))
                .unwrap()
                .succeeded,
            1
        );
        let fences: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_stop_fences WHERE run_id = ?1",
                [&outcome.run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fences, 0);
    }

    struct TerminalOnStop<'a> {
        conn: &'a Connection,
        at: UtcTime,
        acknowledged: bool,
    }

    impl SessionRuntime for TerminalOnStop<'_> {
        fn launch_session(&self, _: &SessionLaunch) -> anyhow::Result<()> {
            Ok(())
        }
        fn send_input(&self, _: &str, _: &serde_json::Value) -> anyhow::Result<()> {
            Ok(())
        }
        fn kill_session(&self, session: &str) -> anyhow::Result<()> {
            crate::store::update_session_terminal_if_active(
                self.conn,
                session,
                "completed",
                Some(0),
                &self.at.millis_z(),
            )?;
            if !self.acknowledged {
                anyhow::bail!("stop acknowledgement lost");
            }
            Ok(())
        }
    }

    #[test]
    fn timeout_stop_without_acknowledgement_preserves_terminal_session_recovery() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("timeout-unknown-race");
        routine.timeout_minutes = 1;
        insert_definition(&conn, &routine).unwrap();
        let now = UtcTime::now();
        let outcome =
            run_routine_now(&conn, &crate::api::NoopSessionRuntime, &routine, now).unwrap();
        let runtime = TerminalOnStop {
            conn: &conn,
            at: now + jiff::SignedDuration::from_secs(30),
            acknowledged: false,
        };
        assert_eq!(
            enforce_run_timeouts(&conn, &runtime, persisted_timeout_at(&conn, &routine.id))
                .unwrap()
                .len(),
            1
        );
        let states: (String, String, String) = conn
            .query_row(
                "SELECT r.status, o.state, a.state FROM automation_runs r
             JOIN automation_occurrences o ON o.id = r.occurrence_id
             JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            states,
            (
                "running".into(),
                "recovery_required".into(),
                "ambiguous".into()
            )
        );
    }

    #[test]
    fn completion_wins_over_late_timeout_without_rewriting_terminal_state() {
        let (_temp, conn) = temp_store();
        let mut routine = definition("completion-timeout-race");
        routine.timeout_minutes = 1;
        routine.retry = RoutineRetryPolicy {
            max_attempts: 2,
            backoff_policy: BackoffPolicy::None,
            backoff_seconds: None,
            retryable_classes: BTreeSet::from([RetryableClass::RuntimeUnavailable]),
        };
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        let completed_at = launched_at + jiff::SignedDuration::from_secs(30);
        let timed_out_at = persisted_timeout_at(&conn, &routine.id);
        assert!(
            completed_at < timed_out_at,
            "the completion observation must win before the later timeout pass"
        );
        assert!(crate::store::update_session_terminal_if_active(
            &conn,
            outcome.session_id.as_deref().expect("linked session"),
            "completed",
            Some(0),
            &completed_at.millis_z(),
        )
        .unwrap());
        let settlement = settle_finished_runs(&conn, completed_at).unwrap();
        assert_eq!(settlement.succeeded, 1);
        assert_eq!(settlement.failed, 0);

        assert!(
            enforce_run_timeouts(&conn, &crate::api::NoopSessionRuntime, timed_out_at)
                .unwrap()
                .is_empty(),
            "a later timeout observation must lose to the completed terminal state"
        );
        assert_eq!(
            settle_finished_runs(&conn, timed_out_at).unwrap(),
            SettlementReport::default(),
            "the losing timeout observation must not settle a second terminal result"
        );
        let lifecycle: (String, String, String, Option<String>) = conn
            .query_row(
                "SELECT r.status, o.state, a.state, a.failure_class
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            lifecycle,
            (
                "succeeded".to_string(),
                "succeeded".to_string(),
                "succeeded".to_string(),
                None,
            )
        );
        let attempts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_attempts WHERE run_id = ?1",
                [&outcome.run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            attempts, 1,
            "the losing timeout must not open an automatic retry after completion"
        );
        assert!(
            !crate::store::update_session_terminal_if_active(
                &conn,
                outcome.session_id.as_deref().expect("linked session"),
                "killed",
                None,
                &timed_out_at.millis_z(),
            )
            .unwrap(),
            "a timeout observed after completion must not rewrite the session terminal state"
        );
    }

    #[test]
    fn durable_launch_failure_rolls_back_session_run_and_attempt() {
        let (temp, conn) = temp_store();
        let routine = definition("launch-crash");
        insert_definition(&conn, &routine).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER synthetic_launch_crash
             BEFORE INSERT ON automation_attempts
             BEGIN
                 SELECT RAISE(ABORT, 'synthetic launch crash');
             END;",
        )
        .unwrap();

        let error = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            UtcTime::now(),
        )
        .unwrap_err();

        assert!(error.contains("synthetic launch crash"), "{error}");
        drop(conn);
        let conn = crate::store::open_store(&temp.path().join("store.sqlite")).unwrap();
        let (sessions, runs, attempts): (i64, i64, i64) = conn
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM sessions),
                    (SELECT COUNT(*) FROM automation_runs),
                    (SELECT COUNT(*) FROM automation_attempts)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((sessions, runs, attempts), (0, 0, 0));
        let (state, reason): (String, String) = conn
            .query_row(
                "SELECT state, failure_reason
                 FROM automation_occurrences
                 WHERE automation_id = 'launch-crash'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "failed");
        assert!(reason.contains("synthetic launch crash"), "{reason}");
    }

    #[test]
    fn terminal_settlement_failure_rolls_back_and_retries_from_session_evidence() {
        let (temp, conn) = temp_store();
        let routine = definition("settlement-crash");
        insert_definition(&conn, &routine).unwrap();
        let launched_at = UtcTime::now();
        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &routine,
            launched_at,
        )
        .unwrap();
        let session_id = outcome.session_id.as_deref().unwrap();
        let finished_at = launched_at + jiff::SignedDuration::from_secs(1);
        crate::store::update_session_terminal_if_active(
            &conn,
            session_id,
            "completed",
            Some(0),
            &finished_at.millis_z(),
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER synthetic_settlement_crash
             BEFORE UPDATE OF status ON automation_runs
             WHEN NEW.status != 'running'
             BEGIN
                 SELECT RAISE(ABORT, 'synthetic settlement crash');
             END;",
        )
        .unwrap();

        let error = settle_finished_runs(&conn, finished_at).unwrap_err();

        assert!(error.contains("synthetic settlement crash"), "{error}");
        drop(conn);
        let conn = crate::store::open_store(&temp.path().join("store.sqlite")).unwrap();
        let lifecycle: (String, String, String) = conn
            .query_row(
                "SELECT r.status, o.state, a.state
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            lifecycle,
            (
                "running".to_string(),
                "running".to_string(),
                "started".to_string(),
            )
        );
        assert_eq!(
            conn.query_row(
                "SELECT status, exit_code FROM sessions WHERE id = ?1",
                [session_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i32>>(1)?)),
            )
            .unwrap(),
            ("completed".to_string(), Some(0))
        );

        conn.execute_batch("DROP TRIGGER synthetic_settlement_crash")
            .unwrap();
        assert_eq!(
            settle_finished_runs(&conn, finished_at).unwrap(),
            SettlementReport {
                succeeded: 1,
                ..SettlementReport::default()
            }
        );
        let lifecycle: (String, String, String) = conn
            .query_row(
                "SELECT r.status, o.state, a.state
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
                [&outcome.run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            lifecycle,
            (
                "succeeded".to_string(),
                "succeeded".to_string(),
                "succeeded".to_string(),
            )
        );
    }

    #[test]
    fn dispatches_only_the_oldest_bounded_claim_batch() {
        let (_temp, conn) = temp_store();
        let now = UtcTime::now();
        for index in 0..65 {
            let automation_id = format!("dispatch-load-{index:02}");
            let mut routine = definition(&automation_id);
            routine.status = RoutineStatus::Active;
            insert_definition(&conn, &routine).unwrap();
            let occurrence_id = format!("dispatch-occurrence-{index:02}");
            let scheduled_for = now - jiff::SignedDuration::from_secs(65 - i64::from(index));
            conn.execute(
                "INSERT INTO automation_occurrences
                    (id, automation_id, automation_revision, definition_digest, scheduled_for,
                     kind, state, attempt, lease_owner, lease_expires_at, created_at, updated_at)
                 SELECT ?1, id, revision, definition_digest, ?2,
                        'scheduled', 'claimed', 1, 'daemon', ?3, ?4, ?4
                 FROM automation_definitions
                 WHERE id = ?5",
                rusqlite::params![
                    occurrence_id,
                    scheduled_for.millis_z(),
                    (now + jiff::SignedDuration::from_mins(60)).millis_z(),
                    now.millis_z(),
                    automation_id,
                ],
            )
            .unwrap();
        }

        let report =
            dispatch_claimed_occurrences(&conn, &crate::api::NoopSessionRuntime, now).unwrap();

        assert_eq!(report.dispatched.len(), 64);
        assert_eq!(
            conn.query_row(
                "SELECT id FROM automation_occurrences WHERE state = 'claimed'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
            "dispatch-occurrence-64"
        );
    }

    #[test]
    fn missing_cwd_fails_without_launching() {
        let (_temp, conn) = temp_store();
        let mut definition = definition("nocwd");
        definition.cwd = None;
        insert_definition(&conn, &definition).unwrap();

        let outcome = run_routine_now(
            &conn,
            &crate::api::NoopSessionRuntime,
            &definition,
            UtcTime::now(),
        )
        .unwrap();
        assert_eq!(outcome.status, "failed");
        assert!(outcome.error.as_deref().unwrap().contains("no cwd"));
    }

    // The scoped read launch is Unix-only.
    #[cfg(unix)]
    #[test]
    fn a_routine_that_declares_authority_dispatches_only_under_runtime_authority() {
        use crate::automations::trusted_launch::{
            self,
            test_support::{r0, read, read_through, scope, Fixture, GRANTED},
        };
        let fixture = Fixture::new();
        fixture.create("notes", r0(vec![scope("notes/today.md", false)]), "ACTIVE");
        let conn = &fixture.home.conn;

        // Dispatch: the owner grant, the familiar binding and the signed
        // Threads decision, verified and consumed inside the launch
        // transaction, pin the scoped read envelope.
        let (run_id, launched) = fixture.dispatch("notes");
        assert_eq!(launched.harness, "claude");
        assert_eq!(
            launched.projection.runtime.descriptor_digest.value.as_str(),
            crate::automations::runtime_envelope::CLAUDE_R0_SCOPED_READ.descriptor_digest()
        );
        let decision_id: String = conn
            .query_row(
                "SELECT decision_id FROM automation_threads_decisions",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(crate::automations::threads_decisions::consumed(conn, &decision_id).unwrap());

        // Launch: admitted under exactly the decision's scopes.
        let prepared = trusted_launch::prepare(conn, &fixture.launch(&launched), UtcTime::now())
            .expect("the granted launch is admitted");
        let results = read_through(prepared, &[read("notes/today.md"), read("note.txt")]);
        assert_eq!(results[0].0["content"], GRANTED);
        assert!(
            results[1].1,
            "the sibling the grant does not name is refused"
        );
        assert_eq!(results[1].0["refusal"], "scope_missing");

        // The session ends cleanly: its stream accounts for everything, and
        // the writer that ends it records the terminal observer's evidence.
        let session_id: String = conn
            .query_row(
                "SELECT session_id FROM automation_runs WHERE id = ?1",
                [&run_id],
                |row| row.get(0),
            )
            .unwrap();
        let ended = UtcTime::now() + jiff::SignedDuration::from_secs(30);
        let event = |kind: &str, payload: serde_json::Value| crate::store::EventRecord {
            seq: 0,
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session_id.clone(),
            kind: kind.to_owned(),
            payload_json: payload.to_string(),
            created_at: ended.millis_z(),
        };
        // Both reads reached the service, so the stream shows both.
        let stream = crate::automations::stream_observation::test_support::stream(
            &crate::automations::stream_observation::test_support::scoped_read_run_calling(2),
        );
        let transaction = conn.unchecked_transaction().unwrap();
        crate::store::insert_event(&transaction, &event("output", json!({ "data": stream })))
            .unwrap();
        assert!(crate::store::update_session_terminal_if_active(
            &transaction,
            &session_id,
            "completed",
            Some(0),
            &ended.millis_z(),
        )
        .unwrap());
        crate::store::insert_event(
            &transaction,
            &event("exit", json!({ "status": "completed", "exitCode": 0 })),
        )
        .unwrap();
        assert_eq!(
            crate::automations::terminal_observer::record(
                &transaction,
                &session_id,
                TerminalOutcome::Succeeded,
                ended,
            ),
            crate::automations::terminal_observer::Recorded::Stored
        );
        transaction.commit().unwrap();

        // Settlement consumes the evidence and settles the run through the
        // adapter, with the launched receipt and its authority evidence.
        let settled = settle_finished_runs(conn, ended).unwrap();
        assert_eq!(settled.succeeded, 1, "{settled:?}");
        let status: String = conn
            .query_row(
                "SELECT status FROM automation_runs WHERE id = ?1",
                [&run_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "succeeded");

        // The decision was consumed once; a second consumption refuses.
        let decided = crate::automations::threads_decisions::recorded(conn, &decision_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            crate::automations::threads_decisions::consume_in(conn, &decided, ended).unwrap(),
            Err(crate::automations::threads_decisions::DecisionRefusal::Replayed)
        );

        // A manual run carries no owner grant of its own yet.
        let definition: RoutineDefinition = serde_json::from_str(
            &conn
                .query_row(
                    "SELECT definition_json FROM automation_definitions WHERE id = 'notes'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap();
        let error = dispatch_occurrence(
            conn,
            &crate::api::NoopSessionRuntime,
            &definition,
            "occurrence.manual",
            &fixture.project_text(),
            UtcTime::now(),
        )
        .unwrap_err();
        assert!(error.contains("runs only on its schedule"), "{error}");
    }

    // The scoped read launch is Unix-only.
    #[cfg(unix)]
    #[test]
    fn a_routine_without_authority_still_dispatches_as_base_v1() {
        use crate::automations::trusted_launch::test_support::Fixture;
        let fixture = Fixture::new();
        let routine = json!({
            "schemaVersion": 1, "id": "plain", "name": "Plain", "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
            "overlap": "forbid", "timeoutMinutes": 30, "runtime": "claude",
            "cwd": fixture.project_text(), "prompt": "Summarise the notes."
        });
        let (status, response) = crate::control_plane::route_action_with_authority(
            json!({ "action": "coven.automations.definition.create.v1",
                    "adoptionKey": "adopt:plain:create", "definition": routine }),
            &fixture.home.conn,
            &crate::api::NoopSessionRuntime,
            crate::automations::owner_grants::CommandAuthority::OwnerLocal,
        );
        assert!(status == 200 && response.accepted, "{response:?}");
        let now = crate::timestamp::truncate_millis(UtcTime::now()).unwrap();
        assert!(crate::automations::occurrences::insert_claimed_occurrence(
            &fixture.home.conn,
            "occurrence.plain-1",
            "plain",
            "daemon",
            60,
            now,
        )
        .unwrap());
        let runtime = crate::automations::trusted_launch::test_support::RecordingRuntime::default();
        let report =
            dispatch_claimed_occurrences_with_clock(&fixture.home.conn, &runtime, now, || now)
                .unwrap();
        assert_eq!(report.dispatched.len(), 1, "{:?}", report.failed);
        assert_eq!(*runtime.base.lock().unwrap(), 1);
        assert!(
            runtime.launched.lock().unwrap().is_empty(),
            "a routine without authority never carries a projection"
        );
        let decided: i64 = fixture
            .home
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'automation_threads_decisions'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(decided, 0, "no Threads decision is made for it");
    }

    #[cfg(unix)]
    #[test]
    fn a_corrupt_observer_key_does_not_stop_base_v1_settlement() {
        use crate::automations::trusted_launch::test_support::{Fixture, RecordingRuntime};
        let fixture = Fixture::new();
        let conn = &fixture.home.conn;
        let routine = json!({
            "schemaVersion": 1, "id": "plain", "name": "Plain", "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
            "overlap": "forbid", "timeoutMinutes": 30, "runtime": "claude",
            "cwd": fixture.project_text(), "prompt": "Summarise the notes."
        });
        let (status, response) = crate::control_plane::route_action_with_authority(
            json!({ "action": "coven.automations.definition.create.v1",
                    "adoptionKey": "adopt:plain:create", "definition": routine }),
            conn,
            &crate::api::NoopSessionRuntime,
            crate::automations::owner_grants::CommandAuthority::OwnerLocal,
        );
        assert!(status == 200 && response.accepted, "{response:?}");
        fixture.schedule("plain");
        let now = UtcTime::now();
        let runtime = RecordingRuntime::default();
        let report = dispatch_claimed_occurrences_with_clock(conn, &runtime, now, || now).unwrap();
        assert_eq!(report.dispatched.len(), 1, "{:?}", report.failed);
        let run_id = &report.dispatched[0];

        // A malformed terminal-observer key record.
        crate::automations::authority_keys::ensure_authority_keys_schema(conn).unwrap();
        conn.execute(
            "INSERT INTO automation_authority_keys
                (key_id, role, proof_ref, producer_component, producer_instance_id,
                 public_key_der_hex, valid_from, created_at)
             VALUES ('corrupt', 'terminal-observer', 'proof:corrupt', 'coven', 'daemon',
                     'not-hex', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();

        let session_id: String = conn
            .query_row(
                "SELECT session_id FROM automation_runs WHERE id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .unwrap();
        let ended = now + jiff::SignedDuration::from_secs(30);
        assert!(crate::store::update_session_terminal_if_active(
            conn,
            &session_id,
            "completed",
            Some(0),
            &ended.millis_z(),
        )
        .unwrap());
        let settled = settle_finished_runs(conn, ended).expect("BaseV1 settlement proceeds");
        assert_eq!(settled.succeeded, 1, "{settled:?}");
    }

    #[cfg(unix)]
    #[test]
    fn an_adapter_refusal_is_recorded_on_the_occurrence() {
        use crate::automations::trusted_launch::test_support::{r0, Fixture};
        let fixture = Fixture::new();
        // Only the project root is bound to a launch, so the adapter refuses
        // this declaration before deciding.
        let mut authority = r0(vec![]);
        authority["scopes"] = json!([{ "kind": "filesystem", "root": "workspace",
            "path": "notes/today.md", "access": "read", "recursive": false }]);
        fixture.create("notes", authority, "ACTIVE");
        let occurrence = fixture.schedule("notes");
        let (report, runtime) = fixture.dispatch_pass();
        assert!(report.dispatched.is_empty());
        assert!(runtime.launched.lock().unwrap().is_empty());
        let (state, reason): (String, Option<String>) = fixture
            .home
            .conn
            .query_row(
                "SELECT state, failure_reason FROM automation_occurrences WHERE id = ?1",
                [&occurrence],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "failed");
        let reason = reason.unwrap_or_default();
        assert!(
            reason.contains(AuthorityProfileErrorCode::RuntimeDowngrade.as_str()),
            "{reason}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_manual_occurrence_of_an_authority_routine_is_refused() {
        use crate::automations::trusted_launch::test_support::{r0, scope, Fixture};
        let fixture = Fixture::new();
        fixture.create("notes", r0(vec![scope("notes/today.md", false)]), "ACTIVE");
        let conn = &fixture.home.conn;
        let now = UtcTime::now();
        assert!(crate::automations::occurrences::insert_claimed_occurrence(
            conn,
            "occurrence.notes-manual",
            "notes",
            "daemon",
            60,
            now,
        )
        .unwrap());
        let (report, runtime) = fixture.dispatch_pass();
        assert!(report.dispatched.is_empty(), "{report:?}");
        assert!(runtime.launched.lock().unwrap().is_empty());
        let reason: Option<String> = conn
            .query_row(
                "SELECT failure_reason FROM automation_occurrences
                 WHERE id = 'occurrence.notes-manual'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            reason
                .as_deref()
                .unwrap_or_default()
                .contains("runs only on its schedule"),
            "{reason:?}"
        );
        let decided: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'automation_threads_decisions'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(decided, 0, "no decision is made or consumed for it");
    }

    /// A mission's internal definition is absent to every routine read, so
    /// only Runtime Authority, whose trusted adapter its submit grants,
    /// dispatches it. The ambient path finds no definition to pin.
    #[cfg(unix)]
    #[test]
    fn only_runtime_authority_pins_a_mission_definition() {
        use crate::automations::missions;
        use crate::automations::trusted_launch::test_support::{scope, Fixture};
        let fixture = Fixture::new();
        let conn = &fixture.home.conn;
        let head = fixture.home.head();
        let at = UtcTime::now();
        missions::execute_mission_submit(
            conn,
            &crate::api::NoopSessionRuntime,
            crate::automations::owner_grants::CommandAuthority::OwnerLocal,
            json!({
                "action": missions::SUBMIT_ACTION,
                "adoptionKey": "adopt:mission:ambient",
                "familiar": { "rootId": head.root.root_id, "revisionId": head.head.revision_id },
                "envelope": missions::advertised_envelopes()[0].clone(),
                "project": { "cwd": fixture.project_text() },
                "scopes": [scope("notes/today.md", false)],
                "task": { "statement": "Summarize.", "prompt": "Summarize the notes." },
                "limits": { "timeoutMinutes": 10 },
                "validUntil": (at + jiff::SignedDuration::from_mins(10)).millis_z(),
            }),
            at,
        )
        .unwrap();
        let (occurrence_id, definition_json): (String, String) = conn
            .query_row(
                "SELECT mission.occurrence_id, definition.definition_json
                 FROM automation_missions AS mission
                 JOIN automation_definitions AS definition
                   ON definition.id = mission.automation_id",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let definition: RoutineDefinition = serde_json::from_str(&definition_json).unwrap();
        let refusal = ensure_dispatch_definition_pin(
            conn,
            &occurrence_id,
            &definition,
            None,
            AutomationAuthorityMode::BaseV1,
        )
        .unwrap_err();
        assert!(
            refusal.contains("vanished after occurrence fencing"),
            "{refusal}"
        );
        let trusted = crate::automations::trusted_authority::TrustedAuthority::new(
            conn,
            fixture.home.path(),
            at,
        );
        ensure_dispatch_definition_pin(
            conn,
            &occurrence_id,
            &definition,
            None,
            AutomationAuthorityMode::RuntimeAuthority(&trusted),
        )
        .unwrap();
    }
}
