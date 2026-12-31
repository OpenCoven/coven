use crate::timestamp::Rfc3339;
use crate::timestamp::UtcTime;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{OnceLock, RwLock},
};

#[cfg(test)]
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use base64::Engine;
use jiff::SignedDuration as Duration;
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

use crate::{
    encrypted_artifacts::{EncryptedPayload, SensitiveArtifactStore},
    privacy::{self, PrivacyConfig},
};

pub(crate) mod diagnostics;
pub(crate) mod direct_owner;
mod durability;
mod events;
mod handoffs;
mod maintenance;
pub(crate) mod pool;
pub(crate) mod registration;
mod schema;
mod sessions;
mod travel_scheduler;
#[cfg(test)]
pub use events::latest_event_seq;
#[cfg(test)]
use events::*;
pub use events::{
    event_kind_exists, insert_event, insert_event_with_privacy,
    insert_event_with_privacy_and_adoption, insert_json_event, list_events,
    list_events_with_options,
};
pub(crate) use events::{
    get_event_by_seq, insert_event_with_compiled_privacy,
    insert_output_event_with_compiled_privacy, list_event_candidates, resolve_event_after_rowid,
};
pub use handoffs::{
    acknowledge_handoff, acquire_session_input_lease, acquire_session_input_lease_and_adopt,
    acquire_session_input_lease_and_adopt_with_authority, claim_handoff, create_handoff,
    create_handoff_continuation, get_handoff, list_handoffs, release_session_input_lease,
    session_input_handoff_fenced,
};
pub(crate) use maintenance::mark_storage_health_snapshot_maintenance_failure;
use maintenance::*;
pub use maintenance::{
    artifact_payload, cache_unavailable_storage_health, cached_storage_health,
    count_events_older_than, count_prunable_sensitive_artifacts, get_sensitive_artifact,
    insert_sensitive_artifact, prune_events_older_than, prune_sensitive_artifacts,
    record_maintenance_error, refresh_storage_health_snapshot_from_connection, retention_cutoff,
    run_scheduled_maintenance, unavailable_storage_health, vacuum_store_path,
};
#[cfg(test)]
pub(crate) use maintenance::{
    cached_storage_health_with_free_disk,
    refresh_storage_health_snapshot_from_connection_with_free_disk,
};
#[cfg(test)]
pub use maintenance::{count_sensitive_artifacts, prune_events_older_than_bounded, storage_health};
#[cfg(test)]
pub(crate) use sessions::set_launch_adoption_key_miss_test_hook;
use sessions::*;
pub use sessions::{
    archive_session, ensure_session_sacrificable, get_latest_session_by_conversation_id,
    get_session, ingest_external_transcript, insert_input_adoption, insert_launch_adoption,
    insert_session, insert_session_if_absent, latest_active_for_project, list_session_page,
    list_sessions, list_sessions_including_archived, list_uningest_external_sessions,
    mark_running_sessions_orphaned, mark_session_orphaned_if_running,
    mark_stale_created_sessions_failed, resolve_input_adoption_with_authority,
    resolve_launch_adoption_with_authority, sacrifice_session, search_events, summon_session,
    update_session_conversation_id, update_session_status, update_session_status_if_current,
    update_session_terminal_if_active, validate_session_cursor, SessionListQuery,
};
pub(crate) use sessions::{
    keyed_adoption_mismatch, load_launch_adoption_by_scope, load_request_adoption_by_id,
    load_request_adoption_by_key, open_session_summary,
};
#[cfg(test)]
pub use sessions::{resolve_input_adoption, resolve_launch_adoption};
pub use travel_scheduler::{
    append_executor_result_envelope, get_executor_dispatch, get_executor_queue, get_hub_job,
    get_node, get_or_insert_store_meta, get_repository, get_route, get_scheduler_decision,
    get_scheduler_loop_state, get_travel_profile, insert_executor_dispatch_if_absent,
    insert_scheduler_decision, insert_travel_delta, insert_travel_profile,
    latest_travel_delta_for_client, list_executor_queues, list_executor_result_envelopes,
    list_hub_jobs, list_hub_jobs_for_node, list_nodes, list_routes, repositories_table_exists,
    update_hub_job_state, upsert_executor_dispatch, upsert_executor_queue, upsert_hub_job,
    upsert_node, upsert_repository, upsert_route, upsert_scheduler_loop_state,
};

/// Use the initialization classifier and reference guard in one caller-owned read snapshot.
pub(crate) fn inspect_audit_schema(conn: &Connection) -> Result<String> {
    let state = schema::load_ward_audit_schema_state(conn)?;
    schema::ensure_no_dangling_ward_audit_references(conn, "compatibility check")?;
    Ok(state)
}
pub(crate) use durability::{barrier as durable_barrier, transaction as durable_transaction};

pub use schema::WARD_AUDIT_WAL_LIMIT_BYTES;

const MAINTENANCE_LAST_PRUNE_KEY: &str = "maintenance_last_prune_at";
const MAINTENANCE_LAST_CHECKPOINT_KEY: &str = "maintenance_last_checkpoint_at";
const MAINTENANCE_LAST_ERROR_KEY: &str = "maintenance_last_error";
const MAINTENANCE_LAST_ERROR_PUBLIC_MESSAGE: &str = "maintenance pass failed";
const MAINTENANCE_EVENT_BATCH_SIZE: i64 = 500;
const MAINTENANCE_ARTIFACT_BATCH_SIZE: i64 = 500;
const MAINTENANCE_MAX_BATCHES_PER_TICK: i64 = 10;
const MAINTENANCE_CHECKPOINT_WAL_BYTES: u64 = 16 * 1024 * 1024;
pub const MAINTENANCE_MIN_FREE_DISK_BYTES: u64 = 256 * 1024 * 1024;
const MAINTENANCE_WARN_FREE_DISK_BYTES: u64 = 1024 * 1024 * 1024;
const WARD_AUDIT_CAPACITY_SQLITE_MESSAGE: &str = "ward audit capacity exceeded";
const STORE_INSTANCE_ID_KEY: &str = "store_instance_id";
const BOUNDED_PRUNE_SENSITIVE_ARTIFACTS_BY_EXPIRY_SQL: &str = "DELETE FROM sensitive_artifacts
     WHERE rowid IN (
        SELECT rowid FROM sensitive_artifacts
        INDEXED BY idx_sensitive_artifacts_expires_at
        WHERE expires_at < ?1
        ORDER BY expires_at, rowid
        LIMIT ?2
     )";
const BOUNDED_PRUNE_SENSITIVE_ARTIFACTS_BY_CREATED_AT_SQL: &str = "DELETE FROM sensitive_artifacts
     WHERE rowid IN (
        SELECT rowid FROM sensitive_artifacts
        INDEXED BY idx_sensitive_artifacts_created_at
        WHERE created_at < ?1
        ORDER BY created_at, rowid
        LIMIT ?2
     )";
const EVENT_NOT_PINNED_BY_UNRESOLVED_HANDOFF_SQL: &str = "NOT EXISTS (
  SELECT 1 FROM session_handoffs AS handoff
  WHERE handoff.session_id = event.session_id
    AND handoff.state IN ('offered', 'claimed')
    AND event.rowid <= handoff.event_cursor
)";
pub const DEFAULT_SESSION_PAGE_LIMIT: usize = 100;
pub const MAX_SESSION_PAGE_LIMIT: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub project_root: String,
    pub harness: String,
    pub title: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub archived_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Optional grouping id so chat-style multi-turn conversations show as a
    /// single thread in `/sessions` instead of one row per turn. Distinct
    /// from `id` (which is per-session). In practice today this id is the
    /// same value the chat passes to the harness CLI for resume — claude
    /// uses a chat-generated UUID for both `--session-id` and grouping;
    /// codex uses its own captured `session id: <uuid>` for both `exec
    /// resume` and grouping. See `docs/chat-persistence.md`.
    #[serde(default)]
    pub conversation_id: Option<String>,
    /// Familiar id this session was launched with (`coven run --familiar <id>`).
    /// Lets clients group sessions by familiar without maintaining a sidecar map.
    /// `None` for legacy sessions and direct `coven run` invocations without
    /// the flag. Backfilled by `cwd → ~/.openclaw/workspace/<id>` heuristics
    /// remains the responsibility of the client (e.g. coven-cave); the daemon
    /// only persists what the launcher explicitly passed in.
    #[serde(default)]
    pub familiar_id: Option<String>,
    /// Immutable `psyche.execution_binding.v1` identity bound at session
    /// creation (see `execution_binding`). `None` for sessions launched
    /// outside Psyche delegation. Coven never mutates this once set — there
    /// is deliberately no update path for this column.
    #[serde(default)]
    pub execution_binding: Option<crate::execution_binding::ExecutionBinding>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default = "default_visibility")]
    pub visibility: String,
    /// True when the session was launched outside the daemon (e.g. by the
    /// coven engine TUI) and registered via POST /sessions/external. The
    /// daemon does not own the PTY; it only holds the ledger row.
    #[serde(default)]
    pub external: bool,
    /// Absolute path to the transcript file written by an external session.
    /// Only meaningful when `external` is true.
    #[serde(default)]
    pub transcript_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestAdoptionRecord {
    pub id: String,
    pub adoption_key: Option<String>,
    pub contract: Option<String>,
    pub operation: RequestAdoptionOperation,
    pub request_digest: String,
    pub session_id: String,
    pub execution_binding_json: String,
    pub principal_ref: Option<String>,
    pub project_digest: Option<String>,
    pub graph_id: Option<String>,
    pub node_id: Option<String>,
    pub attempt_id: Option<String>,
    pub adopted_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestAdoptionOperation {
    Launch,
    Input,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdoptionRetentionError;

impl std::fmt::Display for AdoptionRetentionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "session adoption evidence is retained; sacrifice is unavailable until an approved retention/fence contract resolves it",
        )
    }
}

impl std::error::Error for AdoptionRetentionError {}

#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum AdoptionResolution {
    Absent,
    Fenced,
    AuthorityLost,
    Replay {
        adoption_id: String,
        session: SessionRecord,
    },
    Conflict {
        field: &'static str,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum InputAdoptionResult {
    Fenced,
    AuthorityLost,
    Adopted {
        adoption_id: String,
        lease_id: String,
    },
    Replay,
    Conflict,
    NotLive,
    HandoffFenced,
}

fn default_visibility() -> String {
    "private".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRecord {
    pub seq: i64,
    pub id: String,
    pub session_id: String,
    pub kind: String,
    pub payload_json: String,
    pub created_at: String,
}

/// Durable handoff state. A handoff is offered from one source session, then
/// claimed, acknowledged by that source, and finally imported or launched by
/// the destination. Generation is scoped to a source session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffRecord {
    pub id: String,
    pub session_id: String,
    pub generation: i64,
    pub packet_json: String,
    pub event_cursor: i64,
    pub workspace_json: String,
    pub state: String,
    pub claimant: Option<String>,
    pub idempotency_key: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffContinuationRecord {
    pub id: String,
    pub handoff_id: String,
    pub source_session_id: String,
    pub generation: i64,
    pub destination: String,
    pub created_at: String,
}

/// Storage and maintenance state exposed through the daemon health contract.
///
/// The backlog fields mirror the optional live event-writer snapshot supplied
/// by the health route and default to zero when no runtime snapshot exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageHealth {
    pub status: String,
    pub database_bytes: u64,
    pub wal_bytes: u64,
    pub oldest_retained_event_at: Option<String>,
    pub last_prune_at: Option<String>,
    pub prune_age_seconds: Option<u64>,
    pub last_checkpoint_at: Option<String>,
    pub checkpoint_age_seconds: Option<u64>,
    pub writer_backlog_events: u64,
    pub writer_backlog_bytes: u64,
    pub free_disk_bytes: u64,
    pub maintenance_blocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_maintenance_error: Option<String>,
}

#[derive(Clone)]
struct StorageHealthSnapshot {
    health: StorageHealth,
    retention_lagging: bool,
    degraded: bool,
}

static STORAGE_HEALTH_SNAPSHOTS: OnceLock<RwLock<HashMap<PathBuf, StorageHealthSnapshot>>> =
    OnceLock::new();

fn storage_health_snapshots() -> &'static RwLock<HashMap<PathBuf, StorageHealthSnapshot>> {
    STORAGE_HEALTH_SNAPSHOTS.get_or_init(|| RwLock::new(HashMap::new()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledMaintenanceReport {
    pub raw_artifacts_pruned: usize,
    pub events_pruned: usize,
    pub checkpoint_ran: bool,
    pub blocked_by_free_disk: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TravelProfileRecord {
    pub id: String,
    pub familiar_id: String,
    pub workspace_id: String,
    pub version: String,
    pub generated_at: String,
    pub expires_at: String,
    pub stale_after: String,
    pub source_hub_id: String,
    pub source_revision_json: String,
    pub permissions_json: String,
    pub payload_json: String,
    pub encoding: String,
    pub content_hash: String,
    pub profile_blob: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TravelDeltaRecord {
    pub id: String,
    pub profile_id: String,
    pub source_hub_id: String,
    pub client_id: String,
    pub state: String,
    pub raw_delta_json: String,
    pub accepted_events: i64,
    pub accepted_artifacts: i64,
    pub memory_review_state: String,
    pub canonical_memory_overwrite_applied: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerDecisionRecord {
    pub id: String,
    pub job_id: String,
    pub target_role: String,
    pub target_node_id: Option<String>,
    pub target_json: String,
    pub reason: String,
    pub inputs_json: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerLoopStateRecord {
    pub loop_id: String,
    pub job_id: String,
    pub state: String,
    pub decision_id: String,
    pub target_json: String,
    pub preserved_subqueue_node_id: String,
    pub node_availability_json: String,
    pub reason: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutorQueueRecord {
    pub node_id: String,
    pub job_ids_json: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRecord {
    pub node_id: String,
    pub role: String,
    pub transport: String,
    /// Structured hub-outbound dispatch config (`executor_node::TransportConfig`
    /// JSON). `None` means the node cannot be polled/dispatched yet.
    pub transport_config_json: Option<String>,
    pub capabilities_json: String,
    pub available: bool,
    pub queue_pressure: i64,
    pub last_health_at: String,
    /// Last hub-initiated poll/dispatch failure, cleared on success.
    pub last_error: Option<String>,
    pub registered_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutorDispatchRecord {
    pub job_id: String,
    pub node_id: String,
    pub status: String,
    pub job_json: String,
    pub envelope_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutorResultEnvelopeRecord {
    pub envelope_id: String,
    pub job_id: String,
    pub node_id: String,
    pub envelope_json: String,
    pub recorded_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubJobRecord {
    pub job_id: String,
    pub state: String,
    pub priority: i64,
    pub required_capabilities_json: String,
    pub assigned_node_id: Option<String>,
    pub loop_id: Option<String>,
    pub payload_json: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteRecord {
    pub job_id: String,
    pub node_id: String,
    pub decision_id: Option<String>,
    pub reason: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryRecord {
    pub id: String,
    pub path: String,
    pub package_name: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensitiveArtifactRecord {
    pub id: String,
    pub session_id: String,
    pub event_id: String,
    pub kind: String,
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
    pub created_at: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    pub event_id: String,
    pub session_id: String,
    pub kind: String,
    pub snippet: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreVacuumReport {
    pub event_index_rebuilt: bool,
    pub integrity_check: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WardedSurfaceCommitment {
    familiar_id: String,
    surface: String,
    entry_hash: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct EventsQueryOptions {
    pub after_seq: Option<i64>,
    pub after_event_id: Option<String>,
    pub limit: Option<i64>,
}

pub fn ensure_private_store_directory(path: &Path) -> Result<()> {
    if !path.is_dir() {
        crate::durable_fs::create_dir_all(path)
            .with_context(|| format!("failed to create store directory {}", path.display()))?;
    }
    // Existing homes keep NORMAL-mode opens cheap. Authority commits separately
    // sync the home's publication in its parent, including interrupted mkdirs.
    harden_store_directory(path)
}

#[cfg(unix)]
fn harden_store_directory(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect store directory {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        bail!(
            "refusing to use symlinked Coven store directory {}",
            path.display()
        );
    }
    if !metadata.is_dir() {
        bail!(
            "Coven store directory {} is not a directory",
            path.display()
        );
    }
    if metadata.mode() & 0o077 != 0 {
        let mut permissions = metadata.permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions).with_context(|| {
            format!(
                "failed to restrict Coven store directory permissions for {}",
                path.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn harden_store_directory(path: &Path) -> Result<()> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("failed to inspect store directory {}", path.display()))?;
    if !metadata.is_dir() {
        bail!(
            "Coven store directory {} is not a directory",
            path.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_private_store_file(path: &Path) -> Result<()> {
    if existing_store_file_present(path)? {
        return Ok(());
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to create Coven store at {}", path.display()));
        }
    }
    harden_existing_store_file(
        path,
        std::fs::symlink_metadata(path)
            .with_context(|| format!("failed to inspect Coven store at {}", path.display()))?,
    )
}

/// Validates an existing store file without creating it. Returns `Ok(false)`
/// when nothing exists at `path`, so existing-store openers keep their
/// missing-store behavior. Anything that does exist goes through the same
/// no-follow checks as a fresh open: symlinks and non-regular files are
/// refused, and on Unix a group/other-readable file is restricted to `0600`.
pub(crate) fn existing_store_file_present(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => harden_existing_store_file(path, metadata).map(|()| true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => {
            Err(err).with_context(|| format!("failed to inspect Coven store at {}", path.display()))
        }
    }
}

#[cfg(unix)]
fn harden_existing_store_file(path: &Path, metadata: std::fs::Metadata) -> Result<()> {
    if metadata.file_type().is_symlink() {
        return Err(anyhow::Error::new(diagnostics::StoreFileTypeError::Symlink)).with_context(
            || {
                format!(
                    "refusing to use symlinked Coven store file {}",
                    path.display()
                )
            },
        );
    }
    if !metadata.is_file() {
        return Err(anyhow::Error::new(
            diagnostics::StoreFileTypeError::NotRegularFile,
        ))
        .with_context(|| format!("Coven store path {} is not a regular file", path.display()));
    }
    if metadata.mode() & 0o077 != 0 {
        let mut permissions = metadata.permissions();
        permissions.set_mode(0o600);
        std::fs::set_permissions(path, permissions).with_context(|| {
            format!(
                "failed to restrict Coven store file permissions for {}",
                path.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn harden_existing_store_file(path: &Path, metadata: std::fs::Metadata) -> Result<()> {
    if metadata.file_type().is_symlink() {
        return Err(anyhow::Error::new(diagnostics::StoreFileTypeError::Symlink)).with_context(
            || {
                format!(
                    "refusing to use symlinked Coven store file {}",
                    path.display()
                )
            },
        );
    }
    if !metadata.is_file() {
        return Err(anyhow::Error::new(
            diagnostics::StoreFileTypeError::NotRegularFile,
        ))
        .with_context(|| format!("Coven store path {} is not a regular file", path.display()));
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_store_file(path: &Path) -> Result<()> {
    // `Connection::open` creates a missing file; an existing one is validated
    // without following symlinks. Directory security on Windows is applied by
    // the owner-only DACL on the Coven home, not per file.
    existing_store_file_present(path).map(drop)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventCandidate {
    pub(crate) seq: i64,
    pub(crate) event_id: Option<String>,
    pub(crate) allocation_bytes: usize,
    pub(crate) encoded_lower_bound_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventCandidatePage {
    pub(crate) candidates: Vec<EventCandidate>,
}

fn initialized_store_paths() -> &'static RwLock<HashSet<PathBuf>> {
    static PATHS: OnceLock<RwLock<HashSet<PathBuf>>> = OnceLock::new();
    PATHS.get_or_init(|| RwLock::new(HashSet::new()))
}

fn store_was_initialized(path: &Path) -> bool {
    initialized_store_paths()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(path)
}

fn remember_initialized_store(path: &Path) {
    initialized_store_paths()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(path.to_path_buf());
    #[cfg(test)]
    {
        let mut counts = initialization_counts()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *counts.entry(path.to_path_buf()).or_default() += 1;
    }
}

#[cfg(test)]
fn initialization_counts() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static COUNTS: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn initialization_count(path: &Path) -> usize {
    initialization_counts()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(path)
        .copied()
        .unwrap_or_default()
}

/// Opens a writable store for a standalone CLI caller. The first open for a
/// path in this process initializes or upgrades it; later opens only configure
/// the connection. Daemon startup explicitly initializes before accepting
/// requests, so its request paths always take the latter.
pub fn open_store(path: &Path) -> Result<Connection> {
    if !store_was_initialized(path) {
        return open_store_with_initialization_observer(path, |_| {});
    }
    open_initialized_store(path)
}

/// Makes every commit in the store's WAL durable without checkpointing it.
///
/// Writable connections commit with `synchronous = NORMAL`: a commit is on
/// disk only after the next WAL sync. Syncing the one file, and the directory
/// that names it, costs far less than a checkpoint's page copy. A missing WAL
/// means every commit is already in the main file.
pub(crate) fn sync_wal(store_path: &Path) -> Result<()> {
    let wal = wal_path(store_path);
    let file = match std::fs::File::open(&wal) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to open {}", wal.display()))
        }
    };
    crate::durable_fs::sync_file(&file)
        .with_context(|| format!("failed to sync {}", wal.display()))?;
    crate::durable_fs::sync_parent(&wal)
}

/// Initialization-only entry for schema and migration regressions.
#[cfg(test)]
pub fn initialize_store(path: &Path) -> Result<()> {
    initialize_store_connection(path, |_| {}).map(drop)
}

/// Opens a newly initialized store at `path` for scenario tests that build a
/// fresh store per case.
///
/// `initialize_store` then `open_store` is the slow part of those tests: the
/// schema commit and the last-connection checkpoint each flush to disk, which
/// costs about 0.4 s per store on hosted Windows runners (#1227). This runs
/// that initialization once per test process, keeps the closed store's bytes,
/// and gives each caller a copy opened as `open_store` opens an initialized
/// path. Schema and migration regressions keep calling `initialize_store`.
#[cfg(test)]
pub(crate) fn open_store_from_initialized_template(path: &Path) -> Result<Connection> {
    static TEMPLATE: OnceLock<Vec<u8>> = OnceLock::new();
    let template = TEMPLATE.get_or_init(|| {
        let dir = tempfile::tempdir().expect("store template directory");
        let template = dir.path().join("store.sqlite");
        initialize_store(&template).expect("initialize store template");
        // Closing the last connection checkpoints the WAL into the main file
        // and deletes it, so the main file alone is the whole store.
        let mut wal = template.clone().into_os_string();
        wal.push("-wal");
        assert!(
            !Path::new(&wal).exists(),
            "store template kept its WAL after the last connection closed"
        );
        std::fs::read(&template).expect("read store template")
    });
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        ensure_private_store_directory(parent)?;
    }
    ensure_private_store_file(path)?;
    std::fs::write(path, template)
        .with_context(|| format!("failed to copy store template to {}", path.display()))?;
    remember_initialized_store(path);
    open_store(path)
}

#[derive(Clone, Copy)]
pub(crate) enum StoreInitializationPhase {
    ConnectionOpened,
    ConnectionConfigured,
    WardClassified,
    WardComplete,
    RuntimeFailureClassComplete,
    RuntimeComplete,
    MainLockAcquired,
    MainSchemaComplete,
    CommitComplete,
}

/// Returns the initialized connection with the same guards as a runtime open,
/// avoiding a last-connection WAL checkpoint followed by an immediate reopen.
pub(crate) fn open_store_with_initialization_observer(
    path: &Path,
    observe: impl FnMut(StoreInitializationPhase),
) -> Result<Connection> {
    let conn = initialize_store_connection(path, observe)?;
    schema::configure_runtime_writable_connection(&conn)?;
    Ok(conn)
}

fn initialize_store_connection(
    path: &Path,
    observe: impl FnMut(StoreInitializationPhase),
) -> Result<Connection> {
    let conn = schema::initialize_store_connection(path, observe)?;
    remember_initialized_store(path);
    Ok(conn)
}

/// Opens a writable connection after schema initialization has completed. This
/// deliberately omits schema DDL, compatibility checks, FTS backfill, and WAL
/// changes so it is safe for per-request use on the daemon hot path.
pub fn open_initialized_store(path: &Path) -> Result<Connection> {
    schema::open_initialized_store(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WardAuditCapacityResource {
    Ledger,
    Wal,
}

impl WardAuditCapacityResource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ledger => "ledger",
            Self::Wal => "wal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WardAuditCapacityExceeded {
    pub resource: WardAuditCapacityResource,
    pub limit_bytes: u64,
    pub used_bytes: u64,
    pub required_bytes: u64,
}

impl WardAuditCapacityExceeded {
    pub fn available_bytes(&self) -> u64 {
        self.limit_bytes.saturating_sub(self.used_bytes)
    }
}

impl std::fmt::Display for WardAuditCapacityExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Ward audit {} capacity exceeded: {} used plus {} required exceeds {} bytes",
            self.resource.as_str(),
            self.used_bytes,
            self.required_bytes,
            self.limit_bytes
        )
    }
}

impl std::error::Error for WardAuditCapacityExceeded {}

pub(crate) use schema::ward_audit_row_charge_sql;

pub fn ward_audit_capacity_failure(error: &anyhow::Error) -> Option<&WardAuditCapacityExceeded> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<WardAuditCapacityExceeded>())
}

pub fn ward_audit_reservation_bytes(
    conn: &Connection,
    row_count: usize,
    variable_payload_bytes: u64,
) -> Result<u64> {
    use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
    checkpoint(Phase::ReservationSizeBegin);
    let row_overhead: i64 = conn
        .query_row(
            "SELECT row_overhead_bytes
             FROM coven_ward_audit_capacity
             WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .context("failed to read Ward audit row overhead")?;
    let row_overhead =
        u64::try_from(row_overhead).context("Ward audit row overhead is negative")?;
    let row_bytes = row_overhead
        .checked_add(4096)
        .and_then(|bytes| bytes.checked_mul(u64::try_from(row_count).ok()?))
        .context("Ward audit row reservation overflowed")?;
    let bytes = variable_payload_bytes
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(row_bytes))
        .context("Ward audit byte reservation overflowed");
    checkpoint(Phase::ReservationSizeReady);
    bytes
}

pub struct WardAuditReservation<'a> {
    conn: &'a Connection,
    reservation_id: String,
    store_id: String,
    reused_existing: bool,
    preserve_on_drop: bool,
    finished: bool,
}

impl<'a> WardAuditReservation<'a> {
    pub fn acquire(
        conn: &'a Connection,
        store_path: &Path,
        token: impl Into<String>,
        purpose: &str,
        required_bytes: u64,
    ) -> Result<Self> {
        use crate::threads_clock::request_diagnostics::{checkpoint as trace, Phase};
        anyhow::ensure!(
            required_bytes > 0,
            "Ward audit reservation must be non-zero"
        );
        anyhow::ensure!(
            !purpose.trim().is_empty(),
            "Ward audit reservation purpose is empty"
        );
        let reservation_token = token.into();
        anyhow::ensure!(
            !reservation_token.trim().is_empty(),
            "Ward audit reservation token is empty"
        );
        trace(Phase::ReservationIdentityBegin);
        let store_id = get_or_insert_store_meta(
            conn,
            STORE_INSTANCE_ID_KEY,
            &uuid::Uuid::new_v4().to_string(),
        )
        .context("failed to initialize Ward audit store identity")?;
        trace(Phase::ReservationIdentityReady);
        let owns_transaction = conn.is_autocommit();
        let active_token: Option<String> = conn
            .query_row(
                "SELECT token
                 FROM temp.coven_active_ward_audit_reservation
                 WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .context("failed to read active Ward audit reservation")?;
        anyhow::ensure!(
            active_token.is_none(),
            "a Ward audit reservation is already active on this connection"
        );
        trace(Phase::ReservationActiveCheckReady);

        let checkpoint = |mode: &str| {
            conn.query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
        };
        // Reclaim WAL space only when this admission would otherwise fail the
        // WAL budget. An unconditional checkpoint here (and another on release)
        // added two fsync-heavy passes to every request on top of its commits,
        // which is what pushed Windows requests past the client's response
        // budget (#1051). `wal_autocheckpoint` and the maintenance pass bound
        // the WAL in the common case; the admission check below still reclaims
        // on demand, and a pinned WAL still fails closed.
        let configured_wal_limit: Option<i64> = conn
            .query_row(
                "SELECT wal_limit_bytes
                 FROM coven_ward_audit_capacity
                 WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .context("failed to read Ward audit WAL limit before checkpoint")?;
        if configured_wal_limit
            .and_then(|limit| u64::try_from(limit).ok())
            .is_some_and(|limit| {
                let wal_bytes = file_size(&wal_path(store_path));
                wal_bytes > limit || required_bytes > limit.saturating_sub(wal_bytes)
            })
        {
            trace(Phase::ReservationTruncateBegin);
            let _ = checkpoint("TRUNCATE");
            trace(Phase::ReservationTruncateReady);
        }
        trace(Phase::ReservationWalCheckReady);
        if owns_transaction {
            trace(Phase::ReservationLockWait);
            conn.execute_batch("BEGIN IMMEDIATE")
                .context("failed to serialize Ward audit capacity admission")?;
            trace(Phase::ReservationLockAcquired);
        }
        let admitted = (|| -> Result<Option<u64>> {
            let existing: Option<i64> = conn
                .query_row(
                    "SELECT reserved_bytes
                     FROM coven_ward_audit_reservations
                     WHERE token = ?1",
                    [&reservation_token],
                    |row| row.get(0),
                )
                .optional()
                .context("failed to read existing Ward audit reservation")?;
            let (limit, used, reserved, wal_limit): (i64, i64, i64, i64) = conn
                .query_row(
                    "SELECT capacity.limit_bytes,
                            capacity.used_bytes,
                            COALESCE(SUM(reservation.reserved_bytes), 0),
                            capacity.wal_limit_bytes
                     FROM coven_ward_audit_capacity AS capacity
                     LEFT JOIN coven_ward_audit_reservations AS reservation ON TRUE
                     WHERE capacity.singleton = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .context("failed to read Ward audit capacity")?;
            let limit = u64::try_from(limit).context("Ward audit limit is negative")?;
            let used = u64::try_from(used).context("Ward audit usage is negative")?;
            let reserved =
                u64::try_from(reserved).context("Ward audit reservation usage is negative")?;
            let wal_limit = u64::try_from(wal_limit).context("Ward audit WAL limit is negative")?;
            let committed = used.saturating_add(reserved);
            let existing = existing
                .map(|bytes| {
                    anyhow::ensure!(bytes > 0, "existing Ward audit reservation is exhausted");
                    u64::try_from(bytes).context("existing Ward audit reservation is negative")
                })
                .transpose()?;
            let admission_bytes = required_bytes;
            let committed_without_current = match existing {
                Some(existing) => committed
                    .checked_sub(existing)
                    .context("existing Ward audit reservation exceeds reserved capacity")?,
                None => committed,
            };
            if committed_without_current > limit
                || admission_bytes > limit.saturating_sub(committed_without_current)
            {
                return Err(WardAuditCapacityExceeded {
                    resource: WardAuditCapacityResource::Ledger,
                    limit_bytes: limit,
                    used_bytes: committed_without_current,
                    required_bytes: admission_bytes,
                }
                .into());
            }
            let wal_bytes = file_size(&wal_path(store_path));
            if wal_bytes > wal_limit || admission_bytes > wal_limit.saturating_sub(wal_bytes) {
                return Err(WardAuditCapacityExceeded {
                    resource: WardAuditCapacityResource::Wal,
                    limit_bytes: wal_limit,
                    used_bytes: wal_bytes,
                    required_bytes: admission_bytes,
                }
                .into());
            }
            trace(Phase::ReservationLedgerReady);
            if let Some(existing_bytes) = existing {
                let required = i64::try_from(required_bytes)
                    .context("Ward audit reservation exceeds SQLite integer range")?;
                conn.execute(
                    "UPDATE coven_ward_audit_reservations
                     SET reserved_bytes = ?2
                     WHERE token = ?1",
                    params![&reservation_token, required],
                )
                .context("failed to resize existing Ward audit reservation")?;
                return Ok(Some(existing_bytes));
            }
            let required = i64::try_from(required_bytes)
                .context("Ward audit reservation exceeds SQLite integer range")?;
            conn.execute(
                "INSERT INTO coven_ward_audit_reservations (
                    token, purpose, reserved_bytes
                 ) VALUES (?1, ?2, ?3)",
                params![&reservation_token, purpose, required],
            )
            .context("failed to persist Ward audit reservation")?;
            Ok(None)
        })();
        let previous_reserved_bytes = match admitted {
            Ok(previous_reserved_bytes) => {
                if owns_transaction {
                    trace(Phase::ReservationCommitBegin);
                    if let Err(error) = conn.execute_batch("COMMIT") {
                        let _ = conn.execute_batch("ROLLBACK");
                        return Err(error).context("failed to commit Ward audit reservation");
                    }
                    trace(Phase::ReservationCommitReady);
                }
                previous_reserved_bytes
            }
            Err(error) => {
                if owns_transaction {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(error);
            }
        };
        let activation = conn.execute(
            "INSERT INTO temp.coven_active_ward_audit_reservation (singleton, token)
             VALUES (1, ?1)
             ON CONFLICT(singleton) DO UPDATE SET token = ?1",
            [&reservation_token],
        );
        if let Err(error) = activation {
            let restore = (|| -> Result<()> {
                if owns_transaction {
                    conn.execute_batch("BEGIN IMMEDIATE")
                        .context("failed to begin Ward audit reservation restoration")?;
                }
                let restored = match previous_reserved_bytes {
                    Some(previous_reserved_bytes) => conn.execute(
                        "UPDATE coven_ward_audit_reservations
                         SET reserved_bytes = ?2
                         WHERE token = ?1",
                        params![
                            &reservation_token,
                            i64::try_from(previous_reserved_bytes).context(
                                "previous Ward audit reservation exceeds SQLite integer range"
                            )?
                        ],
                    ),
                    None => conn.execute(
                        "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                        [&reservation_token],
                    ),
                };
                match restored {
                    Ok(_) => {
                        if owns_transaction {
                            conn.execute_batch("COMMIT")
                                .context("failed to commit Ward audit reservation restoration")?;
                        }
                        Ok(())
                    }
                    Err(restore_error) => {
                        if owns_transaction {
                            let _ = conn.execute_batch("ROLLBACK");
                        }
                        Err(restore_error).context("failed to restore Ward audit reservation")
                    }
                }
            })();
            let activation_error =
                anyhow::Error::from(error).context("failed to activate Ward audit reservation");
            return match restore {
                Ok(()) => Err(activation_error),
                Err(restore_error) => Err(activation_error).context(format!(
                    "failed to roll back durable Ward audit reservation after activation failure: {restore_error:#}"
                )),
            };
        }
        trace(Phase::ReservationActivationReady);
        Ok(Self {
            conn,
            reservation_id: reservation_token,
            store_id,
            reused_existing: previous_reserved_bytes.is_some(),
            preserve_on_drop: previous_reserved_bytes.is_some(),
            finished: false,
        })
    }

    pub fn reused_existing(&self) -> bool {
        self.reused_existing
    }

    pub fn replace_purpose(&self, purpose: &str) -> Result<()> {
        anyhow::ensure!(
            !purpose.trim().is_empty(),
            "Ward audit reservation purpose is empty"
        );
        let updated = self
            .conn
            .execute(
                "UPDATE coven_ward_audit_reservations
                 SET purpose = ?2
                 WHERE token = ?1",
                params![&self.reservation_id, purpose],
            )
            .context("failed to replace Ward audit reservation purpose")?;
        anyhow::ensure!(
            updated == 1,
            "active Ward audit reservation disappeared before purpose replacement"
        );
        Ok(())
    }

    pub fn connection(&self) -> &Connection {
        self.conn
    }

    pub fn preserve_if_unfinished(&mut self) {
        self.preserve_on_drop = true;
    }

    pub fn release_if_unneeded(self) -> Result<()> {
        if self.preserve_on_drop {
            self.preserve()
        } else {
            self.finish()
        }
    }

    pub fn verify_store_path(&self, store_path: &Path) -> Result<()> {
        let conn = open_existing_store_read_only(store_path)?
            .context("Ward audit store disappeared after mutation")?;
        let store_id = get_store_meta(&conn, STORE_INSTANCE_ID_KEY)?
            .context("Ward audit store identity is unavailable after mutation")?;
        let reserved: bool = conn
            .query_row(
                "SELECT EXISTS (
                    SELECT 1
                    FROM coven_ward_audit_reservations
                    WHERE token = ?1
                 )",
                [&self.reservation_id],
                |row| row.get(0),
            )
            .context("failed to verify Ward audit reservation against the live store path")?;
        anyhow::ensure!(
            reserved && store_id == self.store_id,
            "Ward audit store identity changed after reservation"
        );
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
        self.preserve_on_drop = true;
        checkpoint(Phase::ReservationReleaseLockWait);
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .context("failed to serialize Ward audit reservation release")?;
        checkpoint(Phase::ReservationReleaseLockAcquired);
        let released = self.conn.execute(
            "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
            [&self.reservation_id],
        );
        checkpoint(Phase::ReservationReleaseDeleteReady);
        match released {
            Ok(_) => {
                if let Err(error) = self.conn.execute_batch("COMMIT") {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    return Err(error).context("failed to commit Ward audit reservation release");
                }
                checkpoint(Phase::ReservationReleaseCommitReady);
            }
            Err(error) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                return Err(error).context("failed to release Ward audit reservation");
            }
        }
        self.clear_active()?;
        checkpoint(Phase::ReservationReleaseActiveReady);
        self.finished = true;
        Ok(())
    }

    pub fn preserve(mut self) -> Result<()> {
        self.clear_active()?;
        self.finished = true;
        Ok(())
    }

    fn clear_active(&self) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM temp.coven_active_ward_audit_reservation
                 WHERE singleton = 1 AND token = ?1",
                [&self.reservation_id],
            )
            .context("failed to deactivate Ward audit reservation")?;
        Ok(())
    }

    fn release_best_effort(&self) {
        let _ = self.clear_active();
        if self.conn.execute_batch("BEGIN IMMEDIATE").is_ok() {
            if self
                .conn
                .execute(
                    "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                    [&self.reservation_id],
                )
                .is_ok()
            {
                if self.conn.execute_batch("COMMIT").is_err() {
                    let _ = self.conn.execute_batch("ROLLBACK");
                }
            } else {
                let _ = self.conn.execute_batch("ROLLBACK");
            }
        }
    }
}

impl Drop for WardAuditReservation<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if self.preserve_on_drop {
            let _ = self.clear_active();
        } else {
            self.release_best_effort();
        }
    }
}

/// Polling for output needs a fresh snapshot, but no writable connection
/// setup. Preserve first-open initialization for cold homes and migrations.
pub(crate) fn open_event_page(path: &Path) -> Result<Connection> {
    if !store_was_initialized(path) {
        return open_store(path);
    }
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        ensure_private_store_directory(parent)?;
    }
    let conn = open_existing_store_read_only(path)?.context("event store disappeared")?;
    anyhow::ensure!(
        existing_store_file_present(path)?,
        "event store disappeared"
    );
    Ok(conn)
}

pub fn open_existing_store_read_only(path: &Path) -> Result<Option<Connection>> {
    if !existing_store_file_present(path)? {
        return Ok(None);
    }

    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open Coven store read-only at {}", path.display()))?;
    schema::configure_read_only_connection(&conn)?;
    Ok(Some(conn))
}

pub(crate) fn open_existing_store_writable(path: &Path) -> Result<Option<Connection>> {
    if !existing_store_file_present(path)? {
        return Ok(None);
    }

    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| format!("failed to open Coven store writable at {}", path.display()))?;
    schema::configure_runtime_writable_connection(&conn)?;
    Ok(Some(conn))
}

#[cfg(test)]
#[cfg(test)]
mod tests;
