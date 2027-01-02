use crate::timestamp::Rfc3339;
use crate::timestamp::UtcTime;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant as StdInstant};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::capability_negotiation::{negotiate_definition, DefinitionNegotiation};
use super::command_adoption::{
    ensure_global_adoption_key_guards, execute_definition_command, DefinitionCommand,
    DefinitionCommandOutcome, AUTOMATION_COMMAND_ADOPTIONS_SCHEMA_SQL,
};
use super::contract::error::ErrorCode;
use super::contract::events::EventReducer;
use super::contract::types::{AdoptionKey, AutomationId, OccurrenceId, Sha256Digest};
use super::contract::{
    canonicalize, canonicalize_without_integrity, sha256_hex, AutomationDefinition,
    AutomationReceipt, EventEnvelope,
};
use super::rrule::{parse_rrule, RruleFrequency};
use super::runs::{
    record_run_finish, record_run_start, RunFinish, RunStart, AUTOMATION_ATTEMPTS_SCHEMA_SQL,
};

mod attempt_retry_process_crash;
mod automatic_retry_process_crash;
mod cancellation_timeout_process_crash;
mod command_envelope_outcomes;
mod command_process_crash_recovery;
mod command_storage_capacity_recovery;
mod command_storage_corruption_recovery;
mod command_storage_lock_recovery;
mod command_storage_readonly_recovery;
mod command_transaction_rollback;
mod event_feed_process_crash;
mod flat_cancellation_process_crash;
mod held_settlement_process_crash;
mod legacy_import_source_preservation;
mod mission_commands;
mod no_process_receipt_process_crash;
mod occurrence_recovery_process_crash;
mod process_crash_fixture;
mod result_delivery_process_crash;
mod result_delivery_recovery;
mod retry_timeout_process_crash;
mod run_cancellation_process_crash;
mod run_launch_process_crash;
mod run_now_envelope_process_crash;
mod run_now_process_crash;
mod run_settlement_process_crash;
mod runtime_authority_terminal_recovery;
#[cfg(unix)]
mod scoped_read_authority;
#[cfg(unix)]
mod scoped_read_fixture;
#[cfg(unix)]
mod scoped_read_process_crash;
mod startup_wake_trace;
mod tick_process_crash;
mod timeout_enforcement_process_crash;
mod waiting_retry_cancellation_process_crash;
use startup_wake_trace::{StartupWakeOutcome, StartupWakePhase, StartupWakeTrace};

/// Execute the disposable hidden process-crash conformance worker.
pub fn command_crash_worker(request: &Value) -> Result<(), &'static str> {
    command_process_crash_recovery::worker(request)
}

/// Execute the disposable hidden result-delivery crash conformance worker.
pub fn result_delivery_crash_worker(request: &Value) -> Result<(), &'static str> {
    result_delivery_process_crash::worker(request)
}

/// Execute the disposable hidden run-settlement crash conformance worker.
pub fn run_settlement_crash_worker(request: &Value) -> Result<(), &'static str> {
    run_settlement_process_crash::worker(request)
}

/// Execute the disposable hidden run-launch crash conformance worker.
pub fn run_launch_crash_worker(request: &Value) -> Result<(), &'static str> {
    run_launch_process_crash::worker(request)
}

/// Execute the disposable hidden attempt-retry crash conformance worker.
pub fn attempt_retry_crash_worker(request: &Value) -> Result<(), &'static str> {
    attempt_retry_process_crash::worker(request)
}

/// Execute the disposable hidden occurrence-recovery crash conformance worker.
pub fn occurrence_recovery_crash_worker(request: &Value) -> Result<(), &'static str> {
    occurrence_recovery_process_crash::worker(request)
}

/// Execute the disposable hidden run-cancellation crash conformance worker.
pub fn run_cancellation_crash_worker(request: &Value) -> Result<(), &'static str> {
    run_cancellation_process_crash::worker(request)
}

/// Execute the disposable hidden flat-cancellation crash conformance worker.
pub fn flat_cancellation_crash_worker(request: &Value) -> Result<(), &'static str> {
    flat_cancellation_process_crash::worker(request)
}

/// Execute the disposable hidden timeout-enforcement crash conformance worker.
pub fn timeout_enforcement_crash_worker(request: &Value) -> Result<(), &'static str> {
    timeout_enforcement_process_crash::worker(request)
}

/// Execute the disposable hidden held-settlement crash conformance worker.
pub fn held_settlement_crash_worker(request: &Value) -> Result<(), &'static str> {
    held_settlement_process_crash::worker(request)
}

/// Execute the disposable hidden automatic-retry crash conformance worker.
pub fn automatic_retry_crash_worker(request: &Value) -> Result<(), &'static str> {
    automatic_retry_process_crash::worker(request)
}

/// Execute the disposable hidden retry-timeout crash conformance worker.
pub fn retry_timeout_crash_worker(request: &Value) -> Result<(), &'static str> {
    retry_timeout_process_crash::worker(request)
}

/// Execute the disposable hidden waiting-retry cancellation crash conformance
/// worker.
pub fn waiting_retry_cancellation_crash_worker(request: &Value) -> Result<(), &'static str> {
    waiting_retry_cancellation_process_crash::worker(request)
}

/// Execute the disposable hidden run-now crash conformance worker.
pub fn run_now_crash_worker(request: &Value) -> Result<(), &'static str> {
    run_now_process_crash::worker(request)
}

/// Execute the disposable hidden run-now envelope crash conformance worker.
pub fn run_now_envelope_crash_worker(request: &Value) -> Result<(), &'static str> {
    run_now_envelope_process_crash::worker(request)
}

/// Execute the disposable hidden scheduler-tick crash conformance worker.
pub fn tick_crash_worker(request: &Value) -> Result<(), &'static str> {
    tick_process_crash::worker(request)
}

/// Execute the disposable hidden no-process receipt crash conformance worker.
pub fn no_process_receipt_crash_worker(request: &Value) -> Result<(), &'static str> {
    no_process_receipt_process_crash::worker(request)
}

/// Execute the disposable hidden event-feed crash conformance worker.
pub fn event_feed_crash_worker(request: &Value) -> Result<(), &'static str> {
    event_feed_process_crash::worker(request)
}

/// Execute the disposable hidden cancellation-timeout race crash conformance
/// worker.
pub fn cancellation_timeout_crash_worker(request: &Value) -> Result<(), &'static str> {
    cancellation_timeout_process_crash::worker(request)
}

/// Runs the isolated child side of the scoped read crash fixture. Scoped
/// reads run only on Unix.
pub fn scoped_read_crash_worker(request: &Value) -> Result<(), &'static str> {
    #[cfg(unix)]
    return scoped_read_process_crash::worker(request);
    #[cfg(not(unix))]
    {
        let _ = request;
        Err("conformance suite is unsupported")
    }
}

const TARGET_CAPABILITY_SCHEMA_VERSION: &str = "coven.automations.conformance-target-capability.v1";
const SUITE_REQUEST_SCHEMA_VERSION: &str = "coven.automations.conformance-suite-request.v1";
const SUITE_RESULT_SCHEMA_VERSION: &str = "coven.automations.conformance-suite-result.v1";
#[cfg(not(test))]
const CONFORMANCE_SCRATCH_ENV: &str = "COVEN_AUTOMATIONS_CONFORMANCE_SCRATCH";
const SCHEDULER_CONFORMANCE_SYNC_TIMEOUT: StdDuration = StdDuration::from_secs(5);
const CAPABILITY_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.capability-negotiation-vectors.v1";
const CALENDAR_SCHEDULE_RESOLUTION_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.calendar-schedule-resolution-vectors.v1";
const CANCELLATION_TIMEOUT_ARBITRATION_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.cancellation-timeout-arbitration-vectors.v1";
const COMMAND_ADOPTION_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.command-adoption-idempotency-vectors.v1";
const DEFINITION_LIFECYCLE_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.definition-lifecycle-transitions-vectors.v1";
const ATTEMPT_TERMINAL_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.attempt-terminal-immutability-vectors.v1";
const DEFINITION_VALIDATION_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.definition-validation-vectors.v1";
const EVENT_REDUCER_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.event-reducer-determinism-vectors.v1";
const MISFIRE_LATEST_PLANNING_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.misfire-latest-planning-vectors.v1";
const OCCURRENCE_LEASE_RECOVERY_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.occurrence-lease-recovery-vectors.v1";
const OVERLAP_FORBID_CLAIMING_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.overlap-forbid-claiming-vectors.v1";
const RETRY_BACKOFF_TIMING_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.retry-backoff-timing-vectors.v1";
const RETRY_QUARANTINE_RECOVERY_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.retry-quarantine-recovery-vectors.v1";
const RETRY_QUARANTINE_FIXTURE_CREATED_AT: &str = "2026-09-01T08:00:00.000Z";
const RETRY_QUARANTINE_OBSERVE_AT: &str = "2026-09-02T10:00:00.000Z";
const SCHEDULER_LEADERSHIP_FENCING_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.scheduler-leadership-fencing-vectors.v1";
const SCHEDULER_LEADERSHIP_FIRST_AT: &str = "2026-09-03T12:00:00.000Z";
const SCHEDULER_LEADERSHIP_SECOND_AT: &str = "2026-09-03T12:00:01.000Z";
const STARTUP_RECONCILIATION_WAKE_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.startup-reconciliation-wake-vectors.v1";
const STARTUP_RECONCILIATION_CREATED_AT: &str = "2099-09-01T08:00:00.000Z";
const STARTUP_RECONCILIATION_OBSERVED_AT: &str = "2099-09-03T12:00:00.000Z";
const OCCURRENCE_FENCE_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.occurrence-fence-uniqueness-vectors.v1";
const RECEIPT_INTEGRITY_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.receipt-integrity-validation-vectors.v1";
const RRULE_VOCABULARY_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.rrule-vocabulary-vectors.v1";
const RUN_TERMINAL_VECTOR_SCHEMA_VERSION: &str =
    "coven.automations.run-terminal-monotonicity-vectors.v1";
const STRUCTURAL_PROFILE: &str = "structural";
const SCHEDULER_RELIABILITY_PROFILE: &str = "scheduler_reliability";
const RUNTIME_AUTHORITY_PROFILE: &str = "runtime_authority";
const MAX_CASES: usize = 128;

pub const CAPABILITY_NEGOTIATION_SUITE: &str = "capability-negotiation";
pub const CALENDAR_SCHEDULE_RESOLUTION_SUITE: &str = "calendar-schedule-resolution";
pub const CANCELLATION_TIMEOUT_ARBITRATION_SUITE: &str = "cancellation-timeout-arbitration";
pub const ATTEMPT_TERMINAL_IMMUTABILITY_SUITE: &str = "attempt-terminal-immutability";
pub const COMMAND_ADOPTION_IDEMPOTENCY_SUITE: &str = "command-adoption-idempotency";
pub const COMMAND_STORAGE_CORRUPTION_RECOVERY_SUITE: &str = "command-storage-corruption-recovery";
pub const COMMAND_STORAGE_READONLY_RECOVERY_SUITE: &str = "command-storage-readonly-recovery";
pub const COMMAND_TRANSACTION_ROLLBACK_SUITE: &str = "command-transaction-rollback";
pub const COMMAND_STORAGE_CAPACITY_RECOVERY_SUITE: &str = "command-storage-capacity-recovery";
pub const COMMAND_PROCESS_CRASH_RECOVERY_SUITE: &str = "command-process-crash-recovery";
pub const COMMAND_STORAGE_LOCK_RECOVERY_SUITE: &str = "command-storage-lock-recovery";
pub const COMMAND_ENVELOPE_OUTCOMES_SUITE: &str = "command-envelope-outcomes";
pub const DEFINITION_LIFECYCLE_TRANSITIONS_SUITE: &str = "definition-lifecycle-transitions";
pub const DEFINITION_VALIDATION_SUITE: &str = "definition-validation";
pub const EVENT_REDUCER_DETERMINISM_SUITE: &str = "event-reducer-determinism";
pub const LEGACY_IMPORT_SOURCE_PRESERVATION_SUITE: &str = "legacy-import-source-preservation";
pub const MISFIRE_LATEST_PLANNING_SUITE: &str = "misfire-latest-planning";
pub const MISSION_COMMANDS_SUITE: &str = "mission-commands";
pub const OCCURRENCE_LEASE_RECOVERY_SUITE: &str = "occurrence-lease-recovery";
pub const OVERLAP_FORBID_CLAIMING_SUITE: &str = "overlap-forbid-claiming";
pub const RETRY_BACKOFF_TIMING_SUITE: &str = "retry-backoff-timing";
pub const RETRY_QUARANTINE_RECOVERY_SUITE: &str = "retry-quarantine-recovery";
pub const SCHEDULER_LEADERSHIP_FENCING_SUITE: &str = "scheduler-leadership-fencing";
pub const STARTUP_RECONCILIATION_WAKE_SUITE: &str = "startup-reconciliation-wake";
pub const RESULT_DELIVERY_RECOVERY_SUITE: &str = "result-delivery-recovery";
pub const RESULT_DELIVERY_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "result-delivery-process-crash-recovery";
pub const RUN_SETTLEMENT_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "run-settlement-process-crash-recovery";
pub const RUN_LAUNCH_PROCESS_CRASH_RECOVERY_SUITE: &str = "run-launch-process-crash-recovery";
pub const ATTEMPT_RETRY_PROCESS_CRASH_RECOVERY_SUITE: &str = "attempt-retry-process-crash-recovery";
pub const OCCURRENCE_RECOVERY_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "occurrence-recovery-process-crash-recovery";
pub const RUN_CANCELLATION_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "run-cancellation-process-crash-recovery";
pub const FLAT_CANCELLATION_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "flat-cancellation-process-crash-recovery";
pub const TIMEOUT_ENFORCEMENT_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "timeout-enforcement-process-crash-recovery";
pub const HELD_SETTLEMENT_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "held-settlement-process-crash-recovery";
pub const AUTOMATIC_RETRY_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "automatic-retry-process-crash-recovery";
pub const RETRY_TIMEOUT_PROCESS_CRASH_RECOVERY_SUITE: &str = "retry-timeout-process-crash-recovery";
pub const WAITING_RETRY_CANCELLATION_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "waiting-retry-cancellation-process-crash-recovery";
pub const RUN_NOW_PROCESS_CRASH_RECOVERY_SUITE: &str = "run-now-process-crash-recovery";
pub const RUN_NOW_ENVELOPE_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "run-now-envelope-process-crash-recovery";
pub const TICK_PROCESS_CRASH_RECOVERY_SUITE: &str = "tick-process-crash-recovery";
pub const NO_PROCESS_RECEIPT_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "no-process-receipt-process-crash-recovery";
pub const EVENT_FEED_PROCESS_CRASH_RECOVERY_SUITE: &str = "event-feed-process-crash-recovery";
pub const CANCELLATION_TIMEOUT_PROCESS_CRASH_RECOVERY_SUITE: &str =
    "cancellation-timeout-process-crash-recovery";
pub const OCCURRENCE_FENCE_UNIQUENESS_SUITE: &str = "occurrence-fence-uniqueness";
pub const RECEIPT_INTEGRITY_VALIDATION_SUITE: &str = "receipt-integrity-validation";
pub const RRULE_VOCABULARY_SUITE: &str = "rrule-vocabulary";
pub const RUN_TERMINAL_MONOTONICITY_SUITE: &str = "run-terminal-monotonicity";
pub const RUNTIME_AUTHORITY_TERMINAL_RECOVERY_SUITE: &str = "runtime-authority-terminal-recovery";
/// Scoped reads run only on Unix, so only a Unix target offers their suites.
#[cfg(unix)]
pub const SCOPED_READ_AUTHORITY_SUITE: &str = "scoped-read-authority";
#[cfg(unix)]
pub const SCOPED_READ_PROCESS_CRASH_RECOVERY_SUITE: &str = "scoped-read-process-crash-recovery";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetCapability {
    schema_version: &'static str,
    profiles: Vec<TargetProfileCapability>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetProfileCapability {
    profile: &'static str,
    suites: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetSuiteResult {
    schema_version: &'static str,
    suite_id: String,
    pub status: TargetSuiteStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetSuiteStatus {
    Passed,
    Failed,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TargetSuiteRequest {
    schema_version: String,
    profile: String,
    suite_id: String,
    protocol_artifact: Value,
    subject_artifact: Value,
    vector: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CapabilityVectorSet {
    schema_version: String,
    cases: Vec<CapabilityVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CapabilityVectorCase {
    case_id: String,
    definition: Value,
    expected: ExpectedNegotiation,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum ExpectedNegotiation {
    Supported,
    Unsupported { variant: String },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandAdoptionVectorSet {
    schema_version: String,
    cases: Vec<CommandAdoptionVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandAdoptionVectorCase {
    case_id: String,
    adoption_key: String,
    definition: Value,
    conflicting_definition: Value,
    expected: ExpectedCommandAdoption,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CommandAdoptionOutcome {
    Committed,
    Replayed,
    Rejected,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedCommandAdoption {
    first_outcome: CommandAdoptionOutcome,
    exact_replay_outcome: CommandAdoptionOutcome,
    conflicting_replay_outcome: CommandAdoptionOutcome,
    conflict_code: ErrorCode,
    exact_replay_result_preserved: bool,
    exact_replay_event_preserved: bool,
    first_commit_time_preserved: bool,
    original_definition_preserved: bool,
    definition_rows: usize,
    adoption_rows: usize,
    event_rows: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DefinitionLifecycleVectorSet {
    schema_version: String,
    cases: Vec<DefinitionLifecycleVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DefinitionLifecycleVectorCase {
    case_id: String,
    scenario: DefinitionLifecycleScenario,
    initial_state: DefinitionLifecycleState,
    operation: DefinitionLifecycleOperation,
    expected: ExpectedDefinitionLifecycle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DefinitionLifecycleScenario {
    CreatePaused,
    CreateActive,
    CreateDisabledIsRefused,
    PausedToActive,
    ActiveToPaused,
    PausedToDisabled,
    ActiveToDisabled,
    PausedToTombstoned,
    ActiveToTombstoned,
    DisabledToTombstoned,
    DisabledToActiveIsRefused,
    DisabledToPausedIsRefused,
    DisabledToDisabledIsRefused,
    TombstonedToActiveIsRefused,
    TombstonedToPausedIsRefused,
    TombstonedToDisabledIsRefused,
    TombstonedToTombstonedIsRefused,
}

impl DefinitionLifecycleScenario {
    const COUNT: usize = 17;

    const fn input(self) -> (DefinitionLifecycleState, DefinitionLifecycleOperation) {
        match self {
            Self::CreatePaused => (
                DefinitionLifecycleState::Absent,
                DefinitionLifecycleOperation::CreatePaused,
            ),
            Self::CreateActive => (
                DefinitionLifecycleState::Absent,
                DefinitionLifecycleOperation::CreateActive,
            ),
            Self::CreateDisabledIsRefused => (
                DefinitionLifecycleState::Absent,
                DefinitionLifecycleOperation::CreateDisabled,
            ),
            Self::PausedToActive => (
                DefinitionLifecycleState::Paused,
                DefinitionLifecycleOperation::ReviseActive,
            ),
            Self::ActiveToPaused => (
                DefinitionLifecycleState::Active,
                DefinitionLifecycleOperation::RevisePaused,
            ),
            Self::PausedToDisabled => (
                DefinitionLifecycleState::Paused,
                DefinitionLifecycleOperation::Disable,
            ),
            Self::ActiveToDisabled => (
                DefinitionLifecycleState::Active,
                DefinitionLifecycleOperation::Disable,
            ),
            Self::PausedToTombstoned => (
                DefinitionLifecycleState::Paused,
                DefinitionLifecycleOperation::Tombstone,
            ),
            Self::ActiveToTombstoned => (
                DefinitionLifecycleState::Active,
                DefinitionLifecycleOperation::Tombstone,
            ),
            Self::DisabledToTombstoned => (
                DefinitionLifecycleState::Disabled,
                DefinitionLifecycleOperation::Tombstone,
            ),
            Self::DisabledToActiveIsRefused => (
                DefinitionLifecycleState::Disabled,
                DefinitionLifecycleOperation::ReviseActive,
            ),
            Self::DisabledToPausedIsRefused => (
                DefinitionLifecycleState::Disabled,
                DefinitionLifecycleOperation::RevisePaused,
            ),
            Self::DisabledToDisabledIsRefused => (
                DefinitionLifecycleState::Disabled,
                DefinitionLifecycleOperation::Disable,
            ),
            Self::TombstonedToActiveIsRefused => (
                DefinitionLifecycleState::Tombstoned,
                DefinitionLifecycleOperation::ReviseActive,
            ),
            Self::TombstonedToPausedIsRefused => (
                DefinitionLifecycleState::Tombstoned,
                DefinitionLifecycleOperation::RevisePaused,
            ),
            Self::TombstonedToDisabledIsRefused => (
                DefinitionLifecycleState::Tombstoned,
                DefinitionLifecycleOperation::Disable,
            ),
            Self::TombstonedToTombstonedIsRefused => (
                DefinitionLifecycleState::Tombstoned,
                DefinitionLifecycleOperation::Tombstone,
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DefinitionLifecycleState {
    Absent,
    Paused,
    Active,
    Disabled,
    Tombstoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DefinitionLifecycleOperation {
    CreatePaused,
    CreateActive,
    CreateDisabled,
    RevisePaused,
    ReviseActive,
    Disable,
    Tombstone,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum ExpectedDefinitionLifecycle {
    Committed {
        #[serde(rename = "finalState")]
        final_state: DefinitionLifecycleState,
        revision: u64,
    },
    Rejected {
        code: ErrorCode,
        #[serde(rename = "finalState")]
        final_state: DefinitionLifecycleState,
        revision: Option<u64>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AttemptTerminalVectorSet {
    schema_version: String,
    cases: Vec<AttemptTerminalVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AttemptTerminalVectorCase {
    case_id: String,
    first_state: AttemptLedgerState,
    attempted_state: AttemptLedgerState,
    expected: ExpectedAttemptTerminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AttemptLedgerState {
    Adopted,
    Dispatching,
    Started,
    Observing,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    Ambiguous,
}

impl AttemptLedgerState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Adopted => "adopted",
            Self::Dispatching => "dispatching",
            Self::Started => "started",
            Self::Observing => "observing",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Ambiguous => "ambiguous",
        }
    }

    const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::TimedOut | Self::Ambiguous
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedAttemptTerminal {
    update_committed: bool,
    delete_committed: bool,
    final_state: AttemptLedgerState,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DefinitionValidationVectorSet {
    schema_version: String,
    cases: Vec<DefinitionValidationVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DefinitionValidationVectorCase {
    case_id: String,
    definition: Value,
    expected: ExpectedDefinitionValidation,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum ExpectedDefinitionValidation {
    Accepted {
        #[serde(rename = "normalizedDigest")]
        normalized_digest: String,
    },
    Rejected,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EventReducerVectorSet {
    schema_version: String,
    cases: Vec<EventReducerVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EventReducerVectorCase {
    case_id: String,
    events: Vec<EventEnvelope>,
    duplicate_index: usize,
    expected_state_digest: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OccurrenceFenceVectorSet {
    schema_version: String,
    cases: Vec<OccurrenceFenceVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CalendarScheduleResolutionVectorSet {
    schema_version: String,
    cases: Vec<CalendarScheduleResolutionVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CalendarScheduleResolutionVectorCase {
    case_id: String,
    scenario: CalendarScheduleResolutionScenario,
    rrule: String,
    timezone: String,
    from: String,
    expected: ExpectedCalendarScheduleResolution,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CalendarScheduleResolutionScenario {
    DailySameDay,
    MultipleDailyHours,
    WeeklyWeekday,
    IanaWinterOffset,
    IanaSummerOffset,
    DstSpringGap,
    DstFallFold,
    LeapDayBoundary,
    MonthBoundary,
    YearBoundary,
    LocalTimezoneRefused,
}

impl CalendarScheduleResolutionScenario {
    const COUNT: usize = 11;

    const fn input(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::DailySameDay => ("FREQ=DAILY;BYHOUR=9", "utc", "2026-08-28T08:00:00.000Z"),
            Self::MultipleDailyHours => {
                ("FREQ=DAILY;BYHOUR=9,17", "utc", "2026-08-28T12:00:00.000Z")
            }
            Self::WeeklyWeekday => (
                "FREQ=WEEKLY;BYDAY=MO,WE,FR;BYHOUR=8",
                "utc",
                "2026-08-28T09:00:00.000Z",
            ),
            Self::IanaWinterOffset => (
                "FREQ=DAILY;BYHOUR=9",
                "America/New_York",
                "2026-01-15T13:00:00.000Z",
            ),
            Self::IanaSummerOffset => (
                "FREQ=DAILY;BYHOUR=9",
                "America/New_York",
                "2026-07-15T12:00:00.000Z",
            ),
            Self::DstSpringGap => (
                "FREQ=DAILY;BYHOUR=2",
                "America/New_York",
                "2026-03-07T08:00:00.000Z",
            ),
            Self::DstFallFold => (
                "FREQ=DAILY;BYHOUR=1",
                "America/New_York",
                "2026-11-01T04:00:00.000Z",
            ),
            Self::LeapDayBoundary => ("FREQ=DAILY;BYHOUR=9", "utc", "2028-02-28T10:00:00.000Z"),
            Self::MonthBoundary => ("FREQ=DAILY;BYHOUR=9", "utc", "2026-08-31T10:00:00.000Z"),
            Self::YearBoundary => (
                "FREQ=WEEKLY;BYDAY=FR;BYHOUR=8",
                "utc",
                "2026-12-31T12:00:00.000Z",
            ),
            Self::LocalTimezoneRefused => {
                ("FREQ=DAILY;BYHOUR=9", "local", "2026-08-28T08:00:00.000Z")
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum ExpectedCalendarScheduleResolution {
    Scheduled {
        #[serde(rename = "nextDueAt")]
        next_due_at: String,
    },
    Rejected {
        reason: CalendarScheduleRejection,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CalendarScheduleRejection {
    LocalTimezoneUnresolved,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OccurrenceLeaseRecoveryVectorSet {
    schema_version: String,
    cases: Vec<OccurrenceLeaseRecoveryVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OccurrenceLeaseRecoveryVectorCase {
    case_id: String,
    scenario: OccurrenceLeaseRecoveryScenario,
    now: String,
    initial: InitialOccurrenceLease,
    expected: ExpectedOccurrenceLeaseRecovery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OccurrenceLeaseRecoveryScenario {
    ExpiredBeforeDispatch,
    ExactLeaseDeadline,
    UnexpiredClaim,
    RuntimeOwnedOccurrence,
    ClaimedWithRuntimeEvidence,
}

impl OccurrenceLeaseRecoveryScenario {
    const COUNT: usize = 5;

    const fn input(self) -> (&'static str, LeaseOccurrenceState, &'static str, bool) {
        match self {
            Self::ExpiredBeforeDispatch => (
                "2026-09-01T10:00:00.000Z",
                LeaseOccurrenceState::Claimed,
                "2026-09-01T09:59:59.999Z",
                false,
            ),
            Self::ExactLeaseDeadline => (
                "2026-09-01T10:00:00.000Z",
                LeaseOccurrenceState::Claimed,
                "2026-09-01T10:00:00.000Z",
                false,
            ),
            Self::UnexpiredClaim => (
                "2026-09-01T10:00:00.000Z",
                LeaseOccurrenceState::Claimed,
                "2026-09-01T10:00:00.001Z",
                false,
            ),
            Self::RuntimeOwnedOccurrence => (
                "2026-09-01T10:00:00.000Z",
                LeaseOccurrenceState::Running,
                "2026-09-01T09:59:59.999Z",
                false,
            ),
            Self::ClaimedWithRuntimeEvidence => (
                "2026-09-01T10:00:00.000Z",
                LeaseOccurrenceState::Claimed,
                "2026-09-01T09:59:59.999Z",
                true,
            ),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InitialOccurrenceLease {
    state: LeaseOccurrenceState,
    lease_owner: String,
    lease_expires_at: String,
    running_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LeaseOccurrenceState {
    Claimed,
    Running,
    Failed,
}

impl LeaseOccurrenceState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Claimed => "claimed",
            Self::Running => "running",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedOccurrenceLeaseRecovery {
    recovered_count: usize,
    state: LeaseOccurrenceState,
    lease_owner: Option<String>,
    lease_expires_at: Option<String>,
    failure_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OverlapForbidClaimingVectorSet {
    schema_version: String,
    cases: Vec<OverlapForbidClaimingVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OverlapForbidClaimingVectorCase {
    case_id: String,
    scenario: OverlapForbidClaimingScenario,
    now: String,
    blocker: OverlapBlocker,
    expected: ExpectedOverlapForbidClaim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OverlapForbidClaimingScenario {
    NoOverlap,
    ClaimedOccurrence,
    RunningOccurrence,
    RunningRun,
    SucceededOccurrence,
    FailedOccurrence,
    CancelledOccurrence,
}

impl OverlapForbidClaimingScenario {
    const COUNT: usize = 7;

    const fn blocker(self) -> OverlapBlocker {
        match self {
            Self::NoOverlap => OverlapBlocker::None,
            Self::ClaimedOccurrence => OverlapBlocker::ClaimedOccurrence,
            Self::RunningOccurrence => OverlapBlocker::RunningOccurrence,
            Self::RunningRun => OverlapBlocker::RunningRun,
            Self::SucceededOccurrence => OverlapBlocker::SucceededOccurrence,
            Self::FailedOccurrence => OverlapBlocker::FailedOccurrence,
            Self::CancelledOccurrence => OverlapBlocker::CancelledOccurrence,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OverlapBlocker {
    None,
    ClaimedOccurrence,
    RunningOccurrence,
    RunningRun,
    SucceededOccurrence,
    FailedOccurrence,
    CancelledOccurrence,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedOverlapForbidClaim {
    claimed: bool,
    target_state: OverlapTargetState,
    target_attempt: u8,
    lease_owner: Option<String>,
    lease_expires_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetryBackoffTimingVectorSet {
    schema_version: String,
    cases: Vec<RetryBackoffTimingVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetryBackoffTimingVectorCase {
    case_id: String,
    scenario: RetryBackoffTimingScenario,
    policy: Value,
    run_id: String,
    next_attempt_number: u8,
    observed_at: String,
    expected: ExpectedRetryBackoffTiming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RetryBackoffTimingScenario {
    NoneImmediate,
    FixedFromObservation,
    ExponentialAttemptTwo,
    ExponentialAttemptFour,
    ExponentialOneDayCap,
}

impl RetryBackoffTimingScenario {
    const COUNT: usize = 5;

    fn matches_input(
        self,
        policy: &super::definition::RoutineRetryPolicy,
        next_attempt_number: u8,
    ) -> bool {
        use super::contract::types::BackoffPolicy;

        match self {
            Self::NoneImmediate => {
                policy.backoff_policy == BackoffPolicy::None
                    && policy.backoff_seconds.is_none()
                    && next_attempt_number == 2
            }
            Self::FixedFromObservation => {
                policy.backoff_policy == BackoffPolicy::Fixed
                    && policy.backoff_seconds.is_some()
                    && next_attempt_number == 2
            }
            Self::ExponentialAttemptTwo => {
                policy.backoff_policy == BackoffPolicy::Exponential
                    && policy.backoff_seconds.is_some()
                    && next_attempt_number == 2
            }
            Self::ExponentialAttemptFour => {
                policy.backoff_policy == BackoffPolicy::Exponential
                    && policy.backoff_seconds.is_some()
                    && next_attempt_number == 4
            }
            Self::ExponentialOneDayCap => {
                policy.backoff_policy == BackoffPolicy::Exponential
                    && policy
                        .backoff_seconds
                        .is_some_and(|seconds| seconds > 43_200)
                    && next_attempt_number == 3
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedRetryBackoffTiming {
    delay_seconds: u32,
    minimum_delay_seconds: u32,
    maximum_delay_seconds: u32,
    ceiling_seconds: u32,
    not_before: String,
    deterministic: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetryQuarantineRecoveryVectorSet {
    schema_version: String,
    cases: Vec<RetryQuarantineRecoveryVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetryQuarantineRecoveryVectorCase {
    case_id: String,
    scenario: RetryQuarantineRecoveryScenario,
    exhaustions: Vec<RetryExhaustionInput>,
    #[serde(default)]
    release_at: Option<String>,
    observe_at: String,
    expected: ExpectedRetryQuarantineRecovery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RetryQuarantineRecoveryScenario {
    FirstExhaustion,
    RepeatedExhaustion,
    ExplicitRelease,
    ReleaseWithoutQuarantine,
}

impl RetryQuarantineRecoveryScenario {
    const COUNT: usize = 4;

    fn matches_input(self, exhaustion_count: usize, has_release: bool) -> bool {
        match self {
            Self::FirstExhaustion => exhaustion_count == 1 && !has_release,
            Self::RepeatedExhaustion => exhaustion_count == 2 && !has_release,
            Self::ExplicitRelease => exhaustion_count == 1 && has_release,
            Self::ReleaseWithoutQuarantine => exhaustion_count == 0 && has_release,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetryExhaustionInput {
    at: String,
    failure_class: RetryExhaustionClass,
    reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RetryExhaustionClass {
    TransientDispatch,
    LeaseExpired,
    RuntimeUnavailable,
}

impl RetryExhaustionClass {
    const fn as_str(self) -> &'static str {
        match self {
            Self::TransientDispatch => "transient_dispatch",
            Self::LeaseExpired => "lease_expired",
            Self::RuntimeUnavailable => "runtime_unavailable",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedRetryQuarantineRecovery {
    row_exists: bool,
    consecutive_exhaustions: u32,
    quarantined: bool,
    quarantined_at: Option<String>,
    failure_class: Option<String>,
    reason: Option<String>,
    release_changed: bool,
    planned_count: usize,
    claimed_count: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SchedulerLeadershipFencingVectorSet {
    schema_version: String,
    cases: Vec<SchedulerLeadershipFencingVectorCase>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SchedulerLeadershipProbeResult {
    acquired: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SchedulerLeadershipFencingVectorCase {
    case_id: String,
    scenario: SchedulerLeadershipFencingScenario,
    first_acquired_at: String,
    second_attempt_at: String,
    expected: ExpectedSchedulerLeadershipFencing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SchedulerLeadershipFencingScenario {
    ExclusiveAcquisition,
    RestartAdvancesGeneration,
    StaleFenceRejected,
}

impl SchedulerLeadershipFencingScenario {
    const COUNT: usize = 3;
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum ExpectedSchedulerLeadershipFencing {
    SecondAcquisitionRefused {
        #[serde(rename = "firstGeneration")]
        first_generation: i64,
        #[serde(rename = "firstFenceCurrent")]
        first_fence_current: bool,
    },
    GenerationAdvanced {
        #[serde(rename = "firstGeneration")]
        first_generation: i64,
        #[serde(rename = "secondGeneration")]
        second_generation: i64,
        #[serde(rename = "firstFenceCurrent")]
        first_fence_current: bool,
        #[serde(rename = "secondFenceCurrent")]
        second_fence_current: bool,
    },
    StaleTickRejected {
        #[serde(rename = "firstGeneration")]
        first_generation: i64,
        #[serde(rename = "secondGeneration")]
        second_generation: i64,
        #[serde(rename = "staleTickRejected")]
        stale_tick_rejected: bool,
        #[serde(rename = "currentTickAccepted")]
        current_tick_accepted: bool,
    },
}

impl ExpectedSchedulerLeadershipFencing {
    fn matches_scenario(&self, scenario: SchedulerLeadershipFencingScenario) -> bool {
        matches!(
            (scenario, self),
            (
                SchedulerLeadershipFencingScenario::ExclusiveAcquisition,
                Self::SecondAcquisitionRefused { .. }
            ) | (
                SchedulerLeadershipFencingScenario::RestartAdvancesGeneration,
                Self::GenerationAdvanced { .. }
            ) | (
                SchedulerLeadershipFencingScenario::StaleFenceRejected,
                Self::StaleTickRejected { .. }
            )
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CancellationTimeoutArbitrationVectorSet {
    schema_version: String,
    cases: Vec<CancellationTimeoutArbitrationVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CancellationTimeoutArbitrationVectorCase {
    case_id: String,
    scenario: CancellationTimeoutArbitrationScenario,
    cancellation_at: String,
    timeout_at: String,
    timeout_observed_at: String,
    expected: ExpectedCancellationTimeoutArbitration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CancellationTimeoutArbitrationScenario {
    CancellationWins,
    TimeoutWins,
}

impl CancellationTimeoutArbitrationScenario {
    const COUNT: usize = 2;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExpectedCancellationOutcome {
    Cancelled,
    CancelPending,
    IllegalTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExpectedCompetingOutcome {
    Deferred,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExpectedCancellationReplayOutcome {
    Cancelled,
    IllegalTransition,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedCancellationTimeoutArbitration {
    cancellation_outcome: ExpectedCancellationOutcome,
    competing_outcome: ExpectedCompetingOutcome,
    replay_outcome: ExpectedCancellationReplayOutcome,
    pre_competing_cancellation_state: String,
    pre_competing_stop_fence_owner: String,
    competing_candidate_observed: bool,
    runtime_stop_count: usize,
    run_status: String,
    occurrence_state: String,
    attempt_state: String,
    cancellation_state: String,
}

impl ExpectedCancellationTimeoutArbitration {
    fn matches_scenario(&self, scenario: CancellationTimeoutArbitrationScenario) -> bool {
        match scenario {
            CancellationTimeoutArbitrationScenario::CancellationWins => {
                self.cancellation_outcome == ExpectedCancellationOutcome::Cancelled
                    && self.competing_outcome == ExpectedCompetingOutcome::Deferred
                    && self.replay_outcome == ExpectedCancellationReplayOutcome::Cancelled
                    && self.pre_competing_cancellation_state == "stopping"
                    && self.pre_competing_stop_fence_owner == "cancellation"
                    && self.competing_candidate_observed
                    && self.run_status == "cancelled"
                    && self.occurrence_state == "cancelled"
                    && self.attempt_state == "cancelled"
                    && self.cancellation_state == "cancelled"
            }
            CancellationTimeoutArbitrationScenario::TimeoutWins => {
                self.cancellation_outcome == ExpectedCancellationOutcome::IllegalTransition
                    && self.competing_outcome == ExpectedCompetingOutcome::TimedOut
                    && self.replay_outcome == ExpectedCancellationReplayOutcome::IllegalTransition
                    && self.pre_competing_cancellation_state == "requested"
                    && self.pre_competing_stop_fence_owner == "none"
                    && self.competing_candidate_observed
                    && self.run_status == "failed"
                    && self.occurrence_state == "failed"
                    && self.attempt_state == "timed_out"
                    && self.cancellation_state == "rejected"
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StartupReconciliationWakeVectorSet {
    schema_version: String,
    cases: Vec<StartupReconciliationWakeVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StartupReconciliationWakeVectorCase {
    case_id: String,
    scenario: StartupReconciliationWakeScenario,
    definition: Value,
    #[serde(default)]
    revised_definition: Option<Value>,
    #[serde(default)]
    changed_at: Option<String>,
    created_at: String,
    observed_at: String,
    expected: ExpectedStartupReconciliationWake,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StartupReconciliationWakeScenario {
    StartupImmediateReconcile,
    DefinitionChangeWake,
}

impl StartupReconciliationWakeScenario {
    const COUNT: usize = 2;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExpectedSchedulerPassTrigger {
    Startup,
    Deadline,
    Wake,
}

impl ExpectedSchedulerPassTrigger {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Deadline => "deadline",
            Self::Wake => "wake",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExpectedWakeOccurrenceState {
    Planned,
    Running,
    RecoveryRequired,
}

impl ExpectedWakeOccurrenceState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Running => "running",
            Self::RecoveryRequired => "recovery_required",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum ExpectedStartupReconciliationWake {
    StartupReconciled {
        #[serde(rename = "productionStartPath")]
        production_start_path: bool,
        #[serde(rename = "systemWaitObserved")]
        system_wait_observed: bool,
        #[serde(rename = "launchCount")]
        launch_count: usize,
        #[serde(rename = "launchedBeforeFirstWait")]
        launched_before_first_wait: bool,
        #[serde(rename = "lastPassTrigger")]
        last_pass_trigger: ExpectedSchedulerPassTrigger,
        #[serde(rename = "occurrenceState")]
        occurrence_state: ExpectedWakeOccurrenceState,
    },
    DefinitionChangeWokeScheduler {
        #[serde(rename = "productionStartPath")]
        production_start_path: bool,
        #[serde(rename = "systemWaitObserved")]
        system_wait_observed: bool,
        #[serde(rename = "actionAccepted")]
        action_accepted: bool,
        #[serde(rename = "wakeObserved")]
        wake_observed: bool,
        #[serde(rename = "launchCount")]
        launch_count: usize,
        #[serde(rename = "finalRevision")]
        final_revision: u64,
        #[serde(rename = "lastPassTrigger")]
        last_pass_trigger: ExpectedSchedulerPassTrigger,
        #[serde(rename = "occurrenceState")]
        occurrence_state: ExpectedWakeOccurrenceState,
    },
}

impl ExpectedStartupReconciliationWake {
    fn matches_scenario(&self, scenario: StartupReconciliationWakeScenario) -> bool {
        matches!(
            (scenario, self),
            (
                StartupReconciliationWakeScenario::StartupImmediateReconcile,
                Self::StartupReconciled { .. }
            ) | (
                StartupReconciliationWakeScenario::DefinitionChangeWake,
                Self::DefinitionChangeWokeScheduler { .. }
            )
        )
    }

    fn is_non_vacuous(&self) -> bool {
        match self {
            Self::StartupReconciled {
                production_start_path,
                system_wait_observed,
                launch_count,
                launched_before_first_wait,
                ..
            } => {
                *production_start_path
                    && *system_wait_observed
                    && *launch_count > 0
                    && *launched_before_first_wait
            }
            Self::DefinitionChangeWokeScheduler {
                production_start_path,
                system_wait_observed,
                action_accepted,
                wake_observed,
                launch_count,
                final_revision,
                ..
            } => {
                *production_start_path
                    && *system_wait_observed
                    && *action_accepted
                    && *wake_observed
                    && *launch_count > 0
                    && *final_revision > 1
            }
        }
    }
}

impl ExpectedSchedulerLeadershipFencing {
    fn generations_are_coherent(&self) -> bool {
        match self {
            Self::SecondAcquisitionRefused {
                first_generation, ..
            } => *first_generation > 0,
            Self::GenerationAdvanced {
                first_generation,
                second_generation,
                ..
            }
            | Self::StaleTickRejected {
                first_generation,
                second_generation,
                ..
            } => *first_generation > 0 && *second_generation > *first_generation,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OverlapTargetState {
    Planned,
    Claimed,
}

impl OverlapTargetState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Claimed => "claimed",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MisfireLatestPlanningVectorSet {
    schema_version: String,
    cases: Vec<MisfireLatestPlanningVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MisfireLatestPlanningVectorCase {
    case_id: String,
    scenario: MisfireLatestPlanningScenario,
    definition: Value,
    created_at: String,
    observed_at: String,
    #[serde(default)]
    existing_scheduled_for: Option<String>,
    expected: ExpectedMisfireLatestPlanning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MisfireLatestPlanningScenario {
    RestartCollapseLatest,
    ExistingFenceReplay,
    ClockRollbackNoOlderFence,
    PausedDefinition,
}

impl MisfireLatestPlanningScenario {
    const COUNT: usize = 4;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExpectedPlanOutcome {
    Planned,
    NotDue,
    AlreadyFenced,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedMisfireLatestPlanning {
    first_outcome: ExpectedPlanOutcome,
    second_outcome: ExpectedPlanOutcome,
    scheduled_slots: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OccurrenceFenceVectorCase {
    case_id: String,
    scenario: OccurrenceFenceScenario,
    first: OccurrenceFenceInput,
    second: OccurrenceFenceInput,
    expected: ExpectedOccurrenceFence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OccurrenceFenceScenario {
    DuplicateSlot,
    DifferentAutomation,
    DifferentSlot,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OccurrenceFenceInput {
    occurrence_id: String,
    automation_id: String,
    scheduled_for: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedOccurrenceFence {
    first_preserved: bool,
    second_committed: bool,
    row_count: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReceiptIntegrityVectorSet {
    schema_version: String,
    cases: Vec<ReceiptIntegrityVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReceiptIntegrityVectorCase {
    case_id: String,
    receipt: Value,
    expected: ExpectedReceiptIntegrity,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum ExpectedReceiptIntegrity {
    Accepted {
        #[serde(rename = "normalizedDigest")]
        normalized_digest: String,
    },
    Rejected,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RruleVocabularyVectorSet {
    schema_version: String,
    cases: Vec<RruleVocabularyVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RruleVocabularyVectorCase {
    case_id: String,
    scenario: RruleVocabularyScenario,
    rrule: String,
    expected: ExpectedRruleVocabulary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RruleVocabularyScenario {
    DailyDefaults,
    DailyHourNormalization,
    WeeklyDefaults,
    WeeklyDayNormalization,
    UnsupportedFrequency,
    UnsupportedKey,
    DailyByDay,
    DuplicateFrequency,
    DuplicateByHour,
    DuplicateByDay,
    OutOfRangeHour,
    DuplicateHour,
    DuplicateWeekday,
    DuplicateWeekdayAlias,
    EmptyHourEntry,
    EmptyWeekdayEntry,
    UnknownWeekday,
    MissingFrequency,
    MalformedPart,
    TrailingSeparator,
    EmptySegment,
    EmptyValue,
}

impl RruleVocabularyScenario {
    const COUNT: usize = 22;

    const fn rule(self) -> &'static str {
        match self {
            Self::DailyDefaults => "FREQ=DAILY",
            Self::DailyHourNormalization => "freq=daily;byhour=17,9",
            Self::WeeklyDefaults => "FREQ=WEEKLY",
            Self::WeeklyDayNormalization => "freq=weekly;byday=wed,MO,fr;byhour=8",
            Self::UnsupportedFrequency => "FREQ=HOURLY",
            Self::UnsupportedKey => "FREQ=DAILY;COUNT=3",
            Self::DailyByDay => "FREQ=DAILY;BYDAY=MO",
            Self::DuplicateFrequency => "FREQ=DAILY;FREQ=WEEKLY",
            Self::DuplicateByHour => "FREQ=DAILY;BYHOUR=9;BYHOUR=17",
            Self::DuplicateByDay => "FREQ=WEEKLY;BYDAY=MO;BYDAY=TU",
            Self::OutOfRangeHour => "FREQ=DAILY;BYHOUR=24",
            Self::DuplicateHour => "FREQ=DAILY;BYHOUR=9,9",
            Self::DuplicateWeekday => "FREQ=WEEKLY;BYDAY=MO,MO",
            Self::DuplicateWeekdayAlias => "FREQ=WEEKLY;BYDAY=MO,MON",
            Self::EmptyHourEntry => "FREQ=DAILY;BYHOUR=9,,17",
            Self::EmptyWeekdayEntry => "FREQ=WEEKLY;BYDAY=MO,,TU",
            Self::UnknownWeekday => "FREQ=WEEKLY;BYDAY=XX",
            Self::MissingFrequency => "BYHOUR=9",
            Self::MalformedPart => "FREQ=DAILY;BYHOUR",
            Self::TrailingSeparator => "FREQ=DAILY;",
            Self::EmptySegment => "FREQ=DAILY;;BYHOUR=9",
            Self::EmptyValue => "FREQ=",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExpectedRruleFrequency {
    Daily,
    Weekly,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum ExpectedRruleVocabulary {
    Accepted {
        frequency: ExpectedRruleFrequency,
        #[serde(rename = "byHour")]
        by_hour: Vec<u8>,
        #[serde(rename = "byDay")]
        by_day: Vec<String>,
    },
    Rejected,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunTerminalVectorSet {
    schema_version: String,
    cases: Vec<RunTerminalVectorCase>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunTerminalVectorCase {
    case_id: String,
    first_status: TerminalRunStatus,
    replay_status: TerminalRunStatus,
    expected: ExpectedRunTerminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TerminalRunStatus {
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
}

impl TerminalRunStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExpectedRunTerminal {
    first_committed: bool,
    replay_committed: bool,
    final_status: TerminalRunStatus,
}

#[cfg(unix)]
const RUNTIME_AUTHORITY_SUITES: &[&str] = &[
    RUNTIME_AUTHORITY_TERMINAL_RECOVERY_SUITE,
    SCOPED_READ_AUTHORITY_SUITE,
    SCOPED_READ_PROCESS_CRASH_RECOVERY_SUITE,
];
#[cfg(not(unix))]
const RUNTIME_AUTHORITY_SUITES: &[&str] = &[RUNTIME_AUTHORITY_TERMINAL_RECOVERY_SUITE];

#[must_use]
pub fn capability() -> TargetCapability {
    TargetCapability {
        schema_version: TARGET_CAPABILITY_SCHEMA_VERSION,
        profiles: vec![
            TargetProfileCapability {
                profile: STRUCTURAL_PROFILE,
                suites: vec![
                    ATTEMPT_TERMINAL_IMMUTABILITY_SUITE,
                    CAPABILITY_NEGOTIATION_SUITE,
                    COMMAND_ADOPTION_IDEMPOTENCY_SUITE,
                    COMMAND_ENVELOPE_OUTCOMES_SUITE,
                    DEFINITION_LIFECYCLE_TRANSITIONS_SUITE,
                    DEFINITION_VALIDATION_SUITE,
                    EVENT_REDUCER_DETERMINISM_SUITE,
                    MISSION_COMMANDS_SUITE,
                    OCCURRENCE_FENCE_UNIQUENESS_SUITE,
                    RECEIPT_INTEGRITY_VALIDATION_SUITE,
                    RRULE_VOCABULARY_SUITE,
                    RUN_TERMINAL_MONOTONICITY_SUITE,
                ],
            },
            TargetProfileCapability {
                profile: SCHEDULER_RELIABILITY_PROFILE,
                suites: vec![
                    CALENDAR_SCHEDULE_RESOLUTION_SUITE,
                    CANCELLATION_TIMEOUT_ARBITRATION_SUITE,
                    COMMAND_STORAGE_LOCK_RECOVERY_SUITE,
                    COMMAND_STORAGE_READONLY_RECOVERY_SUITE,
                    COMMAND_STORAGE_CORRUPTION_RECOVERY_SUITE,
                    COMMAND_TRANSACTION_ROLLBACK_SUITE,
                    LEGACY_IMPORT_SOURCE_PRESERVATION_SUITE,
                    COMMAND_STORAGE_CAPACITY_RECOVERY_SUITE,
                    COMMAND_PROCESS_CRASH_RECOVERY_SUITE,
                    MISFIRE_LATEST_PLANNING_SUITE,
                    OCCURRENCE_LEASE_RECOVERY_SUITE,
                    OVERLAP_FORBID_CLAIMING_SUITE,
                    RETRY_BACKOFF_TIMING_SUITE,
                    RETRY_QUARANTINE_RECOVERY_SUITE,
                    SCHEDULER_LEADERSHIP_FENCING_SUITE,
                    STARTUP_RECONCILIATION_WAKE_SUITE,
                    RESULT_DELIVERY_RECOVERY_SUITE,
                    RESULT_DELIVERY_PROCESS_CRASH_RECOVERY_SUITE,
                    RUN_SETTLEMENT_PROCESS_CRASH_RECOVERY_SUITE,
                    RUN_LAUNCH_PROCESS_CRASH_RECOVERY_SUITE,
                    ATTEMPT_RETRY_PROCESS_CRASH_RECOVERY_SUITE,
                    OCCURRENCE_RECOVERY_PROCESS_CRASH_RECOVERY_SUITE,
                    RUN_CANCELLATION_PROCESS_CRASH_RECOVERY_SUITE,
                    FLAT_CANCELLATION_PROCESS_CRASH_RECOVERY_SUITE,
                    TIMEOUT_ENFORCEMENT_PROCESS_CRASH_RECOVERY_SUITE,
                    HELD_SETTLEMENT_PROCESS_CRASH_RECOVERY_SUITE,
                    AUTOMATIC_RETRY_PROCESS_CRASH_RECOVERY_SUITE,
                    RETRY_TIMEOUT_PROCESS_CRASH_RECOVERY_SUITE,
                    WAITING_RETRY_CANCELLATION_PROCESS_CRASH_RECOVERY_SUITE,
                    RUN_NOW_PROCESS_CRASH_RECOVERY_SUITE,
                    RUN_NOW_ENVELOPE_PROCESS_CRASH_RECOVERY_SUITE,
                    TICK_PROCESS_CRASH_RECOVERY_SUITE,
                    NO_PROCESS_RECEIPT_PROCESS_CRASH_RECOVERY_SUITE,
                    EVENT_FEED_PROCESS_CRASH_RECOVERY_SUITE,
                    CANCELLATION_TIMEOUT_PROCESS_CRASH_RECOVERY_SUITE,
                ],
            },
            TargetProfileCapability {
                profile: RUNTIME_AUTHORITY_PROFILE,
                suites: RUNTIME_AUTHORITY_SUITES.to_vec(),
            },
        ],
    }
}

pub fn evaluate(request: &Value) -> Result<TargetSuiteResult, &'static str> {
    let request: TargetSuiteRequest =
        serde_json::from_value(request.clone()).map_err(|_| "conformance request is invalid")?;
    if request.schema_version != SUITE_REQUEST_SCHEMA_VERSION {
        return Err("conformance suite is unsupported");
    }
    if !request.protocol_artifact.is_object() || !request.subject_artifact.is_object() {
        return Err("conformance request is invalid");
    }

    let all_passed = match (request.profile.as_str(), request.suite_id.as_str()) {
        (STRUCTURAL_PROFILE, ATTEMPT_TERMINAL_IMMUTABILITY_SUITE) => {
            evaluate_attempt_terminal_immutability(&request.vector)?
        }
        (STRUCTURAL_PROFILE, CAPABILITY_NEGOTIATION_SUITE) => {
            evaluate_capability_negotiation(&request.vector)?
        }
        (STRUCTURAL_PROFILE, COMMAND_ADOPTION_IDEMPOTENCY_SUITE) => {
            evaluate_command_adoption_idempotency(&request.vector)?
        }
        (STRUCTURAL_PROFILE, COMMAND_ENVELOPE_OUTCOMES_SUITE) => {
            command_envelope_outcomes::evaluate(&request.vector)?
        }
        (STRUCTURAL_PROFILE, DEFINITION_LIFECYCLE_TRANSITIONS_SUITE) => {
            evaluate_definition_lifecycle_transitions(&request.vector)?
        }
        (STRUCTURAL_PROFILE, DEFINITION_VALIDATION_SUITE) => {
            evaluate_definition_validation(&request.vector)?
        }
        (STRUCTURAL_PROFILE, EVENT_REDUCER_DETERMINISM_SUITE) => {
            evaluate_event_reducer_determinism(&request.vector)?
        }
        (STRUCTURAL_PROFILE, MISSION_COMMANDS_SUITE) => {
            mission_commands::evaluate(&request.vector)?
        }
        (STRUCTURAL_PROFILE, OCCURRENCE_FENCE_UNIQUENESS_SUITE) => {
            evaluate_occurrence_fence_uniqueness(&request.vector)?
        }
        (STRUCTURAL_PROFILE, RECEIPT_INTEGRITY_VALIDATION_SUITE) => {
            evaluate_receipt_integrity_validation(&request.vector)?
        }
        (STRUCTURAL_PROFILE, RRULE_VOCABULARY_SUITE) => evaluate_rrule_vocabulary(&request.vector)?,
        (STRUCTURAL_PROFILE, RUN_TERMINAL_MONOTONICITY_SUITE) => {
            evaluate_run_terminal_monotonicity(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, CALENDAR_SCHEDULE_RESOLUTION_SUITE) => {
            evaluate_calendar_schedule_resolution(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, CANCELLATION_TIMEOUT_ARBITRATION_SUITE) => {
            evaluate_cancellation_timeout_arbitration(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, COMMAND_STORAGE_CAPACITY_RECOVERY_SUITE) => {
            let (passed, observations) =
                command_storage_capacity_recovery::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, COMMAND_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = command_process_crash_recovery::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, RESULT_DELIVERY_RECOVERY_SUITE) => {
            let (passed, observations) = result_delivery_recovery::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, RESULT_DELIVERY_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = result_delivery_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, RUN_SETTLEMENT_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = run_settlement_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, RUN_LAUNCH_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = run_launch_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, ATTEMPT_RETRY_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = attempt_retry_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, OCCURRENCE_RECOVERY_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) =
                occurrence_recovery_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, RUN_CANCELLATION_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = run_cancellation_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, FLAT_CANCELLATION_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) =
                flat_cancellation_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, TIMEOUT_ENFORCEMENT_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) =
                timeout_enforcement_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, HELD_SETTLEMENT_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = held_settlement_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, AUTOMATIC_RETRY_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = automatic_retry_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, RETRY_TIMEOUT_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = retry_timeout_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (
            SCHEDULER_RELIABILITY_PROFILE,
            WAITING_RETRY_CANCELLATION_PROCESS_CRASH_RECOVERY_SUITE,
        ) => {
            let (passed, observations) =
                waiting_retry_cancellation_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, RUN_NOW_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = run_now_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, RUN_NOW_ENVELOPE_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = run_now_envelope_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, TICK_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = tick_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, NO_PROCESS_RECEIPT_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) =
                no_process_receipt_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, EVENT_FEED_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = event_feed_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, CANCELLATION_TIMEOUT_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) =
                cancellation_timeout_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, COMMAND_STORAGE_CORRUPTION_RECOVERY_SUITE) => {
            let (passed, observations) =
                command_storage_corruption_recovery::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, COMMAND_STORAGE_READONLY_RECOVERY_SUITE) => {
            let (passed, observations) =
                command_storage_readonly_recovery::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, COMMAND_STORAGE_LOCK_RECOVERY_SUITE) => {
            command_storage_lock_recovery::evaluate(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, COMMAND_TRANSACTION_ROLLBACK_SUITE) => {
            command_transaction_rollback::evaluate(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, LEGACY_IMPORT_SOURCE_PRESERVATION_SUITE) => {
            let (passed, observations) =
                legacy_import_source_preservation::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            result.evidence.get_or_insert_with(|| json!({}))["caseObservations"] = observations;
            return Ok(result);
        }
        (SCHEDULER_RELIABILITY_PROFILE, MISFIRE_LATEST_PLANNING_SUITE) => {
            evaluate_misfire_latest_planning(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, OCCURRENCE_LEASE_RECOVERY_SUITE) => {
            evaluate_occurrence_lease_recovery(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, OVERLAP_FORBID_CLAIMING_SUITE) => {
            evaluate_overlap_forbid_claiming(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, RETRY_BACKOFF_TIMING_SUITE) => {
            evaluate_retry_backoff_timing(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, RETRY_QUARANTINE_RECOVERY_SUITE) => {
            evaluate_retry_quarantine_recovery(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, SCHEDULER_LEADERSHIP_FENCING_SUITE) => {
            evaluate_scheduler_leadership_fencing(&request.vector)?
        }
        (SCHEDULER_RELIABILITY_PROFILE, STARTUP_RECONCILIATION_WAKE_SUITE) => {
            evaluate_startup_reconciliation_wake(&request.vector)?
        }
        (RUNTIME_AUTHORITY_PROFILE, RUNTIME_AUTHORITY_TERMINAL_RECOVERY_SUITE) => {
            runtime_authority_terminal_recovery::evaluate(&request.vector)?
        }
        #[cfg(unix)]
        (RUNTIME_AUTHORITY_PROFILE, SCOPED_READ_AUTHORITY_SUITE) => {
            let (passed, observations) = scoped_read_authority::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        #[cfg(unix)]
        (RUNTIME_AUTHORITY_PROFILE, SCOPED_READ_PROCESS_CRASH_RECOVERY_SUITE) => {
            let (passed, observations) = scoped_read_process_crash::evaluate(&request.vector)?;
            let mut result = result_for(&request.suite_id, &request.vector, passed)?;
            if let Some(evidence) = result.evidence.as_mut() {
                evidence["observations"] = json!(observations);
            }
            return Ok(result);
        }
        _ => return Err("conformance suite is unsupported"),
    };
    result_for(&request.suite_id, &request.vector, all_passed)
}

fn evaluate_cancellation_timeout_arbitration(vector: &Value) -> Result<bool, &'static str> {
    let vectors: CancellationTimeoutArbitrationVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != CANCELLATION_TIMEOUT_ARBITRATION_VECTOR_SCHEMA_VERSION
        || vectors.cases.len() != CancellationTimeoutArbitrationScenario::COUNT
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    for case in &vectors.cases {
        let cancellation_at =
            canonical_timestamp(&case.cancellation_at).ok_or("conformance vector is invalid")?;
        let timeout_at =
            canonical_timestamp(&case.timeout_at).ok_or("conformance vector is invalid")?;
        let timeout_observed_at = canonical_timestamp(&case.timeout_observed_at)
            .ok_or("conformance vector is invalid")?;
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || cancellation_at >= timeout_at
            || timeout_at >= timeout_observed_at
            || !case.expected.matches_scenario(case.scenario)
            || case.expected.runtime_stop_count != 1
        {
            return Err("conformance vector is invalid");
        }
    }
    if scenarios.len() != CancellationTimeoutArbitrationScenario::COUNT {
        return Err("conformance vector is invalid");
    }

    let mut passed_cases = 0;
    for case in &vectors.cases {
        passed_cases += usize::from(cancellation_timeout_arbitration_case_matches(case)?);
    }
    Ok(passed_cases == vectors.cases.len())
}

struct CancellationRaceRuntime {
    stops: AtomicUsize,
    started: SyncSender<()>,
    release: Mutex<Receiver<()>>,
}

impl crate::api::SessionRuntime for CancellationRaceRuntime {
    fn launch_session(&self, _launch: &crate::api::SessionLaunch) -> anyhow::Result<()> {
        Ok(())
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> anyhow::Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
        let call = self.stops.fetch_add(1, Ordering::SeqCst);
        anyhow::ensure!(call == 0, "duplicate runtime stop");
        self.started
            .send(())
            .map_err(|_| anyhow::anyhow!("cancellation race observer is unavailable"))?;
        self.release
            .lock()
            .map_err(|_| anyhow::anyhow!("cancellation race release mutex is poisoned"))?
            .recv()
            .map_err(|_| anyhow::anyhow!("cancellation race release is unavailable"))
    }
}

struct CancellationRaceFixture {
    _home: tempfile::TempDir,
    store_path: PathBuf,
    run_id: String,
    attempt_id: String,
    session_id: String,
    request: Value,
}

fn cancellation_race_fixture(
    case: &CancellationTimeoutArbitrationVectorCase,
) -> Result<CancellationRaceFixture, &'static str> {
    let home = scheduler_conformance_tempdir()?;
    crate::daemon::ensure_private_coven_home(home.path())
        .map_err(|_| "conformance suite execution failed")?;
    let store_path = home.path().join("coven.sqlite3");
    let conn =
        crate::store::open_store(&store_path).map_err(|_| "conformance suite execution failed")?;
    let definition = super::definition::RoutineDefinition::from_json(&json!({
        "schemaVersion": 1,
        "id": "cancellation-timeout-arbitration",
        "name": "Cancellation timeout arbitration",
        "status": "ACTIVE",
        "rrule": "FREQ=DAILY;BYHOUR=9",
        "timezone": "utc",
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "cwd": "/work/project",
        "prompt": "Wait for cancellation arbitration.",
        "tags": []
    }))
    .map_err(|_| "conformance suite execution failed")?;
    super::store::insert_definition(&conn, &definition)
        .map_err(|_| "conformance suite execution failed")?;
    let cancellation_at =
        canonical_timestamp(&case.cancellation_at).ok_or("conformance vector is invalid")?;
    let run = super::runner::run_routine_now(
        &conn,
        &crate::api::NoopSessionRuntime,
        &definition,
        cancellation_at,
    )
    .map_err(|_| "conformance suite execution failed")?;
    let session_id = run.session_id.ok_or("conformance suite execution failed")?;
    let attempt_id = conn
        .query_row(
            "SELECT id FROM automation_attempts WHERE run_id = ?1",
            [&run.run_id],
            |row| row.get::<_, String>(0),
        )
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute(
        "UPDATE automation_runs SET timeout_at = ?2 WHERE id = ?1",
        params![&run.run_id, &case.timeout_at],
    )
    .map_err(|_| "conformance suite execution failed")?;
    let request = json!({
        "action": "coven.automations.run.cancel.v1",
        "adoptionKey": format!("adopt:cancel:{}", case.case_id),
        "runId": run.run_id,
        "attemptId": attempt_id,
        "runtimeCorrelation": {"sessionId": session_id},
        "scope": "run",
        "reason": "portable cancellation arbitration probe",
        "requestedBy": {"principalId": "conformance:runner"}
    });
    Ok(CancellationRaceFixture {
        _home: home,
        store_path,
        run_id: run.run_id,
        attempt_id,
        session_id,
        request,
    })
}

fn cancellation_execution_outcome(
    execution: &super::cancellation::CancellationExecution,
) -> Option<ExpectedCancellationOutcome> {
    match execution {
        super::cancellation::CancellationExecution::Success(success)
            if success.payload["status"] == "cancelled" =>
        {
            Some(ExpectedCancellationOutcome::Cancelled)
        }
        super::cancellation::CancellationExecution::Rejected(error)
            if error.code() == ErrorCode::CancelPending =>
        {
            Some(ExpectedCancellationOutcome::CancelPending)
        }
        super::cancellation::CancellationExecution::Rejected(error)
            if error.code() == ErrorCode::IllegalTransition =>
        {
            Some(ExpectedCancellationOutcome::IllegalTransition)
        }
        _ => None,
    }
}

fn cancellation_replay_outcome(
    execution: &super::cancellation::CancellationExecution,
) -> Option<ExpectedCancellationReplayOutcome> {
    match execution {
        super::cancellation::CancellationExecution::Success(success)
            if success.replayed && success.payload["status"] == "cancelled" =>
        {
            Some(ExpectedCancellationReplayOutcome::Cancelled)
        }
        super::cancellation::CancellationExecution::Rejected(error)
            if error.code() == ErrorCode::IllegalTransition =>
        {
            Some(ExpectedCancellationReplayOutcome::IllegalTransition)
        }
        _ => None,
    }
}

fn cancellation_pre_competing_state(
    store_path: &Path,
    run_id: &str,
) -> Result<(String, String), &'static str> {
    let conn =
        crate::store::open_store(store_path).map_err(|_| "conformance suite execution failed")?;
    conn.query_row(
        "SELECT c.state, COALESCE(f.owner, 'none')
         FROM automation_cancellations AS c
         LEFT JOIN automation_stop_fences AS f ON f.run_id = c.run_id
         WHERE c.run_id = ?1",
        [run_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )
    .map_err(|_| "conformance suite execution failed")
}

fn cancellation_timeout_arbitration_case_matches(
    case: &CancellationTimeoutArbitrationVectorCase,
) -> Result<bool, &'static str> {
    let fixture = cancellation_race_fixture(case)?;
    let cancellation_at =
        canonical_timestamp(&case.cancellation_at).ok_or("conformance vector is invalid")?;
    let timeout_observed_at =
        canonical_timestamp(&case.timeout_observed_at).ok_or("conformance vector is invalid")?;
    let (started_tx, started_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    let runtime = Arc::new(CancellationRaceRuntime {
        stops: AtomicUsize::new(0),
        started: started_tx,
        release: Mutex::new(release_rx),
    });

    let (
        cancellation_outcome,
        competing_outcome,
        pre_competing_cancellation_state,
        pre_competing_stop_fence_owner,
        competing_candidate_observed,
    ) = match case.scenario {
        CancellationTimeoutArbitrationScenario::CancellationWins => {
            let store_path = fixture.store_path.clone();
            let request = fixture.request.clone();
            let runtime_for_cancellation = Arc::clone(&runtime);
            let cancellation = std::thread::spawn(move || {
                let conn = crate::store::open_store(&store_path)
                    .map_err(|_| "conformance suite execution failed")?;
                super::cancellation::execute_run_cancellation_at_stop_fence(
                    &conn,
                    runtime_for_cancellation.as_ref(),
                    request,
                    cancellation_at,
                    cancellation_at,
                )
                .map_err(|_| "conformance suite execution failed")
            });
            let started = started_rx
                .recv_timeout(SCHEDULER_CONFORMANCE_SYNC_TIMEOUT)
                .is_ok();
            let pre_competing_state = if started {
                cancellation_pre_competing_state(&fixture.store_path, &fixture.run_id)
            } else {
                Err("conformance suite execution failed")
            };
            let timeout_result = if started {
                let conn = crate::store::open_store(&fixture.store_path)
                    .map_err(|_| "conformance suite execution failed")?;
                let mut observed_candidates = 0;
                let result = super::runner::enforce_run_timeouts_with_observer(
                    &conn,
                    runtime.as_ref(),
                    timeout_observed_at,
                    |candidate_run_id| {
                        observed_candidates += usize::from(candidate_run_id == fixture.run_id);
                    },
                )
                .map_err(|_| "conformance suite execution failed");
                result.map(|failures| (failures, observed_candidates))
            } else {
                Err("conformance suite execution failed")
            };
            let _ = release_tx.send(());
            let cancellation_result = cancellation
                .join()
                .map_err(|_| "conformance suite execution failed")??;
            let (timeout_failures, observed_candidates) = timeout_result?;
            let pre_competing_state = pre_competing_state?;
            (
                cancellation_execution_outcome(&cancellation_result),
                timeout_failures
                    .is_empty()
                    .then_some(ExpectedCompetingOutcome::Deferred),
                pre_competing_state.0,
                pre_competing_state.1,
                observed_candidates == 1,
            )
        }
        CancellationTimeoutArbitrationScenario::TimeoutWins => {
            let (reservation_ready_tx, reservation_ready_rx) = sync_channel(1);
            let (reservation_release_tx, reservation_release_rx) = sync_channel(1);
            let cancellation_store_path = fixture.store_path.clone();
            let request = fixture.request.clone();
            let runtime_for_cancellation = Arc::clone(&runtime);
            let cancellation = std::thread::spawn(move || {
                let conn = crate::store::open_store(&cancellation_store_path)
                    .map_err(|_| "conformance suite execution failed")?;
                super::cancellation::execute_run_cancellation_at_stop_fence_with_observer(
                    &conn,
                    runtime_for_cancellation.as_ref(),
                    request,
                    cancellation_at,
                    cancellation_at,
                    Box::new(move || {
                        reservation_ready_tx.send(()).map_err(|_| {
                            "cancellation reservation observer is unavailable".to_string()
                        })?;
                        reservation_release_rx.recv().map_err(|_| {
                            "cancellation reservation release is unavailable".to_string()
                        })
                    }),
                )
                .map_err(|_| "conformance suite execution failed")
            });
            if reservation_ready_rx
                .recv_timeout(SCHEDULER_CONFORMANCE_SYNC_TIMEOUT)
                .is_err()
            {
                let _ = reservation_release_tx.send(());
                let _ = release_tx.send(());
                let _ = cancellation.join();
                return Err("conformance suite execution failed");
            }
            let pre_competing_state =
                match cancellation_pre_competing_state(&fixture.store_path, &fixture.run_id) {
                    Ok(state) => state,
                    Err(error) => {
                        let _ = reservation_release_tx.send(());
                        let _ = release_tx.send(());
                        let _ = cancellation.join();
                        return Err(error);
                    }
                };

            let reconciliation_store_path = fixture.store_path.clone();
            let runtime_for_reconciliation = Arc::clone(&runtime);
            let reconciliation = std::thread::spawn(move || {
                let conn = crate::store::open_store(&reconciliation_store_path)
                    .map_err(|_| "conformance suite execution failed")?;
                super::cancellation::reconcile_expired_cancellations(
                    &conn,
                    runtime_for_reconciliation.as_ref(),
                    timeout_observed_at,
                )
                .map_err(|_| "conformance suite execution failed")
            });
            let started = started_rx
                .recv_timeout(SCHEDULER_CONFORMANCE_SYNC_TIMEOUT)
                .is_ok();
            let _ = reservation_release_tx.send(());
            if !started {
                let _ = release_tx.send(());
                let _ = cancellation.join();
                let _ = reconciliation.join();
                return Err("conformance suite execution failed");
            }
            let cancellation_result = cancellation
                .join()
                .map_err(|_| "conformance suite execution failed")?;
            let _ = release_tx.send(());
            let reconciled = reconciliation
                .join()
                .map_err(|_| "conformance suite execution failed")??;
            let cancellation_result = cancellation_result?;
            (
                cancellation_execution_outcome(&cancellation_result),
                (reconciled == 1).then_some(ExpectedCompetingOutcome::TimedOut),
                pre_competing_state.0,
                pre_competing_state.1,
                reconciled == 1,
            )
        }
    };

    let conn = crate::store::open_store(&fixture.store_path)
        .map_err(|_| "conformance suite execution failed")?;
    let replay = super::cancellation::execute_run_cancellation_at_stop_fence(
        &conn,
        runtime.as_ref(),
        fixture.request,
        cancellation_at,
        cancellation_at,
    )
    .map_err(|_| "conformance suite execution failed")?;
    let lifecycle = conn
        .query_row(
            "SELECT r.status, o.state, a.state, c.state
             FROM automation_runs AS r
             JOIN automation_occurrences AS o ON o.id = r.occurrence_id
             JOIN automation_attempts AS a ON a.id = ?2
             JOIN automation_cancellations AS c ON c.run_id = r.id
             WHERE r.id = ?1 AND r.session_id = ?3",
            params![&fixture.run_id, &fixture.attempt_id, &fixture.session_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .map_err(|_| "conformance suite execution failed")?;

    Ok(
        cancellation_outcome == Some(case.expected.cancellation_outcome)
            && competing_outcome == Some(case.expected.competing_outcome)
            && cancellation_replay_outcome(&replay) == Some(case.expected.replay_outcome)
            && pre_competing_cancellation_state == case.expected.pre_competing_cancellation_state
            && pre_competing_stop_fence_owner == case.expected.pre_competing_stop_fence_owner
            && competing_candidate_observed == case.expected.competing_candidate_observed
            && runtime.stops.load(Ordering::SeqCst) == case.expected.runtime_stop_count
            && lifecycle.0 == case.expected.run_status
            && lifecycle.1 == case.expected.occurrence_state
            && lifecycle.2 == case.expected.attempt_state
            && lifecycle.3 == case.expected.cancellation_state,
    )
}

fn evaluate_attempt_terminal_immutability(vector: &Value) -> Result<bool, &'static str> {
    let vectors: AttemptTerminalVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != ATTEMPT_TERMINAL_VECTOR_SCHEMA_VERSION
        || vectors.cases.is_empty()
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut terminal_states = BTreeSet::new();
    for case in &vectors.cases {
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !case.first_state.is_terminal()
            || case.first_state == case.attempted_state
        {
            return Err("conformance vector is invalid");
        }
        terminal_states.insert(case.first_state);
    }
    if terminal_states.len() != 5 {
        return Err("conformance vector is invalid");
    }

    let conn = Connection::open_in_memory().map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::store::AUTOMATION_DEFINITIONS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::occurrences::AUTOMATION_OCCURRENCES_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::runs::AUTOMATION_RUNS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch("CREATE TABLE sessions (id TEXT PRIMARY KEY NOT NULL);")
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(AUTOMATION_ATTEMPTS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;

    let mut all_passed = true;
    for (index, case) in vectors.cases.iter().enumerate() {
        all_passed &= attempt_terminal_case_matches(&conn, case, index)?;
    }
    Ok(all_passed)
}

fn evaluate_capability_negotiation(vector: &Value) -> Result<bool, &'static str> {
    let vectors: CapabilityVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != CAPABILITY_VECTOR_SCHEMA_VERSION
        || vectors.cases.is_empty()
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    for case in &vectors.cases {
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !case.definition.is_object()
        {
            return Err("conformance vector is invalid");
        }
    }

    Ok(vectors.cases.iter().all(capability_case_matches))
}

fn evaluate_command_adoption_idempotency(vector: &Value) -> Result<bool, &'static str> {
    let vectors: CommandAdoptionVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != COMMAND_ADOPTION_VECTOR_SCHEMA_VERSION
        || vectors.cases.is_empty()
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut adoption_keys = BTreeSet::new();
    for case in &vectors.cases {
        let definition = super::definition::RoutineDefinition::from_json(&case.definition)
            .map_err(|_| "conformance vector is invalid")?;
        let conflicting =
            super::definition::RoutineDefinition::from_json(&case.conflicting_definition)
                .map_err(|_| "conformance vector is invalid")?;
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || AdoptionKey::new(case.adoption_key.clone()).is_err()
            || !adoption_keys.insert(&case.adoption_key)
            || definition.id != conflicting.id
            || definition == conflicting
            || case.expected.first_outcome != CommandAdoptionOutcome::Committed
            || case.expected.exact_replay_outcome != CommandAdoptionOutcome::Replayed
            || case.expected.conflicting_replay_outcome != CommandAdoptionOutcome::Rejected
            || case.expected.conflict_code != ErrorCode::AdoptionReplayMismatch
            || !case.expected.exact_replay_result_preserved
            || !case.expected.exact_replay_event_preserved
            || !case.expected.first_commit_time_preserved
            || !case.expected.original_definition_preserved
            || case.expected.definition_rows != 1
            || case.expected.adoption_rows != 1
            || case.expected.event_rows != 1
        {
            return Err("conformance vector is invalid");
        }
    }

    let mut all_passed = true;
    for case in &vectors.cases {
        all_passed &= command_adoption_case_matches(case)?;
    }
    Ok(all_passed)
}

fn command_adoption_case_matches(case: &CommandAdoptionVectorCase) -> Result<bool, &'static str> {
    let conn = command_conformance_connection()?;
    let first = execute_definition_command(
        &conn,
        &case.adoption_key,
        DefinitionCommand::Create {
            definition: case.definition.clone(),
        },
        "2026-08-30T09:00:00.000Z",
        super::owner_grants::CommandAuthority::OwnerLocal,
    )
    .map_err(|_| "conformance suite execution failed")?;
    let exact_replay = execute_definition_command(
        &conn,
        &case.adoption_key,
        DefinitionCommand::Create {
            definition: case.definition.clone(),
        },
        "2026-08-30T09:01:00.000Z",
        super::owner_grants::CommandAuthority::OwnerLocal,
    )
    .map_err(|_| "conformance suite execution failed")?;
    let conflicting_replay = execute_definition_command(
        &conn,
        &case.adoption_key,
        DefinitionCommand::Create {
            definition: case.conflicting_definition.clone(),
        },
        "2026-08-30T09:02:00.000Z",
        super::owner_grants::CommandAuthority::OwnerLocal,
    )
    .map_err(|_| "conformance suite execution failed")?;

    let definition_rows = table_row_count(&conn, "SELECT COUNT(*) FROM automation_definitions")?;
    let adoption_rows =
        table_row_count(&conn, "SELECT COUNT(*) FROM automation_command_adoptions")?;
    let event_rows = table_row_count(&conn, "SELECT COUNT(*) FROM automation_events")?;
    let expected_definition = super::definition::RoutineDefinition::from_json(&case.definition)
        .map_err(|_| "conformance vector is invalid")?;
    let stored_definition = super::store::get_definition(&conn, &expected_definition.id)
        .map_err(|_| "conformance suite execution failed")?
        .and_then(|stored| {
            serde_json::from_str::<super::definition::RoutineDefinition>(&stored.definition_json)
                .ok()
        });
    let original_definition_preserved = stored_definition
        .as_ref()
        .is_some_and(|stored| stored == &expected_definition);
    Ok(
        command_outcome(first.outcome) == case.expected.first_outcome
            && command_outcome(exact_replay.outcome) == case.expected.exact_replay_outcome
            && command_outcome(conflicting_replay.outcome)
                == case.expected.conflicting_replay_outcome
            && conflicting_replay.error.as_ref().map(|error| error.code())
                == Some(case.expected.conflict_code)
            && (first.result == exact_replay.result) == case.expected.exact_replay_result_preserved
            && (first.event_ref == exact_replay.event_ref)
                == case.expected.exact_replay_event_preserved
            && (exact_replay.replay_first_committed_at.as_deref()
                == Some("2026-08-30T09:00:00.000Z"))
                == case.expected.first_commit_time_preserved
            && original_definition_preserved == case.expected.original_definition_preserved
            && definition_rows == case.expected.definition_rows
            && adoption_rows == case.expected.adoption_rows
            && event_rows == case.expected.event_rows,
    )
}

fn command_conformance_connection() -> Result<Connection, &'static str> {
    let conn = Connection::open_in_memory().map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::store::AUTOMATION_DEFINITIONS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::occurrences::AUTOMATION_OCCURRENCES_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::runs::AUTOMATION_RUNS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch("CREATE TABLE sessions (id TEXT PRIMARY KEY NOT NULL);")
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(AUTOMATION_ATTEMPTS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(AUTOMATION_COMMAND_ADOPTIONS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::contract::events::AUTOMATION_EVENTS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    ensure_global_adoption_key_guards(&conn).map_err(|_| "conformance suite execution failed")?;
    Ok(conn)
}

fn evaluate_definition_lifecycle_transitions(vector: &Value) -> Result<bool, &'static str> {
    let vectors: DefinitionLifecycleVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != DEFINITION_LIFECYCLE_VECTOR_SCHEMA_VERSION
        || vectors.cases.len() != DefinitionLifecycleScenario::COUNT
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    for case in &vectors.cases {
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || case.scenario.input() != (case.initial_state, case.operation)
        {
            return Err("conformance vector is invalid");
        }
    }
    if scenarios.len() != DefinitionLifecycleScenario::COUNT {
        return Err("conformance vector is invalid");
    }

    let mut all_passed = true;
    for case in &vectors.cases {
        all_passed &= definition_lifecycle_case_matches(case)?;
    }
    Ok(all_passed)
}

fn definition_lifecycle_case_matches(
    case: &DefinitionLifecycleVectorCase,
) -> Result<bool, &'static str> {
    let conn = command_conformance_connection()?;
    let automation_id = format!("lifecycle-{}", case.case_id);
    prepare_definition_lifecycle_state(&conn, &automation_id, case.initial_state)?;
    let current_revision = observed_definition_lifecycle(&conn, &automation_id)?.1;
    let response = execute_definition_command(
        &conn,
        &format!("adopt:lifecycle:{}:operation", case.case_id),
        lifecycle_operation_command(&automation_id, case.operation, current_revision),
        "2026-08-30T09:02:00.000Z",
        super::owner_grants::CommandAuthority::OwnerLocal,
    )
    .map_err(|_| "conformance suite execution failed")?;
    let (final_state, revision) = observed_definition_lifecycle(&conn, &automation_id)?;

    Ok(match &case.expected {
        ExpectedDefinitionLifecycle::Committed {
            final_state: expected_state,
            revision: expected_revision,
        } => {
            response.outcome == DefinitionCommandOutcome::Committed
                && response.error.is_none()
                && response.revision == Some(*expected_revision)
                && final_state == *expected_state
                && revision == Some(*expected_revision)
        }
        ExpectedDefinitionLifecycle::Rejected {
            code,
            final_state: expected_state,
            revision: expected_revision,
        } => {
            response.outcome == DefinitionCommandOutcome::Rejected
                && response.error.as_ref().map(|error| error.code()) == Some(*code)
                && response.revision == *expected_revision
                && final_state == *expected_state
                && revision == *expected_revision
        }
    })
}

fn prepare_definition_lifecycle_state(
    conn: &Connection,
    automation_id: &str,
    state: DefinitionLifecycleState,
) -> Result<(), &'static str> {
    if state == DefinitionLifecycleState::Absent {
        return Ok(());
    }
    let initial_status = if state == DefinitionLifecycleState::Active {
        DefinitionLifecycleState::Active
    } else {
        DefinitionLifecycleState::Paused
    };
    let created = execute_definition_command(
        conn,
        &format!("adopt:lifecycle:{automation_id}:create"),
        lifecycle_operation_command(
            automation_id,
            match initial_status {
                DefinitionLifecycleState::Active => DefinitionLifecycleOperation::CreateActive,
                DefinitionLifecycleState::Paused => DefinitionLifecycleOperation::CreatePaused,
                _ => return Err("conformance suite execution failed"),
            },
            None,
        ),
        "2026-08-30T09:00:00.000Z",
        super::owner_grants::CommandAuthority::OwnerLocal,
    )
    .map_err(|_| "conformance suite execution failed")?;
    if created.outcome != DefinitionCommandOutcome::Committed {
        return Err("conformance suite execution failed");
    }

    let setup_operation = match state {
        DefinitionLifecycleState::Disabled => Some(DefinitionLifecycleOperation::Disable),
        DefinitionLifecycleState::Tombstoned => Some(DefinitionLifecycleOperation::Tombstone),
        DefinitionLifecycleState::Paused | DefinitionLifecycleState::Active => None,
        DefinitionLifecycleState::Absent => unreachable!(),
    };
    if let Some(operation) = setup_operation {
        let setup = execute_definition_command(
            conn,
            &format!("adopt:lifecycle:{automation_id}:setup"),
            lifecycle_operation_command(automation_id, operation, Some(1)),
            "2026-08-30T09:01:00.000Z",
            super::owner_grants::CommandAuthority::OwnerLocal,
        )
        .map_err(|_| "conformance suite execution failed")?;
        if setup.outcome != DefinitionCommandOutcome::Committed {
            return Err("conformance suite execution failed");
        }
    }
    Ok(())
}

fn lifecycle_operation_command(
    automation_id: &str,
    operation: DefinitionLifecycleOperation,
    expected_revision: Option<u64>,
) -> DefinitionCommand {
    match operation {
        DefinitionLifecycleOperation::CreatePaused
        | DefinitionLifecycleOperation::CreateActive
        | DefinitionLifecycleOperation::CreateDisabled => DefinitionCommand::Create {
            definition: lifecycle_definition(
                automation_id,
                match operation {
                    DefinitionLifecycleOperation::CreatePaused => "PAUSED",
                    DefinitionLifecycleOperation::CreateActive => "ACTIVE",
                    DefinitionLifecycleOperation::CreateDisabled => "DISABLED",
                    _ => unreachable!(),
                },
            ),
        },
        DefinitionLifecycleOperation::RevisePaused | DefinitionLifecycleOperation::ReviseActive => {
            DefinitionCommand::Revise {
                definition: lifecycle_definition(
                    automation_id,
                    match operation {
                        DefinitionLifecycleOperation::RevisePaused => "PAUSED",
                        DefinitionLifecycleOperation::ReviseActive => "ACTIVE",
                        _ => unreachable!(),
                    },
                ),
                expected_revision,
            }
        }
        DefinitionLifecycleOperation::Disable => DefinitionCommand::Disable {
            automation_id: automation_id.to_owned(),
            expected_revision,
            reason: Some("native lifecycle conformance".to_string()),
        },
        DefinitionLifecycleOperation::Tombstone => DefinitionCommand::Delete {
            automation_id: automation_id.to_owned(),
            expected_revision,
        },
    }
}

fn lifecycle_definition(automation_id: &str, status: &str) -> Value {
    json!({
        "schemaVersion": 1,
        "id": automation_id,
        "name": "Lifecycle conformance",
        "status": status,
        "rrule": "FREQ=DAILY;BYHOUR=9",
        "timezone": "utc",
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "prompt": "Run the native lifecycle conformance probe."
    })
}

fn observed_definition_lifecycle(
    conn: &Connection,
    automation_id: &str,
) -> Result<(DefinitionLifecycleState, Option<u64>), &'static str> {
    let row = conn
        .query_row(
            "SELECT lifecycle_state, revision, tombstoned_at IS NOT NULL
             FROM automation_definitions
             WHERE id = ?1",
            [automation_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|_| "conformance suite execution failed")?;
    let Some((lifecycle_state, revision, tombstoned)) = row else {
        return Ok((DefinitionLifecycleState::Absent, None));
    };
    let revision = u64::try_from(revision).map_err(|_| "conformance suite execution failed")?;
    let state = if tombstoned {
        DefinitionLifecycleState::Tombstoned
    } else {
        match lifecycle_state.as_str() {
            "paused" => DefinitionLifecycleState::Paused,
            "active" => DefinitionLifecycleState::Active,
            "disabled" => DefinitionLifecycleState::Disabled,
            _ => return Err("conformance suite execution failed"),
        }
    };
    Ok((state, Some(revision)))
}

const fn command_outcome(outcome: DefinitionCommandOutcome) -> CommandAdoptionOutcome {
    match outcome {
        DefinitionCommandOutcome::Committed => CommandAdoptionOutcome::Committed,
        DefinitionCommandOutcome::Replayed => CommandAdoptionOutcome::Replayed,
        DefinitionCommandOutcome::Rejected => CommandAdoptionOutcome::Rejected,
    }
}

fn table_row_count(conn: &Connection, query: &str) -> Result<usize, &'static str> {
    conn.query_row(query, [], |row| row.get::<_, i64>(0))
        .map_err(|_| "conformance suite execution failed")
        .and_then(|count| usize::try_from(count).map_err(|_| "conformance suite execution failed"))
}

fn evaluate_definition_validation(vector: &Value) -> Result<bool, &'static str> {
    let vectors: DefinitionValidationVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != DEFINITION_VALIDATION_VECTOR_SCHEMA_VERSION
        || vectors.cases.is_empty()
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    for case in &vectors.cases {
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !case.definition.is_object()
            || matches!(
                &case.expected,
                ExpectedDefinitionValidation::Accepted { normalized_digest }
                    if !valid_sha256_digest(normalized_digest)
            )
        {
            return Err("conformance vector is invalid");
        }
    }

    Ok(vectors.cases.iter().all(definition_case_matches))
}

fn evaluate_event_reducer_determinism(vector: &Value) -> Result<bool, &'static str> {
    let vectors: EventReducerVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != EVENT_REDUCER_VECTOR_SCHEMA_VERSION
        || vectors.cases.is_empty()
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    for case in &vectors.cases {
        let mut event_ids = BTreeSet::new();
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || case.events.is_empty()
            || case.events.len() > MAX_CASES
            || case
                .events
                .iter()
                .any(|event| !event_ids.insert(event.event_id.as_str()))
            || case.duplicate_index >= case.events.len()
            || !valid_sha256_digest(&case.expected_state_digest)
        {
            return Err("conformance vector is invalid");
        }
    }

    let mut all_passed = true;
    for case in &vectors.cases {
        all_passed &= event_reducer_case_matches(case)?;
    }
    Ok(all_passed)
}

fn event_reducer_case_matches(case: &EventReducerVectorCase) -> Result<bool, &'static str> {
    let mut canonical = EventReducer::default();
    for event in &case.events {
        if canonical.apply(event).is_err() {
            return Ok(false);
        }
    }

    let mut duplicated = EventReducer::default();
    for (index, event) in case.events.iter().enumerate() {
        if duplicated.apply(event).is_err()
            || (index == case.duplicate_index && duplicated.apply(event).is_err())
        {
            return Ok(false);
        }
    }

    let canonical_state =
        canonicalize(canonical.state()).map_err(|_| "conformance suite execution failed")?;
    let observed_digest = format!("sha256:{}", sha256_hex(&canonical_state));
    Ok(canonical.state() == duplicated.state() && observed_digest == case.expected_state_digest)
}

fn evaluate_calendar_schedule_resolution(vector: &Value) -> Result<bool, &'static str> {
    let vectors: CalendarScheduleResolutionVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != CALENDAR_SCHEDULE_RESOLUTION_VECTOR_SCHEMA_VERSION
        || vectors.cases.is_empty()
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    for case in &vectors.cases {
        let (rrule, timezone, from) = case.scenario.input();
        let expected_shape_matches = match (&case.scenario, &case.expected) {
            (
                CalendarScheduleResolutionScenario::LocalTimezoneRefused,
                ExpectedCalendarScheduleResolution::Rejected {
                    reason: CalendarScheduleRejection::LocalTimezoneUnresolved,
                },
            ) => true,
            (
                CalendarScheduleResolutionScenario::LocalTimezoneRefused,
                ExpectedCalendarScheduleResolution::Scheduled { .. },
            )
            | (
                _,
                ExpectedCalendarScheduleResolution::Rejected {
                    reason: CalendarScheduleRejection::LocalTimezoneUnresolved,
                },
            ) => false,
            (_, ExpectedCalendarScheduleResolution::Scheduled { next_due_at }) => {
                canonical_timestamp(next_due_at).is_some()
            }
        };
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || case.rrule != rrule
            || case.timezone != timezone
            || case.from != from
            || canonical_timestamp(&case.from).is_none()
            || !expected_shape_matches
        {
            return Err("conformance vector is invalid");
        }
    }
    if scenarios.len() != CalendarScheduleResolutionScenario::COUNT {
        return Err("conformance vector is invalid");
    }

    let mut all_passed = true;
    for case in &vectors.cases {
        all_passed &= calendar_schedule_resolution_case_matches(case)?;
    }
    Ok(all_passed)
}

fn calendar_schedule_resolution_case_matches(
    case: &CalendarScheduleResolutionVectorCase,
) -> Result<bool, &'static str> {
    let definition = super::definition::RoutineDefinition::from_json(&json!({
        "schemaVersion": 1,
        "id": case.case_id,
        "name": "Calendar schedule conformance",
        "status": "ACTIVE",
        "rrule": case.rrule,
        "timezone": case.timezone,
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "prompt": "Run the calendar schedule conformance probe.",
        "tags": []
    }))
    .map_err(|_| "conformance vector is invalid")?;
    let from = canonical_timestamp(&case.from).ok_or("conformance vector is invalid")?;
    let observed = super::schedule::next_due(&definition.rrule, &definition.timezone, from);

    Ok(match (&case.expected, observed) {
        (ExpectedCalendarScheduleResolution::Scheduled { next_due_at }, Ok(Some(observed))) => {
            canonical_timestamp(next_due_at).is_some_and(|expected| expected == observed)
        }
        (
            ExpectedCalendarScheduleResolution::Rejected {
                reason: CalendarScheduleRejection::LocalTimezoneUnresolved,
            },
            Err(error),
        ) => {
            error == "timezone `local` must be resolved to an exact IANA timezone before scheduling"
        }
        _ => false,
    })
}

fn evaluate_occurrence_lease_recovery(vector: &Value) -> Result<bool, &'static str> {
    let vectors: OccurrenceLeaseRecoveryVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != OCCURRENCE_LEASE_RECOVERY_VECTOR_SCHEMA_VERSION
        || vectors.cases.len() != OccurrenceLeaseRecoveryScenario::COUNT
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    for case in &vectors.cases {
        let (now, state, lease_expires_at, running_run) = case.scenario.input();
        let expected_is_coherent = match case.expected.state {
            LeaseOccurrenceState::Failed => {
                case.expected.lease_owner.is_none()
                    && case.expected.lease_expires_at.is_none()
                    && case.expected.failure_reason.as_deref() == Some("lease expired")
            }
            LeaseOccurrenceState::Claimed | LeaseOccurrenceState::Running => {
                case.expected
                    .lease_owner
                    .as_deref()
                    .is_some_and(|owner| !owner.is_empty())
                    && case
                        .expected
                        .lease_expires_at
                        .as_deref()
                        .and_then(canonical_timestamp)
                        .is_some()
                    && case.expected.failure_reason.is_none()
            }
        };
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || case.now != now
            || case.initial.state != state
            || case.initial.lease_owner != "daemon-a"
            || case.initial.lease_expires_at != lease_expires_at
            || case.initial.running_run != running_run
            || canonical_timestamp(&case.now).is_none()
            || canonical_timestamp(&case.initial.lease_expires_at).is_none()
            || case.expected.recovered_count > 1
            || !expected_is_coherent
        {
            return Err("conformance vector is invalid");
        }
    }
    if scenarios.len() != OccurrenceLeaseRecoveryScenario::COUNT {
        return Err("conformance vector is invalid");
    }

    let mut all_passed = true;
    for (case_index, case) in vectors.cases.iter().enumerate() {
        all_passed &= occurrence_lease_recovery_case_matches(case_index, case)?;
    }
    Ok(all_passed)
}

fn occurrence_lease_recovery_case_matches(
    case_index: usize,
    case: &OccurrenceLeaseRecoveryVectorCase,
) -> Result<bool, &'static str> {
    let conn = command_conformance_connection()?;
    let automation_id = format!("lease-conformance-{case_index}");
    let definition = super::definition::RoutineDefinition::from_json(&json!({
        "schemaVersion": 1,
        "id": automation_id,
        "name": "Lease recovery conformance",
        "status": "ACTIVE",
        "rrule": "FREQ=DAILY;BYHOUR=9",
        "timezone": "utc",
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "prompt": "Run the occurrence lease recovery conformance probe.",
        "tags": []
    }))
    .map_err(|_| "conformance suite execution failed")?;
    super::store::insert_definition(&conn, &definition)
        .map_err(|_| "conformance suite execution failed")?;
    let occurrence_id = format!("lease-occurrence-{case_index}");
    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, automation_revision, definition_digest, scheduled_for,
             kind, state, lease_owner, lease_expires_at, attempt, created_at, updated_at)
         SELECT ?1, id, revision, definition_digest, '2026-09-01T09:00:00.000Z',
                'scheduled', ?2, ?3, ?4, 1,
                '2026-09-01T09:00:00.000Z', '2026-09-01T09:00:00.000Z'
         FROM automation_definitions
         WHERE id = ?5",
        rusqlite::params![
            occurrence_id,
            case.initial.state.as_str(),
            case.initial.lease_owner,
            case.initial.lease_expires_at,
            automation_id,
        ],
    )
    .map_err(|_| "conformance suite execution failed")?;
    if case.initial.running_run {
        conn.execute(
            "INSERT INTO automation_runs
                (id, automation_id, occurrence_id, status, started_at, timeout_at)
             VALUES (?1, ?2, ?3, 'running',
                     '2026-09-01T09:30:00.000Z', '2026-09-01T10:30:00.000Z')",
            rusqlite::params![
                format!("lease-run-{case_index}"),
                automation_id,
                occurrence_id,
            ],
        )
        .map_err(|_| "conformance suite execution failed")?;
    }

    let now = canonical_timestamp(&case.now).ok_or("conformance vector is invalid")?;
    let recovered = super::occurrences::recover_expired_leases(&conn, now)
        .map_err(|_| "conformance suite execution failed")?;
    let observed = conn
        .query_row(
            "SELECT state, lease_owner, lease_expires_at, failure_reason
             FROM automation_occurrences
             WHERE id = ?1",
            [&occurrence_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .map_err(|_| "conformance suite execution failed")?;

    Ok(recovered == case.expected.recovered_count
        && observed.0 == case.expected.state.as_str()
        && observed.1 == case.expected.lease_owner
        && observed.2 == case.expected.lease_expires_at
        && observed.3 == case.expected.failure_reason)
}

fn evaluate_overlap_forbid_claiming(vector: &Value) -> Result<bool, &'static str> {
    let vectors: OverlapForbidClaimingVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != OVERLAP_FORBID_CLAIMING_VECTOR_SCHEMA_VERSION
        || vectors.cases.len() != OverlapForbidClaimingScenario::COUNT
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    for case in &vectors.cases {
        let expected_is_coherent = if case.expected.claimed {
            case.expected.target_state == OverlapTargetState::Claimed
                && case.expected.target_attempt == 1
                && case.expected.lease_owner.as_deref() == Some("daemon-a")
                && case
                    .expected
                    .lease_expires_at
                    .as_deref()
                    .and_then(canonical_timestamp)
                    .is_some()
        } else {
            case.expected.target_state == OverlapTargetState::Planned
                && case.expected.target_attempt == 0
                && case.expected.lease_owner.is_none()
                && case.expected.lease_expires_at.is_none()
        };
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || case.now != "2026-09-01T10:00:00.000Z"
            || case.blocker != case.scenario.blocker()
            || canonical_timestamp(&case.now).is_none()
            || !expected_is_coherent
        {
            return Err("conformance vector is invalid");
        }
    }
    if scenarios.len() != OverlapForbidClaimingScenario::COUNT {
        return Err("conformance vector is invalid");
    }

    let mut all_passed = true;
    for (case_index, case) in vectors.cases.iter().enumerate() {
        all_passed &= overlap_forbid_claiming_case_matches(case_index, case)?;
    }
    Ok(all_passed)
}

fn overlap_forbid_claiming_case_matches(
    case_index: usize,
    case: &OverlapForbidClaimingVectorCase,
) -> Result<bool, &'static str> {
    let conn = command_conformance_connection()?;
    conn.execute_batch(super::leadership::AUTOMATION_SCHEDULER_AUTHORITY_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    let automation_id = format!("overlap-conformance-{case_index}");
    let definition = super::definition::RoutineDefinition::from_json(&json!({
        "schemaVersion": 1,
        "id": automation_id,
        "name": "Overlap claim conformance",
        "status": "ACTIVE",
        "rrule": "FREQ=DAILY;BYHOUR=9",
        "timezone": "utc",
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "prompt": "Run the overlap claim conformance probe.",
        "tags": []
    }))
    .map_err(|_| "conformance suite execution failed")?;
    super::store::insert_definition(&conn, &definition)
        .map_err(|_| "conformance suite execution failed")?;
    let target_id = format!("overlap-target-{case_index}");
    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, automation_revision, definition_digest, scheduled_for,
             kind, state, attempt, created_at, updated_at)
         SELECT ?1, id, revision, definition_digest, '2026-09-01T09:00:00.000Z',
                'scheduled', 'planned', 0,
                '2026-09-01T09:00:00.000Z', '2026-09-01T09:00:00.000Z'
         FROM automation_definitions
         WHERE id = ?2",
        rusqlite::params![target_id, automation_id],
    )
    .map_err(|_| "conformance suite execution failed")?;

    match case.blocker {
        OverlapBlocker::None => {}
        OverlapBlocker::RunningRun => {
            conn.execute(
                "INSERT INTO automation_runs
                    (id, automation_id, status, started_at, timeout_at)
                 VALUES (?1, ?2, 'running',
                         '2026-09-01T08:00:00.000Z', '2026-09-01T10:30:00.000Z')",
                rusqlite::params![format!("overlap-run-{case_index}"), automation_id],
            )
            .map_err(|_| "conformance suite execution failed")?;
        }
        blocker => {
            let blocker_id = format!("overlap-blocker-{case_index}");
            let (state, lease_owner, lease_expires_at) = match blocker {
                OverlapBlocker::ClaimedOccurrence => (
                    "claimed",
                    Some("daemon-b"),
                    Some("2026-09-01T12:00:00.000Z"),
                ),
                OverlapBlocker::RunningOccurrence => (
                    "running",
                    Some("daemon-b"),
                    Some("2026-09-01T12:00:00.000Z"),
                ),
                OverlapBlocker::SucceededOccurrence => ("succeeded", None, None),
                OverlapBlocker::FailedOccurrence => ("failed", None, None),
                OverlapBlocker::CancelledOccurrence => ("cancelled", None, None),
                OverlapBlocker::None | OverlapBlocker::RunningRun => unreachable!(),
            };
            conn.execute(
                "INSERT INTO automation_occurrences
                    (id, automation_id, automation_revision, definition_digest, scheduled_for,
                     kind, state, lease_owner, lease_expires_at, attempt, created_at, updated_at)
                 SELECT ?1, id, revision, definition_digest, '2026-09-01T08:00:00.000Z',
                        'scheduled', ?2, ?3, ?4, 1,
                        '2026-09-01T08:00:00.000Z', '2026-09-01T08:00:00.000Z'
                 FROM automation_definitions
                 WHERE id = ?5",
                rusqlite::params![
                    blocker_id,
                    state,
                    lease_owner,
                    lease_expires_at,
                    automation_id,
                ],
            )
            .map_err(|_| "conformance suite execution failed")?;
        }
    }

    let now = canonical_timestamp(&case.now).ok_or("conformance vector is invalid")?;
    let claimed =
        super::occurrences::claim_due_occurrence(&conn, &automation_id, "daemon-a", 60, now)
            .map_err(|_| "conformance suite execution failed")?;
    let observed = conn
        .query_row(
            "SELECT state, attempt, lease_owner, lease_expires_at
             FROM automation_occurrences
             WHERE id = ?1",
            [&target_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u8>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .map_err(|_| "conformance suite execution failed")?;

    Ok(
        claimed.as_deref() == case.expected.claimed.then_some(target_id.as_str())
            && observed.0 == case.expected.target_state.as_str()
            && observed.1 == case.expected.target_attempt
            && observed.2 == case.expected.lease_owner
            && observed.3 == case.expected.lease_expires_at,
    )
}

fn evaluate_retry_backoff_timing(vector: &Value) -> Result<bool, &'static str> {
    let vectors: RetryBackoffTimingVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != RETRY_BACKOFF_TIMING_VECTOR_SCHEMA_VERSION
        || vectors.cases.len() != RetryBackoffTimingScenario::COUNT
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    let mut validated = Vec::with_capacity(vectors.cases.len());
    for (case_index, case) in vectors.cases.iter().enumerate() {
        let definition = super::definition::RoutineDefinition::from_json(&json!({
            "schemaVersion": 1,
            "id": format!("retry-conformance-{case_index}"),
            "name": "Retry backoff timing conformance",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "retry": case.policy,
            "runtime": "coven-code",
            "prompt": "Run the retry backoff timing conformance probe.",
            "tags": []
        }))
        .map_err(|_| "conformance vector is invalid")?;
        let observed_at =
            canonical_timestamp(&case.observed_at).ok_or("conformance vector is invalid")?;
        let expected_not_before = canonical_timestamp(&case.expected.not_before)
            .ok_or("conformance vector is invalid")?;
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || !valid_case_id(&case.run_id)
            || case.next_attempt_number < 2
            || case.next_attempt_number > definition.retry.max_attempts
            || definition.retry.retryable_classes.is_empty()
            || !case
                .scenario
                .matches_input(&definition.retry, case.next_attempt_number)
            || case.expected.minimum_delay_seconds > case.expected.maximum_delay_seconds
            || case.expected.delay_seconds < case.expected.minimum_delay_seconds
            || case.expected.delay_seconds > case.expected.maximum_delay_seconds
            || case.expected.maximum_delay_seconds > 86_400
        {
            return Err("conformance vector is invalid");
        }
        validated.push((definition.retry, observed_at, expected_not_before));
    }
    if scenarios.len() != RetryBackoffTimingScenario::COUNT {
        return Err("conformance vector is invalid");
    }

    let mut passed_cases = 0;
    for (case, (policy, observed_at, expected_not_before)) in vectors.cases.iter().zip(validated) {
        let first = super::runner::retry_backoff_timing(
            &policy,
            &case.run_id,
            case.next_attempt_number,
            observed_at,
        );
        let replay = super::runner::retry_backoff_timing(
            &policy,
            &case.run_id,
            case.next_attempt_number,
            observed_at,
        );
        let deterministic = first == replay;
        passed_cases += usize::from(
            first.delay_seconds == case.expected.delay_seconds
                && first.delay_seconds >= case.expected.minimum_delay_seconds
                && first.delay_seconds <= case.expected.maximum_delay_seconds
                && first.ceiling_seconds == case.expected.ceiling_seconds
                && first.not_before
                    == observed_at
                        + jiff::SignedDuration::from_secs(i64::from(first.delay_seconds))
                && first.not_before == expected_not_before
                && deterministic == case.expected.deterministic,
        );
    }
    Ok(passed_cases == vectors.cases.len())
}

fn evaluate_retry_quarantine_recovery(vector: &Value) -> Result<bool, &'static str> {
    let vectors: RetryQuarantineRecoveryVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != RETRY_QUARANTINE_RECOVERY_VECTOR_SCHEMA_VERSION
        || vectors.cases.len() != RetryQuarantineRecoveryScenario::COUNT
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    let fixture_created_at = canonical_timestamp(RETRY_QUARANTINE_FIXTURE_CREATED_AT)
        .ok_or("conformance vector is invalid")?;
    let expected_observe_at =
        canonical_timestamp(RETRY_QUARANTINE_OBSERVE_AT).ok_or("conformance vector is invalid")?;
    for case in &vectors.cases {
        let observe_at =
            canonical_timestamp(&case.observe_at).ok_or("conformance vector is invalid")?;
        let release_at = match case.release_at.as_deref() {
            Some(value) => Some(canonical_timestamp(value).ok_or("conformance vector is invalid")?),
            None => None,
        };
        let mut previous_at = None;
        for exhaustion in &case.exhaustions {
            let at = canonical_timestamp(&exhaustion.at).ok_or("conformance vector is invalid")?;
            if exhaustion.reason.trim().is_empty()
                || exhaustion.reason.len() > 256
                || previous_at.is_some_and(|previous| at <= previous)
                || at <= fixture_created_at
                || at > observe_at
            {
                return Err("conformance vector is invalid");
            }
            previous_at = Some(at);
        }
        let expected_state_is_coherent = if case.expected.row_exists {
            if case.expected.quarantined {
                case.expected.consecutive_exhaustions > 0
                    && case.expected.quarantined_at.is_some()
                    && case.expected.failure_class.is_some()
                    && case.expected.reason.is_some()
            } else {
                case.expected.consecutive_exhaustions == 0
                    && case.expected.quarantined_at.is_none()
                    && case.expected.failure_class.is_none()
                    && case.expected.reason.is_none()
            }
        } else {
            case.expected.consecutive_exhaustions == 0
                && !case.expected.quarantined
                && case.expected.quarantined_at.is_none()
                && case.expected.failure_class.is_none()
                && case.expected.reason.is_none()
        };
        let repeated_exhaustion_replaces_evidence = match case.scenario {
            RetryQuarantineRecoveryScenario::RepeatedExhaustion => {
                case.exhaustions.windows(2).next().is_some_and(|pair| {
                    pair[0].failure_class != pair[1].failure_class
                        && pair[0].reason != pair[1].reason
                })
            }
            _ => true,
        };
        let expected_scheduler_counts = match case.scenario {
            RetryQuarantineRecoveryScenario::FirstExhaustion
            | RetryQuarantineRecoveryScenario::RepeatedExhaustion => (0, 0),
            RetryQuarantineRecoveryScenario::ExplicitRelease
            | RetryQuarantineRecoveryScenario::ReleaseWithoutQuarantine => (1, 1),
        };
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || observe_at != expected_observe_at
            || !case
                .scenario
                .matches_input(case.exhaustions.len(), release_at.is_some())
            || release_at.is_some_and(|release| {
                release <= fixture_created_at
                    || previous_at.is_some_and(|last_exhaustion| release <= last_exhaustion)
                    || release > observe_at
            })
            || !repeated_exhaustion_replaces_evidence
            || !expected_state_is_coherent
            || case.expected.release_changed
                != (case.scenario == RetryQuarantineRecoveryScenario::ExplicitRelease)
            || (case.expected.planned_count, case.expected.claimed_count)
                != expected_scheduler_counts
        {
            return Err("conformance vector is invalid");
        }
    }
    if scenarios.len() != RetryQuarantineRecoveryScenario::COUNT {
        return Err("conformance vector is invalid");
    }

    let mut passed_cases = 0;
    for (case_index, case) in vectors.cases.iter().enumerate() {
        passed_cases += usize::from(retry_quarantine_recovery_case_matches(case_index, case)?);
    }
    Ok(passed_cases == vectors.cases.len())
}

fn retry_quarantine_recovery_case_matches(
    case_index: usize,
    case: &RetryQuarantineRecoveryVectorCase,
) -> Result<bool, &'static str> {
    let conn = command_conformance_connection()?;
    conn.execute_batch(super::leadership::AUTOMATION_SCHEDULER_AUTHORITY_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    let automation_id = format!("retry-quarantine-{case_index}");
    let definition = super::definition::RoutineDefinition::from_json(&json!({
        "schemaVersion": 1,
        "id": automation_id,
        "name": "Retry quarantine conformance",
        "status": "ACTIVE",
        "rrule": "FREQ=DAILY;BYHOUR=9",
        "timezone": "utc",
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "cwd": "/tmp",
        "prompt": "Run the retry quarantine conformance probe.",
        "tags": []
    }))
    .map_err(|_| "conformance suite execution failed")?;
    super::store::insert_definition(&conn, &definition)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1,
             updated_at = ?1
         WHERE id = ?2",
        params![RETRY_QUARANTINE_FIXTURE_CREATED_AT, &automation_id],
    )
    .map_err(|_| "conformance suite execution failed")?;

    for exhaustion in &case.exhaustions {
        super::runs::record_retry_exhaustion(
            &conn,
            &automation_id,
            exhaustion.failure_class.as_str(),
            &exhaustion.reason,
            canonical_timestamp(&exhaustion.at).ok_or("conformance vector is invalid")?,
        )
        .map_err(|_| "conformance suite execution failed")?;
    }
    let release_changed = match case.release_at.as_deref() {
        Some(release_at) => super::runs::clear_retry_quarantine(
            &conn,
            &automation_id,
            canonical_timestamp(release_at).ok_or("conformance vector is invalid")?,
        )
        .map_err(|_| "conformance suite execution failed")?,
        None => false,
    };
    let quarantined = super::runs::is_retry_quarantined(&conn, &automation_id)
        .map_err(|_| "conformance suite execution failed")?;
    let row = conn
        .query_row(
            "SELECT consecutive_exhaustions, quarantined_at, failure_class, reason
             FROM automation_retry_state
             WHERE automation_id = ?1",
            [&automation_id],
            |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
        .map_err(|_| "conformance suite execution failed")?;
    let observe_at =
        canonical_timestamp(&case.observe_at).ok_or("conformance vector is invalid")?;
    let scheduler_home = tempfile::tempdir().map_err(|_| "conformance suite execution failed")?;
    crate::daemon::ensure_private_coven_home(scheduler_home.path())
        .map_err(|_| "conformance suite execution failed")?;
    let leadership =
        super::leadership::SchedulerLeadership::acquire(scheduler_home.path(), &conn, observe_at)
            .map_err(|_| "conformance suite execution failed")?;
    let tick =
        super::occurrences::tick_with_scheduler_fence(&conn, observe_at, &leadership.fence())
            .map_err(|_| "conformance suite execution failed")?;
    let row_exists = row.is_some();
    let observed = row.unwrap_or((0, None, None, None));

    Ok(row_exists == case.expected.row_exists
        && observed.0 == case.expected.consecutive_exhaustions
        && quarantined == case.expected.quarantined
        && observed.1 == case.expected.quarantined_at
        && observed.2 == case.expected.failure_class
        && observed.3 == case.expected.reason
        && release_changed == case.expected.release_changed
        && tick.planned.len() == case.expected.planned_count
        && tick.claimed.len() == case.expected.claimed_count)
}

fn evaluate_scheduler_leadership_fencing(vector: &Value) -> Result<bool, &'static str> {
    let vectors: SchedulerLeadershipFencingVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != SCHEDULER_LEADERSHIP_FENCING_VECTOR_SCHEMA_VERSION
        || vectors.cases.len() != SchedulerLeadershipFencingScenario::COUNT
    {
        return Err("conformance vector is invalid");
    }

    let first_acquired_at = canonical_timestamp(SCHEDULER_LEADERSHIP_FIRST_AT)
        .ok_or("conformance vector is invalid")?;
    let second_acquired_at = canonical_timestamp(SCHEDULER_LEADERSHIP_SECOND_AT)
        .ok_or("conformance vector is invalid")?;
    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    for case in &vectors.cases {
        let first =
            canonical_timestamp(&case.first_acquired_at).ok_or("conformance vector is invalid")?;
        let second =
            canonical_timestamp(&case.second_attempt_at).ok_or("conformance vector is invalid")?;
        let expected_second = match case.scenario {
            SchedulerLeadershipFencingScenario::ExclusiveAcquisition => first_acquired_at,
            SchedulerLeadershipFencingScenario::RestartAdvancesGeneration
            | SchedulerLeadershipFencingScenario::StaleFenceRejected => second_acquired_at,
        };
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || first != first_acquired_at
            || second != expected_second
            || !case.expected.matches_scenario(case.scenario)
            || !case.expected.generations_are_coherent()
        {
            return Err("conformance vector is invalid");
        }
    }
    if scenarios.len() != SchedulerLeadershipFencingScenario::COUNT {
        return Err("conformance vector is invalid");
    }

    let mut passed_cases = 0;
    for case in &vectors.cases {
        passed_cases += usize::from(scheduler_leadership_fencing_case_matches(case)?);
    }
    Ok(passed_cases == vectors.cases.len())
}

fn scheduler_leadership_fencing_case_matches(
    case: &SchedulerLeadershipFencingVectorCase,
) -> Result<bool, &'static str> {
    let scheduler_home = tempfile::Builder::new()
        .prefix("coven-automations-leadership-")
        .tempdir()
        .map_err(|_| "conformance suite execution failed")?;
    crate::daemon::ensure_private_coven_home(scheduler_home.path())
        .map_err(|_| "conformance suite execution failed")?;
    let store_path = scheduler_home.path().join("coven.sqlite3");
    let conn =
        crate::store::open_store(&store_path).map_err(|_| "conformance suite execution failed")?;
    let first_acquired_at =
        canonical_timestamp(&case.first_acquired_at).ok_or("conformance vector is invalid")?;
    let second_attempt_at =
        canonical_timestamp(&case.second_attempt_at).ok_or("conformance vector is invalid")?;
    let first = super::leadership::SchedulerLeadership::acquire(
        scheduler_home.path(),
        &conn,
        first_acquired_at,
    )
    .map_err(|_| "conformance suite execution failed")?;
    let first_fence = first.fence();

    match &case.expected {
        ExpectedSchedulerLeadershipFencing::SecondAcquisitionRefused {
            first_generation,
            first_fence_current,
        } => {
            let second_refused = !scheduler_leadership_contender_acquired(
                scheduler_home.path(),
                &conn,
                second_attempt_at,
            )?;
            let first_is_current = first_fence
                .is_current(&conn)
                .map_err(|_| "conformance suite execution failed")?;
            Ok(second_refused
                && first_fence.generation() == *first_generation
                && first_is_current == *first_fence_current)
        }
        ExpectedSchedulerLeadershipFencing::GenerationAdvanced {
            first_generation,
            second_generation,
            first_fence_current,
            second_fence_current,
        } => {
            drop(first);
            drop(conn);
            let conn = crate::store::open_store(&store_path)
                .map_err(|_| "conformance suite execution failed")?;
            let second = super::leadership::SchedulerLeadership::acquire(
                scheduler_home.path(),
                &conn,
                second_attempt_at,
            )
            .map_err(|_| "conformance suite execution failed")?;
            let second_fence = second.fence();
            let first_is_current = first_fence
                .is_current(&conn)
                .map_err(|_| "conformance suite execution failed")?;
            let second_is_current = second_fence
                .is_current(&conn)
                .map_err(|_| "conformance suite execution failed")?;
            Ok(first_fence.generation() == *first_generation
                && second_fence.generation() == *second_generation
                && first_is_current == *first_fence_current
                && second_is_current == *second_fence_current)
        }
        ExpectedSchedulerLeadershipFencing::StaleTickRejected {
            first_generation,
            second_generation,
            stale_tick_rejected,
            current_tick_accepted,
        } => {
            drop(first);
            drop(conn);
            let conn = crate::store::open_store(&store_path)
                .map_err(|_| "conformance suite execution failed")?;
            let second = super::leadership::SchedulerLeadership::acquire(
                scheduler_home.path(),
                &conn,
                second_attempt_at,
            )
            .map_err(|_| "conformance suite execution failed")?;
            let second_fence = second.fence();
            let stale_rejected = super::occurrences::tick_with_scheduler_fence(
                &conn,
                second_attempt_at,
                &first_fence,
            )
            .is_err_and(|error| error.to_string() == "automations scheduler fence is stale");
            let current_accepted = super::occurrences::tick_with_scheduler_fence(
                &conn,
                second_attempt_at,
                &second_fence,
            )
            .is_ok();
            Ok(first_fence.generation() == *first_generation
                && second_fence.generation() == *second_generation
                && stale_rejected == *stale_tick_rejected
                && current_accepted == *current_tick_accepted)
        }
    }
}

fn evaluate_startup_reconciliation_wake(vector: &Value) -> Result<bool, &'static str> {
    let vectors: StartupReconciliationWakeVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != STARTUP_RECONCILIATION_WAKE_VECTOR_SCHEMA_VERSION
        || vectors.cases.len() != StartupReconciliationWakeScenario::COUNT
    {
        return Err("conformance vector is invalid");
    }

    let expected_created_at = canonical_timestamp(STARTUP_RECONCILIATION_CREATED_AT)
        .ok_or("conformance vector is invalid")?;
    let expected_observed_at = canonical_timestamp(STARTUP_RECONCILIATION_OBSERVED_AT)
        .ok_or("conformance vector is invalid")?;
    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    for case in &vectors.cases {
        let definition = super::definition::RoutineDefinition::from_json(&case.definition)
            .map_err(|_| "conformance vector is invalid")?;
        let created_at =
            canonical_timestamp(&case.created_at).ok_or("conformance vector is invalid")?;
        let observed_at =
            canonical_timestamp(&case.observed_at).ok_or("conformance vector is invalid")?;
        let changed_at = case.changed_at.as_deref().and_then(canonical_timestamp);
        let valid_definition = match case.scenario {
            StartupReconciliationWakeScenario::StartupImmediateReconcile => {
                definition.status == super::definition::RoutineStatus::Active
                    && case.revised_definition.is_none()
                    && case.changed_at.is_none()
            }
            StartupReconciliationWakeScenario::DefinitionChangeWake => {
                let revised = case
                    .revised_definition
                    .as_ref()
                    .ok_or("conformance vector is invalid")
                    .and_then(|value| {
                        super::definition::RoutineDefinition::from_json(value)
                            .map_err(|_| "conformance vector is invalid")
                    })?;
                definition.status == super::definition::RoutineStatus::Paused
                    && revised.status == super::definition::RoutineStatus::Active
                    && revised.id == definition.id
                    && changed_at.is_some_and(|changed_at| {
                        created_at < changed_at && changed_at < observed_at
                    })
            }
        };
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || created_at != expected_created_at
            || observed_at != expected_observed_at
            || created_at >= observed_at
            || !valid_definition
            || !case.expected.matches_scenario(case.scenario)
            || !case.expected.is_non_vacuous()
        {
            return Err("conformance vector is invalid");
        }
    }
    if scenarios.len() != StartupReconciliationWakeScenario::COUNT {
        return Err("conformance vector is invalid");
    }

    let mut passed_cases = 0;
    for case in &vectors.cases {
        passed_cases += usize::from(startup_reconciliation_wake_case_matches(case)?);
    }
    Ok(passed_cases == vectors.cases.len())
}

struct SchedulerConformanceRuntime {
    first_launch: std::sync::OnceLock<StdInstant>,
    launches: AtomicUsize,
    started: SyncSender<()>,
}

impl SchedulerConformanceRuntime {
    fn record_launch(&self) -> anyhow::Result<()> {
        let _ = self.first_launch.set(StdInstant::now());
        self.launches.fetch_add(1, Ordering::SeqCst);
        match self.started.try_send(()) {
            Ok(()) | Err(std::sync::mpsc::TrySendError::Full(())) => Ok(()),
            Err(std::sync::mpsc::TrySendError::Disconnected(())) => Err(anyhow::anyhow!(
                "scheduler conformance observer is unavailable"
            )),
        }
    }
}

impl crate::api::SessionRuntime for SchedulerConformanceRuntime {
    fn launch_session(&self, _launch: &crate::api::SessionLaunch) -> anyhow::Result<()> {
        Err(anyhow::anyhow!(
            "scheduler conformance requires contained adoption"
        ))
    }

    fn launch_contained_adopted_session(
        &self,
        _launch: &crate::api::SessionLaunch,
        _writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        ownership_established()?;
        self.record_launch()
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> anyhow::Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

struct SchedulerWaitHandshake {
    ready: SyncSender<()>,
    release: Mutex<Receiver<()>>,
    observations: AtomicUsize,
}

impl SchedulerWaitHandshake {
    fn observe(&self) {
        if self.observations.fetch_add(1, Ordering::SeqCst) != 0 {
            return;
        }
        match self.ready.try_send(()) {
            Ok(()) | Err(std::sync::mpsc::TrySendError::Full(())) => {}
            Err(std::sync::mpsc::TrySendError::Disconnected(())) => return,
        }
        let _ = self
            .release
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .recv();
    }
}

struct SchedulerConformanceClock {
    now: UtcTime,
    system: super::daemon_tick::SystemAutomationClock,
    waits: AtomicUsize,
    first_reason: Mutex<Option<super::daemon_tick::WakeReason>>,
    /// Where the scheduler thread got to, for a join that misses its deadline
    /// (#1067 row 11). `pass_ended` is set at the second wait, which returns
    /// shutdown once the wake pass is complete. `shutdown_started` is set at
    /// the scheduler's next clock read, which is the timestamp argument of its
    /// shutdown reconciliation; only store work follows it.
    pass_ended: std::sync::OnceLock<StdInstant>,
    wait_returned: std::sync::OnceLock<StdInstant>,
    shutdown_started: std::sync::OnceLock<StdInstant>,
}

impl super::daemon_tick::AutomationClock for SchedulerConformanceClock {
    fn now_utc(&self) -> UtcTime {
        if self.pass_ended.get().is_some() {
            let _ = self.shutdown_started.set(StdInstant::now());
        }
        self.now
    }

    fn monotonic_now(&self) -> super::daemon_tick::MonotonicInstant {
        super::daemon_tick::AutomationClock::monotonic_now(&self.system)
    }

    fn sleep_until_or_wake(
        &self,
        deadline: super::daemon_tick::MonotonicInstant,
        wake: &super::daemon_tick::AutomationWakeSignal,
        observed_generation: u64,
    ) -> super::daemon_tick::WakeReason {
        if self.waits.fetch_add(1, Ordering::SeqCst) != 0 {
            let _ = self.pass_ended.set(StdInstant::now());
            return super::daemon_tick::WakeReason::Shutdown;
        }
        let reason = super::daemon_tick::AutomationClock::sleep_until_or_wake(
            &self.system,
            deadline,
            wake,
            observed_generation,
        );
        let _ = self.wait_returned.set(StdInstant::now());
        *self
            .first_reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reason);
        reason
    }
}

fn startup_reconciliation_wake_case_matches(
    case: &StartupReconciliationWakeVectorCase,
) -> Result<bool, &'static str> {
    let mut trace = StartupWakeTrace::new(case.scenario);
    let result = startup_reconciliation_wake_case_observed(case, &mut trace);
    if let Some(report) = trace.failure_report(&result) {
        // Preserve libtest's existing stderr capture in the unit target.
        #[cfg(test)]
        eprintln!("{report}");
        #[cfg(not(test))]
        {
            use std::io::Write as _;
            // Reporting must not replace the existing execution error if
            // stderr is unavailable. Only bounded static/numeric data is sent.
            let _ = writeln!(std::io::stderr().lock(), "{report}");
        }
    }
    result
}

fn startup_reconciliation_wake_case_observed(
    case: &StartupReconciliationWakeVectorCase,
    trace: &mut StartupWakeTrace,
) -> Result<bool, &'static str> {
    let scheduler_home =
        trace.operation(StartupWakePhase::TempHome, scheduler_conformance_tempdir)?;
    startup_reconciliation_wake_case_in_home(case, scheduler_home, trace)
}

fn startup_reconciliation_wake_case_in_home(
    case: &StartupReconciliationWakeVectorCase,
    scheduler_home: tempfile::TempDir,
    trace: &mut StartupWakeTrace,
) -> Result<bool, &'static str> {
    // Share bounded observations with the real conformance command. Each
    // wrapper evaluates the original operation exactly once.
    macro_rules! observed {
        ($phase:ident, $operation:expr) => {{
            trace.operation(StartupWakePhase::$phase, || $operation)
        }};
    }
    macro_rules! received {
        ($phase:ident, $operation:expr) => {{
            trace.receive(StartupWakePhase::$phase, || $operation)
        }};
    }
    observed!(
        PrivateHome,
        crate::daemon::ensure_private_coven_home(scheduler_home.path())
    )
    .map_err(|_| "conformance suite execution failed")?;
    let store_path = scheduler_home.path().join("coven.sqlite3");
    let conn = observed!(StoreOpenInitial, crate::store::open_store(&store_path))
        .map_err(|_| "conformance suite execution failed")?;
    let definition = super::definition::RoutineDefinition::from_json(&case.definition)
        .map_err(|_| "conformance vector is invalid")?;
    observed!(
        DefinitionInsert,
        super::store::insert_definition(&conn, &definition)
    )
    .map_err(|_| "conformance suite execution failed")?;
    observed!(
        DefinitionTimeUpdate,
        conn.execute(
            "UPDATE automation_definitions
     SET created_at = ?1, updated_at = ?1
     WHERE id = ?2",
            params![&case.created_at, &definition.id],
        )
    )
    .map_err(|_| "conformance suite execution failed")?;
    drop(conn);

    let (started_tx, started_rx) = sync_channel(4);
    let runtime = Arc::new(SchedulerConformanceRuntime {
        first_launch: std::sync::OnceLock::new(),
        launches: AtomicUsize::new(0),
        started: started_tx,
    });
    let (wait_ready_tx, wait_ready_rx) = sync_channel(1);
    let (wait_release_tx, wait_release_rx) = sync_channel(1);
    let wait_handshake = Arc::new(SchedulerWaitHandshake {
        ready: wait_ready_tx,
        release: Mutex::new(wait_release_rx),
        observations: AtomicUsize::new(0),
    });
    let observed_handshake = Arc::clone(&wait_handshake);
    let clock = Arc::new(SchedulerConformanceClock {
        now: canonical_timestamp(&case.observed_at).ok_or("conformance vector is invalid")?,
        system: super::daemon_tick::SystemAutomationClock::with_wait_observer(Arc::new(
            move || {
                observed_handshake.observe();
            },
        )),
        waits: AtomicUsize::new(0),
        first_reason: Mutex::new(None),
        pass_ended: std::sync::OnceLock::new(),
        wait_returned: std::sync::OnceLock::new(),
        shutdown_started: std::sync::OnceLock::new(),
    });
    let handle = observed!(
        SchedulerStart,
        super::daemon_tick::start_automations_scheduler_with_clock(
            scheduler_home.path(),
            runtime.clone(),
            clock.clone(),
        )
    )
    .map_err(|_| "conformance suite execution failed")?;

    let synchronization_deadline = StdInstant::now() + SCHEDULER_CONFORMANCE_SYNC_TIMEOUT;
    trace.set_deadline(StartupWakePhase::SharedDeadline, synchronization_deadline);
    let system_wait_observed = received!(
        SystemWaitReceive,
        wait_ready_rx
            .recv_timeout(synchronization_deadline.saturating_duration_since(StdInstant::now()))
    )
    .is_ok();
    let launches_before_first_wait = runtime.launches.load(Ordering::SeqCst);
    trace.value(
        StartupWakePhase::LaunchCountBeforeWait,
        launches_before_first_wait as u64,
    );
    let _ = observed!(GateRelease, wait_release_tx.send(()));
    let mut action_accepted = false;
    if case.scenario == StartupReconciliationWakeScenario::DefinitionChangeWake {
        let revised_definition = case
            .revised_definition
            .as_ref()
            .ok_or("conformance vector is invalid")?;
        let body = json!({
            "action": "coven.automations.definition.revise.v1",
            "adoptionKey": "adopt:revise:definition-wake:0001",
            "expectedRevision": 1,
            "definition": revised_definition
        })
        .to_string();
        let changed_at = case
            .changed_at
            .as_deref()
            .ok_or("conformance vector is invalid")?;
        trace.event(StartupWakePhase::Action, StartupWakeOutcome::Begin);
        let response = crate::api::handle_request_with_body_at(
            "POST",
            "/api/v1/actions",
            scheduler_home.path(),
            None,
            Some(&body),
            changed_at,
            &mut |phase| trace.action_phase(phase),
        );
        trace.event(
            StartupWakePhase::Action,
            if response.is_ok() {
                StartupWakeOutcome::Ok
            } else {
                StartupWakeOutcome::Error
            },
        );
        action_accepted = response.as_ref().is_ok_and(|response| {
            if response.status != 200 {
                trace.event(StartupWakePhase::ActionOutcome, StartupWakeOutcome::Non200);
                return false;
            }
            let body = serde_json::from_str::<Value>(&response.body);
            let accepted = body
                .as_ref()
                .ok()
                .and_then(|body| body["accepted"].as_bool())
                == Some(true);
            trace.event(
                StartupWakePhase::ActionOutcome,
                if body.is_err() {
                    StartupWakeOutcome::InvalidBody
                } else if accepted {
                    StartupWakeOutcome::Accepted
                } else {
                    StartupWakeOutcome::NotAccepted
                },
            );
            accepted
        });
        if response.is_err() {
            trace.event(
                StartupWakePhase::ActionOutcome,
                StartupWakeOutcome::TransportError,
            );
        }
        let _ = received!(
            LaunchReceive,
            started_rx.recv_timeout(
                synchronization_deadline.saturating_duration_since(StdInstant::now())
            )
        );
    }
    // Keep the joined scheduler home alive through the final store assertions.
    let finished = finish_startup_reconciliation_scheduler(
        handle,
        scheduler_home,
        synchronization_deadline,
        trace,
        #[cfg(test)]
        || {},
    );
    // Read after the joins: an unjoined thread may still set a marker later,
    // and only what it had reached by then explains the missed deadline.
    trace.marker(
        StartupWakePhase::WaitReturned,
        clock.wait_returned.get().copied(),
    );
    trace.marker(
        StartupWakePhase::FirstLaunch,
        runtime.first_launch.get().copied(),
    );
    trace.marker(
        StartupWakePhase::SchedulerPassEnd,
        clock.pass_ended.get().copied(),
    );
    trace.marker(
        StartupWakePhase::SchedulerShutdownStart,
        clock.shutdown_started.get().copied(),
    );
    let _scheduler_home = finished?;

    let first_wait_reason = *clock
        .first_reason
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let wake_observed = first_wait_reason == Some(super::daemon_tick::WakeReason::Signaled);
    let conn = observed!(StoreOpenFinal, crate::store::open_store(&store_path))
        .map_err(|_| "conformance suite execution failed")?;
    let occurrence_state = observed!(
        OccurrenceQuery,
        conn.query_row(
            "SELECT state
         FROM automation_occurrences
         WHERE automation_id = ?1",
            [&definition.id],
            |row| row.get::<_, String>(0),
        )
        .optional()
    )
    .map_err(|_| "conformance suite execution failed")?;
    let last_pass_trigger = observed!(
        LastPassQuery,
        conn.query_row(
            "SELECT trigger FROM automation_scheduler_last_pass WHERE id = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
    )
    .map_err(|_| "conformance suite execution failed")?;
    let revision = observed!(
        DefinitionReadback,
        super::store::get_definition(&conn, &definition.id)
    )
    .map_err(|_| "conformance suite execution failed")?
    .map(|record| record.revision);
    let launches = runtime.launches.load(Ordering::SeqCst);
    {
        trace.value(
            StartupWakePhase::OccurrencePresent,
            u64::from(occurrence_state.is_some()),
        );
        trace.value(
            StartupWakePhase::LastPassPresent,
            u64::from(last_pass_trigger.is_some()),
        );
        trace.value(
            StartupWakePhase::DefinitionPresent,
            u64::from(revision.is_some()),
        );
        trace.event(StartupWakePhase::Comparison, StartupWakeOutcome::Ok);
    }
    Ok(match &case.expected {
        ExpectedStartupReconciliationWake::StartupReconciled {
            production_start_path,
            system_wait_observed: expected_system_wait,
            launch_count,
            launched_before_first_wait,
            last_pass_trigger: expected_trigger,
            occurrence_state: expected_state,
        } => {
            *production_start_path
                && system_wait_observed == *expected_system_wait
                && launches == *launch_count
                && (launches_before_first_wait > 0) == *launched_before_first_wait
                && last_pass_trigger.as_deref() == Some(expected_trigger.as_str())
                && occurrence_state.as_deref() == Some(expected_state.as_str())
        }
        ExpectedStartupReconciliationWake::DefinitionChangeWokeScheduler {
            production_start_path,
            system_wait_observed: expected_system_wait,
            action_accepted: expected_action_accepted,
            wake_observed: expected_wake_observed,
            launch_count,
            final_revision,
            last_pass_trigger: expected_trigger,
            occurrence_state: expected_state,
        } => {
            *production_start_path
                && system_wait_observed == *expected_system_wait
                && launches_before_first_wait == 0
                && action_accepted == *expected_action_accepted
                && wake_observed == *expected_wake_observed
                && launches == *launch_count
                && revision == Some(*final_revision)
                && last_pass_trigger.as_deref() == Some(expected_trigger.as_str())
                && occurrence_state.as_deref() == Some(expected_state.as_str())
        }
    })
}

fn finish_startup_reconciliation_scheduler(
    mut handle: super::daemon_tick::AutomationSchedulerHandle,
    scheduler_home: tempfile::TempDir,
    synchronization_deadline: StdInstant,
    trace: &mut StartupWakeTrace,
    #[cfg(test)] after_first_failure: impl FnOnce(),
) -> Result<tempfile::TempDir, &'static str> {
    macro_rules! joined {
        ($phase:ident, $operation:expr) => {{
            trace.join(StartupWakePhase::$phase, || $operation)
        }};
    }
    if joined!(
        FirstJoin,
        handle.shutdown_and_join_until(synchronization_deadline)
    )
    .is_err()
    {
        #[cfg(test)]
        after_first_failure();
        let cleanup_deadline = StdInstant::now() + SCHEDULER_CONFORMANCE_SYNC_TIMEOUT;
        trace.set_deadline(StartupWakePhase::CleanupDeadline, cleanup_deadline);
        if joined!(
            CleanupJoin,
            handle.shutdown_and_join_until(cleanup_deadline)
        )
        .is_err()
        {
            trace.event(StartupWakePhase::RetainHome, StartupWakeOutcome::Ok);
            std::mem::forget(handle);
            std::mem::forget(scheduler_home);
        }
        return Err("conformance suite execution failed");
    }

    Ok(scheduler_home)
}

fn scheduler_conformance_tempdir() -> Result<tempfile::TempDir, &'static str> {
    #[cfg(test)]
    {
        tempfile::Builder::new()
            .prefix("coven-automations-conformance-")
            .tempdir()
            .map_err(|_| "conformance suite execution failed")
    }
    #[cfg(not(test))]
    {
        let scratch = std::env::var_os(CONFORMANCE_SCRATCH_ENV)
            .ok_or("conformance suite execution failed")?;
        tempfile::Builder::new()
            .prefix("scheduler-home-")
            .tempdir_in(scratch)
            .map_err(|_| "conformance suite execution failed")
    }
}

/// A scratch folder for one scoped read case. Its name is short because a
/// channel's socket path, beneath it, has to fit in about 100 bytes.
///
/// Names that short repeat, and a folder that is gone does not stop its name
/// from being drawn again. This process must not get a path twice: the store
/// skips schema setup for a path it has already initialized, so the second
/// case there would find no tables and abort (#2367).
#[cfg(unix)]
fn scoped_read_tempdir() -> Result<tempfile::TempDir, &'static str> {
    static USED: std::sync::Mutex<BTreeSet<std::path::PathBuf>> =
        std::sync::Mutex::new(BTreeSet::new());
    #[cfg(test)]
    let scratch = std::path::PathBuf::from("/tmp");
    #[cfg(not(test))]
    let scratch =
        std::env::var_os(CONFORMANCE_SCRATCH_ENV).ok_or("conformance suite execution failed")?;
    loop {
        let root = tempfile::Builder::new()
            .prefix("s")
            .rand_bytes(3)
            .tempdir_in(&scratch)
            .map_err(|_| "conformance suite execution failed")?;
        let unused = USED
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(root.path().to_path_buf());
        if unused {
            return Ok(root);
        }
    }
}

#[cfg(not(test))]
fn scheduler_leadership_contender_acquired(
    scheduler_home: &std::path::Path,
    _conn: &Connection,
    second_attempt_at: UtcTime,
) -> Result<bool, &'static str> {
    let output = std::process::Command::new(
        std::env::current_exe().map_err(|_| "conformance suite execution failed")?,
    )
    .args([
        "automations",
        "conformance",
        "scheduler-leadership-probe",
        "--home",
    ])
    .arg(scheduler_home)
    .args(["--at", &second_attempt_at.millis_z()])
    .output()
    .map_err(|_| "conformance suite execution failed")?;
    if !output.status.success() {
        return Err("conformance suite execution failed");
    }
    let response: SchedulerLeadershipProbeResult =
        serde_json::from_slice(&output.stdout).map_err(|_| "conformance suite execution failed")?;
    Ok(response.acquired)
}

#[cfg(test)]
fn scheduler_leadership_contender_acquired(
    scheduler_home: &std::path::Path,
    conn: &Connection,
    second_attempt_at: UtcTime,
) -> Result<bool, &'static str> {
    match super::leadership::SchedulerLeadership::acquire(scheduler_home, conn, second_attempt_at) {
        Ok(_) => Ok(true),
        Err(error)
            if error
                .to_string()
                .starts_with("automations scheduler leadership is already held for ") =>
        {
            Ok(false)
        }
        Err(_) => Err("conformance suite execution failed"),
    }
}

pub fn scheduler_leadership_probe(
    scheduler_home: &std::path::Path,
    acquired_at: &str,
) -> Result<SchedulerLeadershipProbeResult, &'static str> {
    let acquired_at = canonical_timestamp(acquired_at).ok_or("conformance probe is invalid")?;
    let first_at =
        canonical_timestamp(SCHEDULER_LEADERSHIP_FIRST_AT).ok_or("conformance probe is invalid")?;
    let second_at = canonical_timestamp(SCHEDULER_LEADERSHIP_SECOND_AT)
        .ok_or("conformance probe is invalid")?;
    let canonical_home =
        std::fs::canonicalize(scheduler_home).map_err(|_| "conformance probe is invalid")?;
    let canonical_temp =
        std::fs::canonicalize(std::env::temp_dir()).map_err(|_| "conformance probe is invalid")?;
    let valid_fixture_home = canonical_home.parent() == Some(canonical_temp.as_path())
        && canonical_home
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("coven-automations-leadership-"));
    let store_path = canonical_home.join("coven.sqlite3");
    if (acquired_at != first_at && acquired_at != second_at)
        || !valid_fixture_home
        || !store_path.is_file()
    {
        return Err("conformance probe is invalid");
    }

    let conn = crate::store::open_initialized_store(&store_path)
        .map_err(|_| "conformance probe execution failed")?;
    let acquired = match super::leadership::SchedulerLeadership::acquire(
        &canonical_home,
        &conn,
        acquired_at,
    ) {
        Ok(_) => true,
        Err(error)
            if error
                .to_string()
                .starts_with("automations scheduler leadership is already held for ") =>
        {
            false
        }
        Err(_) => return Err("conformance probe execution failed"),
    };
    Ok(SchedulerLeadershipProbeResult { acquired })
}

fn evaluate_misfire_latest_planning(vector: &Value) -> Result<bool, &'static str> {
    let vectors: MisfireLatestPlanningVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != MISFIRE_LATEST_PLANNING_VECTOR_SCHEMA_VERSION
        || vectors.cases.is_empty()
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    for case in &vectors.cases {
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || !misfire_latest_planning_case_is_valid(case)
        {
            return Err("conformance vector is invalid");
        }
    }
    if scenarios.len() != MisfireLatestPlanningScenario::COUNT {
        return Err("conformance vector is invalid");
    }

    let mut all_passed = true;
    for case in &vectors.cases {
        all_passed &= misfire_latest_planning_case_matches(case)?;
    }
    Ok(all_passed)
}

fn misfire_latest_planning_case_is_valid(case: &MisfireLatestPlanningVectorCase) -> bool {
    let Ok(definition) = super::definition::RoutineDefinition::from_json(&case.definition) else {
        return false;
    };
    let Some(created_at) = canonical_timestamp(&case.created_at) else {
        return false;
    };
    let Some(observed_at) = canonical_timestamp(&case.observed_at) else {
        return false;
    };
    let existing = match case.existing_scheduled_for.as_deref() {
        Some(value) => {
            let Some(timestamp) = canonical_timestamp(value) else {
                return false;
            };
            Some(timestamp)
        }
        None => None,
    };
    let scheduled_slots = case
        .expected
        .scheduled_slots
        .iter()
        .map(|slot| canonical_timestamp(slot))
        .collect::<Option<Vec<_>>>();
    let Some(scheduled_slots) = scheduled_slots else {
        return false;
    };
    if scheduled_slots.windows(2).any(|slots| slots[0] >= slots[1])
        || definition.rrule != "FREQ=DAILY;BYHOUR=9"
        || definition.timezone != super::definition::RoutineTimezone::Utc
        || definition.misfire != super::definition::RoutineMisfire::Latest
        || definition.overlap != super::definition::RoutineOverlap::Forbid
    {
        return false;
    }

    let first_due = scheduled_after(&definition, created_at);
    let second_due = first_due.and_then(|slot| scheduled_after(&definition, slot));
    let latest_due = latest_scheduled_at_or_before(&definition, created_at, observed_at);
    let next_after_observation = scheduled_after(&definition, observed_at);

    match case.scenario {
        MisfireLatestPlanningScenario::RestartCollapseLatest => {
            definition.status == super::definition::RoutineStatus::Active
                && created_at < observed_at
                && second_due.is_some_and(|slot| slot <= observed_at)
                && existing.is_none()
                && case.expected.first_outcome == ExpectedPlanOutcome::Planned
                && case.expected.second_outcome == ExpectedPlanOutcome::AlreadyFenced
                && scheduled_slots.len() == 1
        }
        MisfireLatestPlanningScenario::ExistingFenceReplay => {
            definition.status == super::definition::RoutineStatus::Active
                && created_at < observed_at
                && existing.is_some_and(|slot| {
                    latest_due == Some(slot) && scheduled_slots.as_slice() == [slot]
                })
                && case.expected.first_outcome == ExpectedPlanOutcome::AlreadyFenced
                && case.expected.second_outcome == ExpectedPlanOutcome::AlreadyFenced
        }
        MisfireLatestPlanningScenario::ClockRollbackNoOlderFence => {
            definition.status == super::definition::RoutineStatus::Active
                && created_at < observed_at
                && first_due.is_some_and(|slot| slot <= observed_at)
                && existing.is_some_and(|slot| {
                    next_after_observation == Some(slot) && scheduled_slots.as_slice() == [slot]
                })
                && case.expected.first_outcome == ExpectedPlanOutcome::NotDue
                && case.expected.second_outcome == ExpectedPlanOutcome::NotDue
        }
        MisfireLatestPlanningScenario::PausedDefinition => {
            definition.status == super::definition::RoutineStatus::Paused
                && created_at < observed_at
                && first_due.is_some_and(|slot| slot <= observed_at)
                && existing.is_none()
                && case.expected.first_outcome == ExpectedPlanOutcome::NotDue
                && case.expected.second_outcome == ExpectedPlanOutcome::NotDue
                && scheduled_slots.is_empty()
        }
    }
}

fn scheduled_after(
    definition: &super::definition::RoutineDefinition,
    instant: UtcTime,
) -> Option<UtcTime> {
    super::schedule::next_due(&definition.rrule, &definition.timezone, instant)
        .ok()
        .flatten()
}

fn latest_scheduled_at_or_before(
    definition: &super::definition::RoutineDefinition,
    created_at: UtcTime,
    observed_at: UtcTime,
) -> Option<UtcTime> {
    let bounded_start = observed_at.checked_sub(jiff::SignedDuration::from_hours(15 * 24))?;
    let mut cursor = created_at.max(bounded_start);
    let mut latest = None;

    for _ in 0..=16 {
        let next = scheduled_after(definition, cursor)?;
        if next > observed_at {
            return latest;
        }
        latest = Some(next);
        cursor = next;
    }

    None
}

fn misfire_latest_planning_case_matches(
    case: &MisfireLatestPlanningVectorCase,
) -> Result<bool, &'static str> {
    let definition = super::definition::RoutineDefinition::from_json(&case.definition)
        .map_err(|_| "conformance vector is invalid")?;
    let created_at =
        canonical_timestamp(&case.created_at).ok_or("conformance vector is invalid")?;
    let observed_at =
        canonical_timestamp(&case.observed_at).ok_or("conformance vector is invalid")?;
    let conn = Connection::open_in_memory().map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::store::AUTOMATION_DEFINITIONS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::occurrences::AUTOMATION_OCCURRENCES_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    let record = super::store::insert_definition(&conn, &definition)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?2, updated_at = ?2
         WHERE id = ?1",
        params![definition.id, case.created_at],
    )
    .map_err(|_| "conformance suite execution failed")?;

    if let Some(existing) = case.existing_scheduled_for.as_deref() {
        let scheduled_at = canonical_timestamp(existing).ok_or("conformance vector is invalid")?;
        conn.execute(
            "INSERT INTO automation_occurrences
                (id, automation_id, automation_revision, definition_digest, scheduled_for, kind,
                 state, attempt, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'scheduled', 'planned', 0, ?6, ?6)",
            params![
                format!("{}-{}", definition.id, scheduled_at.timestamp_millis()),
                definition.id,
                i64::try_from(record.revision).map_err(|_| "conformance suite execution failed")?,
                record
                    .definition_digest
                    .as_deref()
                    .ok_or("conformance suite execution failed")?,
                existing,
                case.created_at,
            ],
        )
        .map_err(|_| "conformance suite execution failed")?;
    }

    let first =
        super::occurrences::plan_latest_due_occurrence(&conn, &definition, created_at, observed_at)
            .map_err(|_| "conformance suite execution failed")?;
    let second =
        super::occurrences::plan_latest_due_occurrence(&conn, &definition, created_at, observed_at)
            .map_err(|_| "conformance suite execution failed")?;
    let scheduled_slots = conn
        .prepare(
            "SELECT scheduled_for
             FROM automation_occurrences
             WHERE automation_id = ?1
             ORDER BY scheduled_for ASC",
        )
        .map_err(|_| "conformance suite execution failed")?
        .query_map([&definition.id], |row| row.get::<_, String>(0))
        .map_err(|_| "conformance suite execution failed")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "conformance suite execution failed")?;

    Ok(plan_outcome_matches(&first, case.expected.first_outcome)
        && plan_outcome_matches(&second, case.expected.second_outcome)
        && scheduled_slots == case.expected.scheduled_slots)
}

fn plan_outcome_matches(
    observed: &super::occurrences::PlanOutcome,
    expected: ExpectedPlanOutcome,
) -> bool {
    matches!(
        (observed, expected),
        (
            super::occurrences::PlanOutcome::Planned(_),
            ExpectedPlanOutcome::Planned
        ) | (
            super::occurrences::PlanOutcome::NotDue,
            ExpectedPlanOutcome::NotDue
        ) | (
            super::occurrences::PlanOutcome::AlreadyFenced,
            ExpectedPlanOutcome::AlreadyFenced
        )
    )
}

fn canonical_timestamp(value: &str) -> Option<UtcTime> {
    crate::timestamp::parse_rfc3339(value)
        .ok()
        .filter(|timestamp| timestamp.millis_z() == value)
}

fn evaluate_occurrence_fence_uniqueness(vector: &Value) -> Result<bool, &'static str> {
    let vectors: OccurrenceFenceVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != OCCURRENCE_FENCE_VECTOR_SCHEMA_VERSION
        || vectors.cases.is_empty()
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut occurrence_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    for case in &vectors.cases {
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || !valid_occurrence_fence_input(&case.first)
            || !valid_occurrence_fence_input(&case.second)
            || !occurrence_ids.insert(&case.first.occurrence_id)
            || !occurrence_ids.insert(&case.second.occurrence_id)
            || !occurrence_fence_scenario_matches(case)
            || !(1..=2).contains(&case.expected.row_count)
        {
            return Err("conformance vector is invalid");
        }
    }
    if scenarios.len() != 3 {
        return Err("conformance vector is invalid");
    }

    let mut all_passed = true;
    for case in &vectors.cases {
        all_passed &= occurrence_fence_case_matches(case)?;
    }
    Ok(all_passed)
}

fn valid_occurrence_fence_input(input: &OccurrenceFenceInput) -> bool {
    OccurrenceId::new(input.occurrence_id.clone()).is_ok()
        && AutomationId::new(input.automation_id.clone()).is_ok()
        && crate::timestamp::parse_rfc3339(&input.scheduled_for)
            .is_ok_and(|timestamp| timestamp.millis_z() == input.scheduled_for)
}

fn occurrence_fence_scenario_matches(case: &OccurrenceFenceVectorCase) -> bool {
    let same_automation = case.first.automation_id == case.second.automation_id;
    let same_slot = case.first.scheduled_for == case.second.scheduled_for;
    match case.scenario {
        OccurrenceFenceScenario::DuplicateSlot => same_automation && same_slot,
        OccurrenceFenceScenario::DifferentAutomation => !same_automation && same_slot,
        OccurrenceFenceScenario::DifferentSlot => same_automation && !same_slot,
    }
}

fn occurrence_fence_case_matches(case: &OccurrenceFenceVectorCase) -> Result<bool, &'static str> {
    let conn = Connection::open_in_memory().map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::store::AUTOMATION_DEFINITIONS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::occurrences::AUTOMATION_OCCURRENCES_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    let recorded_at = "1970-01-01T00:00:00.000Z";
    let insert = |input: &OccurrenceFenceInput| {
        conn.execute(
            "INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![
                input.occurrence_id,
                input.automation_id,
                input.scheduled_for,
                recorded_at
            ],
        )
    };

    insert(&case.first).map_err(|_| "conformance suite execution failed")?;
    let second_committed = insert(&case.second).is_ok();
    let row_count = conn
        .query_row("SELECT COUNT(*) FROM automation_occurrences", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|_| "conformance suite execution failed")
        .and_then(|count| {
            usize::try_from(count).map_err(|_| "conformance suite execution failed")
        })?;
    let first_preserved: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM automation_occurrences WHERE id = ?1)",
            [&case.first.occurrence_id],
            |row| row.get(0),
        )
        .map_err(|_| "conformance suite execution failed")?;

    Ok(first_preserved == case.expected.first_preserved
        && second_committed == case.expected.second_committed
        && row_count == case.expected.row_count)
}

fn evaluate_run_terminal_monotonicity(vector: &Value) -> Result<bool, &'static str> {
    let (executed_cases, passed_cases) = evaluate_run_terminal_monotonicity_case_counts(vector)?;
    Ok(passed_cases == executed_cases)
}

pub(super) fn evaluate_run_terminal_monotonicity_case_counts(
    vector: &Value,
) -> Result<(usize, usize), &'static str> {
    let vectors: RunTerminalVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != RUN_TERMINAL_VECTOR_SCHEMA_VERSION
        || vectors.cases.is_empty()
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    for case in &vectors.cases {
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || case.first_status == case.replay_status
        {
            return Err("conformance vector is invalid");
        }
    }

    let conn = Connection::open_in_memory().map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::store::AUTOMATION_DEFINITIONS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::occurrences::AUTOMATION_OCCURRENCES_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    conn.execute_batch(super::runs::AUTOMATION_RUNS_SCHEMA_SQL)
        .map_err(|_| "conformance suite execution failed")?;
    let now = UtcTime::from_timestamp(0, 0).ok_or("conformance suite execution failed")?;

    let mut passed_cases = 0;
    for (index, case) in vectors.cases.iter().enumerate() {
        passed_cases += usize::from(run_terminal_case_matches(&conn, case, index, now)?);
    }
    Ok((vectors.cases.len(), passed_cases))
}

fn run_terminal_case_matches(
    conn: &Connection,
    case: &RunTerminalVectorCase,
    index: usize,
    now: UtcTime,
) -> Result<bool, &'static str> {
    let run_id = format!("conformance-run-{index}");
    record_run_start(
        conn,
        &run_id,
        RunStart {
            automation_id: "conformance-automation",
            occurrence_id: None,
            authority_profile: None,
            session_id: None,
            familiar_id: None,
            runtime: "coven-code",
            timeout_at: now + jiff::SignedDuration::from_mins(30),
        },
        now,
    )
    .map_err(|_| "conformance suite execution failed")?;
    let first_committed = record_run_finish(
        conn,
        &run_id,
        RunFinish {
            status: case.first_status.as_str(),
            exit_code: None,
            session_id: None,
            log_json: None,
            output_commit: None,
        },
        now,
    )
    .map_err(|_| "conformance suite execution failed")?;
    let replay_committed = record_run_finish(
        conn,
        &run_id,
        RunFinish {
            status: case.replay_status.as_str(),
            exit_code: None,
            session_id: None,
            log_json: None,
            output_commit: None,
        },
        now + jiff::SignedDuration::from_secs(1),
    )
    .map_err(|_| "conformance suite execution failed")?;
    let final_status = conn
        .query_row(
            "SELECT status FROM automation_runs WHERE id = ?1",
            [&run_id],
            |row| row.get::<_, String>(0),
        )
        .map_err(|_| "conformance suite execution failed")?;

    Ok(first_committed == case.expected.first_committed
        && replay_committed == case.expected.replay_committed
        && final_status == case.expected.final_status.as_str())
}

fn attempt_terminal_case_matches(
    conn: &Connection,
    case: &AttemptTerminalVectorCase,
    index: usize,
) -> Result<bool, &'static str> {
    let automation_id = format!("conformance-attempt-automation-{index}");
    let occurrence_id = format!("conformance-attempt-occurrence-{index}");
    let run_id = format!("conformance-attempt-run-{index}");
    let attempt_id = format!("conformance-attempt-{index}");
    let adoption_key = format!("{run_id}:1");
    let opened_at = "1970-01-01T00:00:00.000Z";
    let settled_at = "1970-01-01T00:00:01.000Z";

    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, scheduled_for, state, attempt, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'failed', 1, ?3, ?4)",
        params![occurrence_id, automation_id, opened_at, settled_at],
    )
    .map_err(|_| "conformance suite execution failed")?;
    conn.execute(
        "INSERT INTO automation_runs
            (id, automation_id, occurrence_id, runtime, status, started_at, finished_at)
         VALUES (?1, ?2, ?3, 'coven-code', 'failed', ?4, ?5)",
        params![run_id, automation_id, occurrence_id, opened_at, settled_at],
    )
    .map_err(|_| "conformance suite execution failed")?;
    conn.execute(
        "INSERT INTO automation_attempts (
            id, run_id, occurrence_id, attempt_number, adoption_key,
            occurrence_fence_generation, dispatch_generation, state,
            retry_classification, not_before, opened_at, settled_at
         ) VALUES (?1, ?2, ?3, 1, ?4, 1, 1, ?5, 'initial', ?6, ?6, ?7)",
        params![
            attempt_id,
            run_id,
            occurrence_id,
            adoption_key,
            case.first_state.as_str(),
            opened_at,
            settled_at
        ],
    )
    .map_err(|_| "conformance suite execution failed")?;

    let update_committed = conn
        .execute(
            "UPDATE automation_attempts
             SET state = ?2, state_reason = 'conformance mutation', settled_at = ?3
             WHERE id = ?1",
            params![attempt_id, case.attempted_state.as_str(), opened_at],
        )
        .is_ok();
    let delete_committed = conn
        .execute(
            "DELETE FROM automation_attempts WHERE id = ?1",
            [&attempt_id],
        )
        .is_ok();
    let final_state = conn
        .query_row(
            "SELECT state FROM automation_attempts WHERE id = ?1",
            [&attempt_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| "conformance suite execution failed")?;

    Ok(update_committed == case.expected.update_committed
        && delete_committed == case.expected.delete_committed
        && final_state.as_deref() == Some(case.expected.final_state.as_str()))
}

fn result_for(
    suite_id: &str,
    vector: &Value,
    all_passed: bool,
) -> Result<TargetSuiteResult, &'static str> {
    let evidence = if all_passed {
        let canonical = serde_jcs::to_vec(vector).map_err(|_| "conformance vector is invalid")?;
        let vector_digest: String = Sha256::digest(canonical)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let executed_cases = vector["cases"]
            .as_array()
            .ok_or("conformance vector is invalid")?
            .len();
        Some(json!({
            "executedCases": executed_cases,
            "passedCases": executed_cases,
            "vectorDigest": format!("sha256:{vector_digest}")
        }))
    } else {
        None
    };

    Ok(TargetSuiteResult {
        schema_version: SUITE_RESULT_SCHEMA_VERSION,
        suite_id: suite_id.to_owned(),
        status: if all_passed {
            TargetSuiteStatus::Passed
        } else {
            TargetSuiteStatus::Failed
        },
        evidence,
    })
}

fn capability_case_matches(case: &CapabilityVectorCase) -> bool {
    match (negotiate_definition(&case.definition), &case.expected) {
        (Ok(DefinitionNegotiation::Supported(_)), ExpectedNegotiation::Supported) => true,
        (
            Ok(DefinitionNegotiation::Unsupported(observed)),
            ExpectedNegotiation::Unsupported { variant },
        ) => observed.variant == *variant,
        _ => false,
    }
}

fn definition_case_matches(case: &DefinitionValidationVectorCase) -> bool {
    let parsed = serde_json::from_value::<AutomationDefinition>(case.definition.clone());
    match (&case.expected, parsed) {
        (ExpectedDefinitionValidation::Accepted { normalized_digest }, Ok(definition)) => {
            serde_json::to_value(definition)
                .ok()
                .and_then(|value| canonicalize(&value).ok())
                .map(|canonical| format!("sha256:{}", sha256_hex(&canonical)))
                .is_some_and(|observed| observed == *normalized_digest)
        }
        (ExpectedDefinitionValidation::Rejected, Err(_)) => true,
        _ => false,
    }
}

fn evaluate_receipt_integrity_validation(vector: &Value) -> Result<bool, &'static str> {
    let vectors: ReceiptIntegrityVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != RECEIPT_INTEGRITY_VECTOR_SCHEMA_VERSION
        || vectors.cases.is_empty()
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut has_accepted = false;
    let mut has_rejected = false;
    for case in &vectors.cases {
        match &case.expected {
            ExpectedReceiptIntegrity::Accepted { normalized_digest } => {
                has_accepted = true;
                if !valid_sha256_digest(normalized_digest) {
                    return Err("conformance vector is invalid");
                }
            }
            ExpectedReceiptIntegrity::Rejected => {
                has_rejected = true;
                if !structurally_valid_receipt(&case.receipt) {
                    return Err("conformance vector is invalid");
                }
            }
        }
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !case.receipt.is_object()
        {
            return Err("conformance vector is invalid");
        }
    }
    if !has_accepted || !has_rejected {
        return Err("conformance vector is invalid");
    }

    Ok(vectors.cases.iter().all(receipt_integrity_case_matches))
}

fn structurally_valid_receipt(value: &Value) -> bool {
    let mut candidate = value.clone();
    let Some(integrity_value) = candidate
        .get("integrity")
        .and_then(Value::as_object)
        .and_then(|integrity| integrity.get("value"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    if Sha256Digest::new(integrity_value.to_owned()).is_err() {
        return false;
    }

    canonicalize_without_integrity(&candidate)
        .ok()
        .map(|canonical| {
            candidate["integrity"]["value"] = Value::String(sha256_hex(&canonical));
            candidate
        })
        .is_some_and(|candidate| serde_json::from_value::<AutomationReceipt>(candidate).is_ok())
}

fn receipt_integrity_case_matches(case: &ReceiptIntegrityVectorCase) -> bool {
    let parsed = serde_json::from_value::<AutomationReceipt>(case.receipt.clone());
    match (&case.expected, parsed) {
        (ExpectedReceiptIntegrity::Accepted { normalized_digest }, Ok(receipt)) => {
            serde_json::to_value(receipt)
                .ok()
                .and_then(|value| canonicalize(&value).ok())
                .map(|canonical| format!("sha256:{}", sha256_hex(&canonical)))
                .is_some_and(|observed| observed == *normalized_digest)
        }
        (ExpectedReceiptIntegrity::Rejected, Err(_)) => true,
        _ => false,
    }
}

fn evaluate_rrule_vocabulary(vector: &Value) -> Result<bool, &'static str> {
    let vectors: RruleVocabularyVectorSet =
        serde_json::from_value(vector.clone()).map_err(|_| "conformance vector is invalid")?;
    if vectors.schema_version != RRULE_VOCABULARY_VECTOR_SCHEMA_VERSION
        || vectors.cases.len() != RruleVocabularyScenario::COUNT
        || vectors.cases.len() > MAX_CASES
    {
        return Err("conformance vector is invalid");
    }

    let mut case_ids = BTreeSet::new();
    let mut scenarios = BTreeSet::new();
    let mut rules = BTreeSet::new();
    for case in &vectors.cases {
        if !valid_case_id(&case.case_id)
            || !case_ids.insert(&case.case_id)
            || !scenarios.insert(case.scenario)
            || case.rrule.is_empty()
            || case.rrule.len() > 1024
            || !rules.insert(&case.rrule)
            || case.rrule != case.scenario.rule()
            || !valid_rrule_expectation(&case.expected)
        {
            return Err("conformance vector is invalid");
        }
    }

    Ok(vectors.cases.iter().all(rrule_vocabulary_case_matches))
}

fn valid_rrule_expectation(expected: &ExpectedRruleVocabulary) -> bool {
    let ExpectedRruleVocabulary::Accepted {
        frequency,
        by_hour,
        by_day,
    } = expected
    else {
        return true;
    };
    let hours_valid = !by_hour.is_empty()
        && by_hour.iter().all(|hour| *hour <= 23)
        && by_hour.windows(2).all(|pair| pair[0] < pair[1]);
    let days_valid = by_day
        .iter()
        .all(|day| matches!(day.as_str(), "FR" | "MO" | "SA" | "SU" | "TH" | "TU" | "WE"))
        && by_day.windows(2).all(|pair| pair[0] < pair[1]);
    hours_valid
        && days_valid
        && match frequency {
            ExpectedRruleFrequency::Daily => by_day.is_empty(),
            ExpectedRruleFrequency::Weekly => !by_day.is_empty(),
        }
}

fn rrule_vocabulary_case_matches(case: &RruleVocabularyVectorCase) -> bool {
    match (&case.expected, parse_rrule(&case.rrule)) {
        (
            ExpectedRruleVocabulary::Accepted {
                frequency,
                by_hour,
                by_day,
            },
            Ok(parsed),
        ) => {
            let frequency_matches = matches!(
                (frequency, parsed.frequency),
                (ExpectedRruleFrequency::Daily, RruleFrequency::Daily)
                    | (ExpectedRruleFrequency::Weekly, RruleFrequency::Weekly)
            );
            frequency_matches
                && parsed.by_hour.as_slice() == by_hour.as_slice()
                && parsed.by_day.as_slice() == by_day.as_slice()
        }
        (ExpectedRruleVocabulary::Rejected, Err(_)) => true,
        _ => false,
    }
}

fn valid_case_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric()
                || (index > 0 && matches!(byte, b'.' | b'_' | b':' | b'@' | b'-'))
        })
}

fn valid_sha256_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

#[cfg(test)]
mod scheduler_conformance_runtime_tests {
    use super::*;

    #[test]
    fn launch_observation_does_not_block_when_the_notification_channel_is_full() {
        let (started, _started_rx) = sync_channel(1);
        let runtime = Arc::new(SchedulerConformanceRuntime {
            first_launch: std::sync::OnceLock::new(),
            launches: AtomicUsize::new(0),
            started,
        });
        runtime.record_launch().unwrap();

        let (finished_tx, finished_rx) = sync_channel(1);
        let second_runtime = Arc::clone(&runtime);
        std::thread::spawn(move || {
            let _ = finished_tx.send(second_runtime.record_launch());
        });

        let started_at = StdInstant::now();
        let result = finished_rx
            .recv_timeout(SCHEDULER_CONFORMANCE_SYNC_TIMEOUT)
            .unwrap_or_else(|error| {
                panic!(
                    "launch observation did not complete within the hang guard after {:?}: {error}",
                    started_at.elapsed()
                )
            });
        assert!(result.is_ok());
        assert_eq!(runtime.launches.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn wait_observation_does_not_block_when_readiness_is_no_longer_consumed() {
        let (ready_tx, _ready_rx) = sync_channel(1);
        ready_tx.send(()).unwrap();
        let (release_tx, release_rx) = sync_channel(1);
        release_tx.send(()).unwrap();
        let handshake = Arc::new(SchedulerWaitHandshake {
            ready: ready_tx,
            release: Mutex::new(release_rx),
            observations: AtomicUsize::new(0),
        });
        let (finished_tx, finished_rx) = sync_channel(1);

        std::thread::spawn(move || {
            handshake.observe();
            let _ = finished_tx.send(());
        });

        let started_at = StdInstant::now();
        finished_rx
            .recv_timeout(SCHEDULER_CONFORMANCE_SYNC_TIMEOUT)
            .unwrap_or_else(|error| {
                panic!(
                    "late wait observation did not complete within the hang guard after {:?}: {error}",
                    started_at.elapsed()
                )
            });
    }
}
