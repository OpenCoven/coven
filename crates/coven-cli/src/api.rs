mod afs_routes;
mod events;
mod familiars_ward;
mod owner_outcome_unknown;
mod proposal_apply_intent;
mod proposal_decision_origin;
mod proposal_document;
mod proposal_preflight;
mod proposal_revision;
mod sessions;
mod threads_proposals;
mod threads_recovery;
mod travel_scheduler;
mod window_recovery;
#[cfg(test)]
use crate::proposal_store::read_scheduler_cursor;
use crate::proposal_store::{scheduler_candidate_batch, write_scheduler_cursor};
use crate::timestamp::Rfc3339;
use crate::timestamp::UtcTime;
use afs_routes::*;
pub(crate) use events::serialize_event_with_limit;
use events::*;
pub(crate) use familiars_ward::validate_ward_audit_event_tag;
use familiars_ward::*;
use proposal_apply_intent::{
    append_proposal_apply_intent, invalid_proposal_apply_intent, load_proposal_apply_intent,
    ProposalApplyingState, ProposalBeforeImage,
};
use proposal_decision_origin::{
    bound_proposal_decision_purpose, invalid_proposal_decision_origin, trusted_decision_approver,
    trusted_decision_approver_for_purpose, TrustedProposalDecisionOrigin,
    HISTORICAL_UNKNOWN_DECISION_ACTOR,
};
use proposal_document::{ProposalAuthority, ProposalEnvelopeDocument};
pub(crate) use proposal_preflight::validate_proposal_envelope_preflight;
use proposal_preflight::{PROPOSAL_ENVELOPE_MAX_BYTES, PROPOSAL_ENVELOPE_SYNTAX_MAX_BYTES};
use sessions::*;
pub(crate) use sessions::{
    launch_adopted_session, launch_session, launch_session_with_executor, record_adopted_input,
    record_input, validate_adopted_launch_structure,
};
use threads_proposals::*;
pub(crate) use threads_proposals::{decide_threads_proposal, process_due_threads_proposals};
use threads_recovery::*;
use travel_scheduler::*;

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use anyhow::{Context, Result};
use base64::Engine;
use flate2::{write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    api_routes::{normalize_api_route, split_path_query, ApiRoute},
    control_plane,
    daemon::DaemonStatus,
    encrypted_artifacts::SensitiveArtifactStore,
    handoff::{HandoffPacketV1, WorkspaceSnapshot},
    harness::{ConversationHint, HarnessLaunchMode, LaunchPolicy},
    privacy, project, session_launch, store, ward,
};

#[cfg(all(test, unix))]
pub use crate::api_health::coven_version;
pub(crate) use crate::api_health::health_response_for_authority;
use crate::api_health::HealthResponse;
pub use crate::api_health::{health_response, COVEN_API_NAMED_VERSION};
pub use crate::api_response::ApiResponse;
pub(crate) use crate::api_response::{api_error, json_response};
pub(crate) use crate::request_authority::RequestAuthority;

const MAX_EVENTS_LIMIT: i64 = 1_000;
const EVENT_CANDIDATE_BATCH_LIMIT: usize = 16;
const MAX_EVENT_CANDIDATE_BYTES: usize = coven_client::MAX_RESPONSE_BODY_BYTES;
const OWNER_LOCAL_DECISION_ACTOR: &str = "owner:local-ipc";
fn ward_write_audit_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn threads_scheduler_pass_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Hang guard for test handshakes: it only turns a wedged worker into a
/// readable failure, and every wait on it is for a signal that must arrive.
/// A worker reaches its pause through the process-wide Ward write/audit lock,
/// which other tests in this binary also use. Even with deliberate pauses
/// scheduled separately, the guard must clear ordinary lock contention and
/// scheduler jitter (#1811).
#[cfg(test)]
const TEST_SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(test)]
#[derive(Default)]
struct DirectApplyPauseState {
    reached: bool,
    released: bool,
    watchdog_expired: bool,
    fail_audit_directory_sync: bool,
    /// Set when a traced worker returns without reaching the pause.
    worker_returned: Option<String>,
}

#[cfg(test)]
struct DirectApplyPause {
    state: Mutex<DirectApplyPauseState>,
    changed: std::sync::Condvar,
    /// Checkpoints the traced worker passed, for the guard's failure message.
    phases: std::sync::Arc<crate::threads_clock::request_diagnostics::test_recorder::PhaseLog>,
}

#[cfg(test)]
impl DirectApplyPause {
    fn wait_until_reached(&self, description: &str) {
        self.wait_until_reached_within(description, TEST_SYNC_TIMEOUT);
    }

    /// Wait for the worker to reach the pre-audit pause.
    ///
    /// The timeout is a hang guard, not a latency claim (#1811). When it
    /// expires, the panic lists the checkpoints the traced worker passed, so
    /// a starved run shows where it stalled. A traced worker that returns
    /// early fails the wait at once with its response instead of a timeout.
    fn wait_until_reached_within(&self, description: &str, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        let mut state = self.state.lock().expect("direct apply pause lock poisoned");
        while !state.reached && !state.watchdog_expired {
            if let Some(returned) = state.worker_returned.take() {
                drop(state);
                panic!(
                    "{description}: the worker returned before reaching the pause: {returned}\n\
                     phases:\n{}",
                    self.phases.render()
                );
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                drop(state);
                self.panic_timed_out(description, timeout);
            }
            let (next, _) = self
                .changed
                .wait_timeout(state, remaining)
                .expect("direct apply pause lock poisoned");
            state = next;
        }
        let watchdog_expired = state.watchdog_expired;
        drop(state);
        assert!(
            !watchdog_expired,
            "direct apply pre-audit pause watchdog expired before {description}"
        );
    }

    fn panic_timed_out(&self, description: &str, timeout: std::time::Duration) -> ! {
        panic!(
            "timed out after {timeout:?} waiting for {description}\nphases:\n{}",
            self.phases.render()
        );
    }

    fn worker_returned(&self, summary: String) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !state.reached {
            state.worker_returned = Some(summary);
            self.changed.notify_all();
        }
    }

    fn release(&self) {
        let mut state = self.state.lock().expect("direct apply pause lock poisoned");
        let watchdog_expired = state.watchdog_expired;
        state.released = true;
        self.changed.notify_all();
        drop(state);
        assert!(
            !watchdog_expired,
            "direct apply pre-audit pause watchdog expired before release"
        );
    }

    fn release_for_cleanup(&self) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.released = true;
        self.changed.notify_all();
    }
}

// A paused writer holds the process-wide Ward lock even across unrelated
// homes. Schedule only the controllers that install a pause, before they
// spawn workers or start their hang guards. Workers never take this mutex.
#[cfg(test)]
static DIRECT_APPLY_PAUSE_FIXTURE: Mutex<()> = Mutex::new(());

#[cfg(test)]
struct DirectApplyPauseGuard {
    key: (PathBuf, String),
    pause: std::sync::Arc<DirectApplyPause>,
    _fixture: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl DirectApplyPauseGuard {
    fn wait_until_reached(&self, description: &str) {
        self.pause.wait_until_reached(description);
    }

    fn release(&self) {
        self.pause.release();
    }

    fn fail_audit_directory_sync(&self) {
        self.pause.state.lock().unwrap().fail_audit_directory_sync = true;
    }

    /// Wrap the worker that should reach this pause.
    ///
    /// The worker records its checkpoints into the pause's phase log, and
    /// reports its response if it returns while the test is still waiting.
    fn traced(
        &self,
        work: impl FnOnce() -> Result<ApiResponse> + Send + 'static,
    ) -> impl FnOnce() -> Result<ApiResponse> + Send + 'static {
        let pause = std::sync::Arc::clone(&self.pause);
        move || {
            let recording = pause.phases.record_on_this_thread();
            pause.phases.note("worker-start");
            let result = work();
            pause.phases.note("worker-returned");
            drop(recording);
            pause.worker_returned(match &result {
                Ok(response) => format!(
                    "status {} body {}",
                    response.status,
                    response.body.chars().take(400).collect::<String>()
                ),
                Err(error) => format!("error {error:#}"),
            });
            result
        }
    }
}

#[cfg(test)]
impl Drop for DirectApplyPauseGuard {
    fn drop(&mut self) {
        self.pause.release_for_cleanup();
        if let Ok(mut pauses) = direct_apply_pauses().lock() {
            let installed_pause = pauses
                .get(&self.key)
                .is_some_and(|pause| std::sync::Arc::ptr_eq(pause, &self.pause));
            if installed_pause {
                pauses.remove(&self.key);
            }
        }
    }
}

#[cfg(test)]
type DirectApplyPauseMap =
    Mutex<std::collections::HashMap<(PathBuf, String), std::sync::Arc<DirectApplyPause>>>;

#[cfg(test)]
fn direct_apply_pauses() -> &'static DirectApplyPauseMap {
    static PAUSES: OnceLock<DirectApplyPauseMap> = OnceLock::new();
    PAUSES.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn set_direct_apply_pause(coven_home: &Path, familiar_id: &str) -> DirectApplyPauseGuard {
    // This mutex protects no data. A failed fixture cleans up in Drop and
    // must not poison every subsequent test using a different home.
    let fixture = DIRECT_APPLY_PAUSE_FIXTURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (coven_home.to_path_buf(), familiar_id.to_owned());
    let pause = std::sync::Arc::new(DirectApplyPause {
        state: Mutex::new(DirectApplyPauseState::default()),
        changed: std::sync::Condvar::new(),
        phases: crate::threads_clock::request_diagnostics::test_recorder::PhaseLog::new(),
    });
    direct_apply_pauses()
        .lock()
        .expect("direct apply pauses lock poisoned")
        .insert(key.clone(), std::sync::Arc::clone(&pause));
    DirectApplyPauseGuard {
        key,
        pause,
        _fixture: fixture,
    }
}

#[cfg(test)]
type DirectApplyLockProbeMap =
    Mutex<std::collections::HashMap<(PathBuf, String), std::sync::mpsc::Sender<bool>>>;

#[cfg(test)]
type ProposalWriteLockProbeMap =
    Mutex<std::collections::HashMap<(PathBuf, String), std::sync::mpsc::Sender<bool>>>;

#[cfg(test)]
type DirectAuditStoreFailureSet = Mutex<std::collections::HashSet<PathBuf>>;

#[cfg(test)]
fn direct_apply_lock_probes() -> &'static DirectApplyLockProbeMap {
    static PROBES: OnceLock<DirectApplyLockProbeMap> = OnceLock::new();
    PROBES.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn proposal_write_lock_probes() -> &'static ProposalWriteLockProbeMap {
    static PROBES: OnceLock<ProposalWriteLockProbeMap> = OnceLock::new();
    PROBES.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn direct_audit_store_failures() -> &'static DirectAuditStoreFailureSet {
    static FAILURES: OnceLock<DirectAuditStoreFailureSet> = OnceLock::new();
    FAILURES.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

#[cfg(test)]
fn set_direct_audit_store_failure(store_path: PathBuf) {
    direct_audit_store_failures()
        .lock()
        .expect("direct audit store failures lock poisoned")
        .insert(store_path);
}

#[cfg(test)]
fn maybe_fail_direct_audit_store_verification(store_path: &Path) -> Result<()> {
    if direct_audit_store_failures()
        .lock()
        .expect("direct audit store failures lock poisoned")
        .remove(store_path)
    {
        anyhow::bail!("injected direct audit store verification failure");
    }
    Ok(())
}

#[cfg(not(test))]
fn maybe_fail_direct_audit_store_verification(_store_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
fn set_direct_apply_lock_probe(
    coven_home: &Path,
    familiar_id: &str,
) -> std::sync::mpsc::Receiver<bool> {
    let (sender, receiver) = std::sync::mpsc::channel();
    direct_apply_lock_probes()
        .lock()
        .expect("direct apply lock probes poisoned")
        .insert((coven_home.to_path_buf(), familiar_id.to_owned()), sender);
    receiver
}

#[cfg(test)]
fn set_proposal_write_lock_probe(
    coven_home: &Path,
    proposal_id: &str,
) -> std::sync::mpsc::Receiver<bool> {
    let (sender, receiver) = std::sync::mpsc::channel();
    proposal_write_lock_probes()
        .lock()
        .expect("proposal write lock probes poisoned")
        .insert((coven_home.to_path_buf(), proposal_id.to_owned()), sender);
    receiver
}

#[cfg(test)]
fn recv_test_signal<T>(receiver: std::sync::mpsc::Receiver<T>, description: &str) -> Result<T> {
    receiver
        .recv_timeout(TEST_SYNC_TIMEOUT)
        .with_context(|| format!("timed out after {TEST_SYNC_TIMEOUT:?} waiting for {description}"))
}

#[cfg(test)]
fn maybe_probe_direct_apply_lock(coven_home: &Path, familiar_id: &str) {
    let sender = direct_apply_lock_probes()
        .lock()
        .expect("direct apply lock probes poisoned")
        .remove(&(coven_home.to_path_buf(), familiar_id.to_owned()));
    let Some(sender) = sender else {
        return;
    };
    let is_held = match ward_write_audit_lock().try_lock() {
        Ok(guard) => {
            drop(guard);
            false
        }
        Err(std::sync::TryLockError::WouldBlock) => true,
        Err(std::sync::TryLockError::Poisoned(_)) => {
            panic!("direct Ward apply lock is poisoned")
        }
    };
    let _ = sender.send(is_held);
}

#[cfg(not(test))]
fn maybe_probe_direct_apply_lock(_coven_home: &Path, _familiar_id: &str) {}

#[cfg(test)]
fn maybe_probe_proposal_write_lock(coven_home: &Path, proposal_id: &str) {
    let sender = proposal_write_lock_probes()
        .lock()
        .expect("proposal write lock probes poisoned")
        .remove(&(coven_home.to_path_buf(), proposal_id.to_owned()));
    let Some(sender) = sender else {
        return;
    };
    let is_held = match ward_write_audit_lock().try_lock() {
        Ok(guard) => {
            drop(guard);
            false
        }
        Err(std::sync::TryLockError::WouldBlock) => true,
        Err(std::sync::TryLockError::Poisoned(_)) => {
            panic!("proposal decision lock is poisoned")
        }
    };
    let _ = sender.send(is_held);
}

#[cfg(not(test))]
fn maybe_probe_proposal_write_lock(_coven_home: &Path, _proposal_id: &str) {}

#[cfg(test)]
fn maybe_pause_direct_apply_before_audit(coven_home: &Path, familiar_id: &str) {
    let pause = direct_apply_pauses()
        .lock()
        .expect("direct apply pauses lock poisoned")
        .remove(&(coven_home.to_path_buf(), familiar_id.to_owned()));
    let Some(pause) = pause else {
        return;
    };
    let mut state = pause
        .state
        .lock()
        .expect("direct apply pause lock poisoned");
    pause.phases.note("pre-audit-pause-reached");
    state.reached = true;
    pause.changed.notify_all();
    let deadline = std::time::Instant::now() + TEST_SYNC_TIMEOUT;
    while !state.released {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            state.watchdog_expired = true;
            pause.changed.notify_all();
            return;
        }
        let (next, timeout) = pause
            .changed
            .wait_timeout(state, remaining)
            .expect("direct apply pause lock poisoned");
        state = next;
        if timeout.timed_out() && !state.released {
            state.watchdog_expired = true;
            pause.changed.notify_all();
            return;
        }
    }
    if state.fail_audit_directory_sync {
        crate::durable_fs::fail_next_directory_sync();
    }
}

#[cfg(not(test))]
fn maybe_pause_direct_apply_before_audit(_coven_home: &Path, _familiar_id: &str) {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProposalDecisionFailpoint {
    ClaimBeforeValidation,
    ApplyIntentBeforeWrite,
    ApplyBeforeAudit,
    AuditBeforeCleanup,
}

#[cfg(test)]
fn proposal_decision_failpoint(
) -> &'static Mutex<std::collections::HashMap<String, ProposalDecisionFailpoint>> {
    static FAILPOINTS: OnceLock<
        Mutex<std::collections::HashMap<String, ProposalDecisionFailpoint>>,
    > = OnceLock::new();
    FAILPOINTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn set_proposal_decision_failpoint(failpoint: Option<(ProposalDecisionFailpoint, String)>) {
    let mut failpoints = proposal_decision_failpoint()
        .lock()
        .expect("proposal decision failpoint lock poisoned");
    match failpoint {
        Some((checkpoint, proposal_id)) => {
            failpoints.insert(proposal_id, checkpoint);
        }
        None => failpoints.clear(),
    }
}

#[cfg(test)]
struct ProposalBaselineCommitMutation {
    familiar_id: String,
    surface: String,
    entry_hash: Vec<u8>,
}

#[cfg(test)]
fn proposal_baseline_commit_mutations(
) -> &'static Mutex<std::collections::HashMap<String, ProposalBaselineCommitMutation>> {
    static MUTATIONS: OnceLock<
        Mutex<std::collections::HashMap<String, ProposalBaselineCommitMutation>>,
    > = OnceLock::new();
    MUTATIONS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn set_proposal_baseline_commit_mutation(
    proposal_id: String,
    familiar_id: String,
    surface: String,
    entry_hash: Vec<u8>,
) {
    proposal_baseline_commit_mutations()
        .lock()
        .expect("proposal baseline mutation lock poisoned")
        .insert(
            proposal_id,
            ProposalBaselineCommitMutation {
                familiar_id,
                surface,
                entry_hash,
            },
        );
}

fn maybe_mutate_proposal_baseline_before_commitment(
    conn: &rusqlite::Connection,
    proposal_id: &str,
) -> Result<()> {
    #[cfg(test)]
    {
        let mutation = proposal_baseline_commit_mutations()
            .lock()
            .expect("proposal baseline mutation lock poisoned")
            .remove(proposal_id);
        if let Some(mutation) = mutation {
            let changed = conn.execute(
                "INSERT INTO ward_manifest (familiar_id, surface, manifest_id, entry_hash)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(familiar_id, surface) DO UPDATE
                 SET entry_hash = excluded.entry_hash",
                rusqlite::params![
                    mutation.familiar_id,
                    mutation.surface,
                    uuid::Uuid::nil().to_string(),
                    mutation.entry_hash
                ],
            )?;
            anyhow::ensure!(
                changed == 1,
                "proposal baseline mutation did not match one manifest row"
            );
        }
    }
    #[cfg(not(test))]
    let _ = (conn, proposal_id);
    Ok(())
}

fn recovery_authorization(
    _proposal_id: &str,
    authorization: &ward::Authorization,
) -> ward::Authorization {
    authorization.clone()
}

fn maybe_fail_proposal_decision(
    checkpoint: ProposalDecisionFailpoint,
    proposal_id: &str,
) -> Result<()> {
    #[cfg(test)]
    {
        let mut failpoints = proposal_decision_failpoint()
            .lock()
            .expect("proposal decision failpoint lock poisoned");
        if failpoints.get(proposal_id) == Some(&checkpoint) {
            failpoints.remove(proposal_id);
            anyhow::bail!("injected proposal decision interruption at {checkpoint:?}");
        }
    }
    #[cfg(not(test))]
    let _ = (checkpoint, proposal_id);
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventCursor {
    pub after_seq: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventsResponse {
    pub events: Vec<store::EventRecord>,
    pub next_cursor: Option<EventCursor>,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPageResponse {
    pub sessions: Vec<store::SessionRecord>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLaunch {
    /// Request incremental assistant text in addition to complete stream messages.
    pub stream_text: bool,
    pub id: String,
    pub project_root: String,
    pub cwd: String,
    pub harness: String,
    /// Optional provider-qualified model id (for example
    /// `openai/gpt-5.6-sol`). The runtime keeps the provider prefix here and
    /// lets the harness adapter apply its declared strip-provider or preserve
    /// transform for the underlying CLI.
    pub model: Option<String>,
    pub launch_mode: HarnessLaunchMode,
    pub launch_policy: Option<LaunchPolicy>,
    pub prompt: String,
    pub title: String,
    pub conversation: Option<ConversationHint>,
    /// Caller-supplied id used to group this session with other turns of the
    /// same chat conversation in `/sessions`. Independent of the harness
    /// CLI's own session-resume mechanism (see `ConversationHint`); the
    /// chat layer typically passes a chat-generated UUID stable for the
    /// lifetime of the conversation. `None` = ungrouped (one-off run).
    pub conversation_id: Option<String>,
    /// Optional familiar id (e.g. `"charm"`) whose identity should be injected
    /// into the harness invocation. The daemon resolves this to a `FamiliarContext`
    /// using the local familiars config and passes it to the harness arg builder.
    /// `None` = no identity injection (backwards-compatible default).
    pub familiar_id: Option<String>,
    /// Optional id of the familiar that spawned this session (i.e. the caller in
    /// a `sessions_spawn` / `sessions_send` delegation). When set alongside
    /// `familiar_id`, the daemon records the delegation as a Coven Call.
    /// `None` = direct user launch, not a delegation.
    pub caller_familiar_id: Option<String>,
}

#[derive(Debug)]
pub enum SessionEventBoundaryError {
    Runtime(anyhow::Error),
    Coordination(anyhow::Error),
    Persistence(anyhow::Error),
}

pub type SessionEventBoundaryResult = std::result::Result<(), SessionEventBoundaryError>;

/// Privacy-safe post-adoption disposition for established runtime ownership
/// whose immediate `created -> running` publication could not be persisted.
#[derive(Debug)]
pub(crate) struct RuntimeOwnershipPublicationError;

impl std::fmt::Display for RuntimeOwnershipPublicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("established runtime ownership could not be published")
    }
}

impl std::error::Error for RuntimeOwnershipPublicationError {}

#[derive(Debug)]
pub(crate) struct RuntimeLaunchAdmissionClosedError;

impl std::fmt::Display for RuntimeLaunchAdmissionClosedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("daemon is shutting down; refusing to launch a new live session")
    }
}

impl std::error::Error for RuntimeLaunchAdmissionClosedError {}

/// A Runtime Authority launch the runtime refused before starting anything,
/// with the authority profile code it is recorded under.
#[derive(Debug)]
pub(crate) struct RuntimeAuthorityLaunchRefused {
    pub code: crate::automations::contract::authority::AuthorityProfileErrorCode,
    pub detail: String,
}

impl std::fmt::Display for RuntimeAuthorityLaunchRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED}: {}",
            self.detail
        )
    }
}

impl std::error::Error for RuntimeAuthorityLaunchRefused {}

pub(crate) const RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED: &str =
    "runtime does not accept automation authority projections; no process started";

pub trait SessionRuntime {
    fn registration_writer(&self) -> Option<&store::registration::RegistrationWriter> {
        None
    }

    fn store_pool(&self) -> Option<&store::pool::StorePool> {
        None
    }

    fn host_worker(&self) -> Option<&crate::host_sync::Workers> {
        None
    }
    fn launch_session(&self, launch: &SessionLaunch) -> Result<()>;
    fn launch_session_with_writer(
        &self,
        launch: &SessionLaunch,
        writer: crate::maintenance_gate::WriterLease,
    ) -> Result<()> {
        drop(writer);
        self.launch_session(launch)
    }
    /// Launch with harness startup confirmation for durable main-session binding.
    fn launch_main_session(
        &self,
        _launch: &SessionLaunch,
        _writer: Option<crate::maintenance_gate::WriterLease>,
    ) -> Result<crate::main_session_start::StartupOutcome> {
        anyhow::bail!("runtime does not support main-session startup observation")
    }

    /// Launch a durably adopted session and publish runtime ownership at the
    /// implementation's exact establishment boundary.
    ///
    /// The default preserves fake/runtime adapter behavior by publishing after
    /// a successful launch return, or before propagating the typed disposition
    /// that says cleanup may have retained ownership. Live runtimes override
    /// this to publish immediately after cancellation registration and before
    /// initial prompt delivery.
    fn launch_adopted_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        let result = match writer {
            Some(writer) => self.launch_session_with_writer(launch, writer),
            None => self.launch_session(launch),
        };
        let retained = result.as_ref().err().is_some_and(|error| {
            error
                .downcast_ref::<crate::daemon::RuntimeOwnershipRetainedError>()
                .is_some()
        });
        if result.is_ok() || retained {
            ownership_established()?;
        }
        result
    }
    /// Launches an adopted session whose complete process tree must be
    /// strictly contained before execution. Automation deadlines use this
    /// path so a successful kill is also a quiescence proof.
    fn launch_contained_adopted_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        self.launch_adopted_session(launch, writer, ownership_established)
    }
    /// Reports whether this runtime accepts the bounded Runtime Authority
    /// projection supplied to automation launches.
    fn accepts_automation_authority_projection(&self) -> bool {
        false
    }
    /// Checks, before any Threads decision is made or consumed, that this
    /// runtime could launch `envelope` on `harness` now, so a refusal burns
    /// no decision. By default only an envelope the daemon launches from its
    /// arguments passes; a runtime that runs the scoped read service also
    /// checks what admission needs before a decision.
    fn preflight_authority_launch(
        &self,
        _harness: &str,
        envelope: &'static crate::automations::runtime_envelope::RuntimeEnvelope,
    ) -> Result<()> {
        anyhow::ensure!(
            crate::automations::runtime_envelope::is_launchable(envelope),
            RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED
        );
        Ok(())
    }
    /// Launches an automation session with the bounded authority evidence that
    /// the execution consumer is permitted to observe.
    ///
    /// Runtimes must explicitly opt in before accepting authority-bound work.
    /// This keeps a newly activated Runtime Authority adapter from silently
    /// dropping the projection and launching with ambient authority.
    fn launch_authorized_contained_adopted_session(
        &self,
        launch: &SessionLaunch,
        authority: Option<
            &crate::automations::authority_projection::AutomationAuthorityConsumerProjection,
        >,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        if authority.is_some() {
            anyhow::bail!(RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED);
        }
        self.launch_contained_adopted_session(launch, writer, ownership_established)
    }
    /// Whether the registered process accepts another conversation turn.
    /// `None` means no live process; `Some(false)` is a live one-shot or PTY.
    /// Runtimes must opt in rather than infer this from the harness name.
    fn live_session_accepts_turn(&self, _session_id: &str) -> Result<Option<bool>> {
        // Unknown implementations cannot prove either safe input or absence.
        Ok(Some(false))
    }

    /// Whether a live stream has completed all submitted turns. Unknown
    /// runtimes must keep unsolicited notices queued.
    fn live_session_is_idle(&self, _session_id: &str) -> Result<bool> {
        Ok(false)
    }

    fn send_input(&self, session_id: &str, payload: &Value) -> Result<()>;
    fn kill_session(&self, session_id: &str) -> Result<()>;

    fn with_session_event_boundary(
        &self,
        _session_id: &str,
        _kind: &str,
        _payload: &Value,
        _request_adoption_id: Option<&str>,
        _action: &mut dyn FnMut() -> SessionEventBoundaryResult,
    ) -> Option<SessionEventBoundaryResult> {
        None
    }

    fn record_session_event(
        &self,
        _session_id: &str,
        _kind: &str,
        _payload: &Value,
    ) -> Option<Result<()>> {
        None
    }

    /// `None` keeps writerless runtimes on the direct-insertion path.
    fn can_record_session_event(
        &self,
        _session_id: &str,
        _kind: &str,
        _payload: &Value,
    ) -> Option<Result<bool>> {
        None
    }

    fn event_writer_health(&self) -> Option<crate::event_writer::EventWriterHealth> {
        None
    }

    fn adoption_resolution_health(&self) -> Option<crate::adoption_resolution::ResolutionHealth> {
        None
    }
}

pub struct NoopSessionRuntime;

impl SessionRuntime for NoopSessionRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        Ok(())
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

fn health_response_with_hub(
    coven_home: &Path,
    daemon: Option<DaemonStatus>,
    event_writer: Option<crate::event_writer::EventWriterHealth>,
    authority: RequestAuthority,
    resolution: Option<crate::adoption_resolution::ResolutionHealth>,
) -> HealthResponse {
    let mut response = health_response_for_authority(daemon, authority);
    if authority.allows_adoption_resolution() {
        if let Some(ready) = resolution.filter(|ready| ready.valid()) {
            response.capabilities.adoption_resolution_contracts = vec![ready.contract.to_owned()];
            response.capabilities.adoption_resolution_authority_id = Some(ready.authority_id);
            response.capabilities.adoption_resolution_retention = Some(ready.retention.to_owned());
        }
    }
    if let Ok(summary) = crate::hub::hub_health_summary(coven_home) {
        response.hub = serde_json::from_value(summary).ok();
    }
    response.storage = Some(
        store::cached_storage_health(coven_home, event_writer.as_ref()).unwrap_or_else(|error| {
            store::unavailable_storage_health(coven_home, error, None, event_writer.as_ref())
        }),
    );
    response.event_writer = event_writer;
    response
}

fn hub_mutation_response(
    coven_home: &Path,
    operation: impl FnOnce() -> Result<ApiResponse>,
) -> Result<ApiResponse> {
    crate::hub::with_status_mutation(coven_home, operation)
}

#[allow(dead_code)]
pub fn handle_request(
    method: &str,
    path: &str,
    coven_home: &Path,
    daemon: Option<DaemonStatus>,
) -> Result<ApiResponse> {
    handle_request_with_body(method, path, coven_home, daemon, None)
}

pub fn handle_request_with_body(
    method: &str,
    path: &str,
    coven_home: &Path,
    daemon: Option<DaemonStatus>,
    body: Option<&str>,
) -> Result<ApiResponse> {
    handle_request_with_runtime(method, path, coven_home, daemon, body, &NoopSessionRuntime)
}

/// Fixed, request-local observations for the conformance clock. The observer
/// never receives request data and has no role in deciding the response.
pub(crate) enum ActionPhase {
    StoreOpen,
    StoreReady,
    RouteStart,
    RouteEnd,
    WakeStart,
    WakeEnd,
}

pub(crate) fn handle_request_with_body_at(
    method: &str,
    path: &str,
    coven_home: &Path,
    daemon: Option<DaemonStatus>,
    body: Option<&str>,
    automation_recorded_at: &str,
    observe: &mut dyn FnMut(ActionPhase),
) -> Result<ApiResponse> {
    handle_request_with_runtime_authority_and_automation_time(
        method,
        path,
        coven_home,
        daemon,
        body,
        &NoopSessionRuntime,
        RequestExecutionContext {
            authority: RequestAuthority::OwnerLocalIpc,
            automation_recorded_at: Some(automation_recorded_at),
            action_observer: Some(observe),
            owner_ipc: None,
        },
    )
}

pub fn handle_request_with_runtime(
    method: &str,
    path: &str,
    coven_home: &Path,
    daemon: Option<DaemonStatus>,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
) -> Result<ApiResponse> {
    handle_request_with_runtime_and_authority(
        method,
        path,
        coven_home,
        daemon,
        body,
        runtime,
        RequestAuthority::OwnerLocalIpc,
    )
}

pub(crate) fn handle_request_with_runtime_and_authority(
    method: &str,
    path: &str,
    coven_home: &Path,
    daemon: Option<DaemonStatus>,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    authority: RequestAuthority,
) -> Result<ApiResponse> {
    handle_request_with_runtime_authority_and_automation_time(
        method,
        path,
        coven_home,
        daemon,
        body,
        runtime,
        RequestExecutionContext {
            authority,
            automation_recorded_at: None,
            action_observer: None,
            owner_ipc: None,
        },
    )
}

/// The daemon's entry point. `owner_ipc` is present only for a request the
/// daemon accepted on its owner-gated local IPC socket. Routes that act as the
/// owner require it, not merely `RequestAuthority::OwnerLocalIpc`, which every
/// in-process entry point above assumes by default (coven#1951 review I1).
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_daemon_request(
    method: &str,
    path: &str,
    coven_home: &Path,
    daemon: Option<DaemonStatus>,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    authority: RequestAuthority,
    owner_ipc: Option<&crate::daemon::OwnerIpcConnection>,
) -> Result<ApiResponse> {
    handle_request_with_runtime_authority_and_automation_time(
        method,
        path,
        coven_home,
        daemon,
        body,
        runtime,
        RequestExecutionContext {
            authority,
            automation_recorded_at: None,
            action_observer: None,
            owner_ipc,
        },
    )
}

struct RequestExecutionContext<'a> {
    authority: RequestAuthority,
    automation_recorded_at: Option<&'a str>,
    action_observer: Option<&'a mut dyn FnMut(ActionPhase)>,
    /// Present only for a request accepted on the owner IPC socket.
    owner_ipc: Option<&'a crate::daemon::OwnerIpcConnection>,
}

fn handle_request_with_runtime_authority_and_automation_time(
    method: &str,
    path: &str,
    coven_home: &Path,
    daemon: Option<DaemonStatus>,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    context: RequestExecutionContext<'_>,
) -> Result<ApiResponse> {
    // Any route that creates a session in a root a dispatch holds answers
    // `409 project_root_reserved`, including one that does not map the
    // store's refusal itself (#2095).
    crate::dispatch::or_reserved(route_request(
        method, path, coven_home, daemon, body, runtime, context,
    ))
    .map(|outcome| outcome.unwrap_or_else(|response| response))
}

fn route_request(
    method: &str,
    path: &str,
    coven_home: &Path,
    daemon: Option<DaemonStatus>,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    context: RequestExecutionContext<'_>,
) -> Result<ApiResponse> {
    let o4_deadline = std::time::Instant::now() + crate::daemon::SOCKET_IO_TIMEOUT;
    let RequestExecutionContext {
        authority,
        automation_recorded_at,
        mut action_observer,
        owner_ipc,
    } = context;
    let (route, query) = split_path_query(path);
    let route = match normalize_api_route(route) {
        ApiRoute::Route(route) => route,
        ApiRoute::Unsupported(version) => {
            return api_error(
                404,
                "invalid_request",
                "Unsupported API version.",
                Some(json!({
                    "apiVersion": version,
                    "supportedApiVersions": crate::api_routes::SUPPORTED_API_ROUTE_VERSIONS,
                })),
            );
        }
        ApiRoute::Malformed => {
            return api_error(404, "not_found", "Route not found.", None);
        }
    };
    if route.starts_with("/attribution/") {
        // Reply attribution (coven#1962) is served under a versioned path
        // only, and a caller without access gets its one refusal before any
        // other request screen can answer differently.
        if !path.starts_with("/api/") {
            return api_error(404, "not_found", "Route not found.", None);
        }
        if !authority.allows_reply_attribution() {
            return crate::reply_attribution_routes::not_found();
        }
    }
    if route.starts_with("/adoption-resolution/")
        && !path.starts_with("/api/v1/adoption-resolution/")
    {
        return api_error(404, "not_found", "Route not found.", None);
    }
    if let Some(response) = crate::adoption_resolution::api::dispatch(
        method,
        route.as_ref(),
        coven_home,
        body,
        runtime,
        authority,
        o4_deadline,
    ) {
        return response;
    }
    if let Some(rejection) =
        crate::chat_context_admission::reject_api_intent(method, route.as_ref(), body, authority)?
    {
        return Ok(rejection);
    }
    match (method, route.as_ref()) {
        ("GET", "/api-version") => json_response(
            200,
            &json!({
                "apiVersion": crate::api_routes::COVEN_API_ROUTE_VERSION,
                "supportedApiVersions": crate::api_routes::SUPPORTED_API_ROUTE_VERSIONS,
            }),
        ),
        ("GET", "/health") => json_response(
            200,
            &health_response_with_hub(
                coven_home,
                daemon,
                runtime.event_writer_health(),
                authority,
                runtime.adoption_resolution_health(),
            ),
        ),
        (_, route) if route.starts_with("/host/") => {
            if authority != RequestAuthority::OwnerLocalIpc {
                return api_error(
                    403,
                    "owner_local_required",
                    "Host sync requires owner-local IPC.",
                    None,
                );
            }
            let Some(worker) = runtime.host_worker() else {
                return api_error(503, "unavailable", "Host sync worker is unavailable.", None);
            };
            worker.route(method, route, body)
        }
        ("GET", "/capabilities") => json_response(200, &control_plane::capabilities()),
        ("GET", "/session-policy") => crate::session_policy::discovery_response(),
        ("POST", "/sessions/restricted") => crate::session_policy::restricted_response(
            body.map(str::as_bytes),
            authority,
            UtcTime::now().timestamp_millis(),
        ),
        ("POST", "/afs/sessions") => afs_create(coven_home, body),
        ("GET", "/afs/sessions") => afs_list(coven_home),
        ("GET", p) if p.starts_with("/afs/sessions/") && p.ends_with("/receipt") => {
            if authority != RequestAuthority::OwnerLocalIpc || !path.starts_with("/api/v1/") {
                return api_error(404, "not_found", "Route not found.", None);
            }
            let Some((id, Some(action))) = afs_target(p) else {
                return api_error(404, "not_found", "Route not found.", None);
            };
            let Some(session) = query
                .and_then(|q| decoded_query_param(q, "sessionId"))
                .filter(|_| action == "receipt")
            else {
                return api_error(400, "invalid_request", "A sessionId is required.", None);
            };
            match crate::afs::AfsStore::new(coven_home).receipt(&id, &session) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            }
        }
        ("GET", p) if p.starts_with("/afs/sessions/") => afs_read(coven_home, p, query),
        ("POST", p) if p.starts_with("/afs/sessions/") => afs_write(coven_home, p, body),
        ("DELETE", p) if p.starts_with("/afs/sessions/") => afs_delete(coven_home, p),
        ("GET", "/overview") => overview_response_with_pool(coven_home, runtime.store_pool()),
        ("POST", "/actions") => {
            let payload = match parse_body(body) {
                Ok(payload) => payload,
                Err(error) => {
                    return json_response(
                        400,
                        &control_plane::rejected_action("(unknown)", error.to_string()),
                    );
                }
            };
            if let Some(rejection) =
                control_plane::automation_transport_rejection(&payload, authority)
            {
                return json_response(rejection.0, &rejection.1);
            }
            if payload.get("action").and_then(Value::as_str).map(str::trim)
                == Some(crate::automations::doctor::ACTION)
            {
                let (status, response) =
                    control_plane::doctor_existing_store(&store_path(coven_home));
                return json_response(status, &response);
            }
            let mut observe = |phase| {
                if let Some(observer) = &mut action_observer {
                    observer(phase);
                }
            };
            observe(ActionPhase::StoreOpen);
            let conn = match store::open_store(&store_path(coven_home)) {
                Ok(conn) => conn,
                Err(error) => {
                    return json_response(
                        500,
                        &control_plane::rejected_action(
                            "(unknown)",
                            format!("store unavailable: {error:#}"),
                        ),
                    );
                }
            };
            observe(ActionPhase::StoreReady);
            // Grants follow the transport that actually authenticated the request.
            let command_authority = match authority {
                RequestAuthority::OwnerLocalIpc => {
                    crate::automations::owner_grants::CommandAuthority::OwnerLocal
                }
                RequestAuthority::Tcp => {
                    crate::automations::owner_grants::CommandAuthority::Unauthenticated
                }
            };
            if payload
                .get("action")
                .and_then(Value::as_str)
                .is_some_and(|action| {
                    action
                        .trim()
                        .starts_with(crate::familiar_ledger::ACTION_PREFIX)
                })
            {
                let (status, response) = crate::familiar_ledger::route(
                    &payload,
                    &conn,
                    coven_home,
                    command_authority,
                    UtcTime::now(),
                );
                return json_response(status, &response);
            }
            observe(ActionPhase::RouteStart);
            let (status, response) = match automation_recorded_at {
                Some(recorded_at) => control_plane::route_action_at(
                    payload,
                    &conn,
                    runtime,
                    recorded_at,
                    command_authority,
                ),
                None => control_plane::route_action_with_authority(
                    payload,
                    &conn,
                    runtime,
                    command_authority,
                ),
            };
            observe(ActionPhase::RouteEnd);
            if status == 200
                && response.accepted
                && matches!(
                    response.action.as_str(),
                    "coven.automations.create"
                        | "coven.automations.update"
                        | "coven.automations.delete"
                        | "coven.automations.definition.create.v1"
                        | "coven.automations.definition.revise.v1"
                        | "coven.automations.definition.activate.v1"
                        | "coven.automations.definition.pause.v1"
                        | "coven.automations.definition.tombstone.v1"
                        | "coven.automations.run.cancel.v1"
                        | "coven.automations.occurrence.recover.v1"
                        | "coven.automations.occurrence.runNow.v1"
                        | "coven.automations.occurrence.cancel.v1"
                        | "coven.automations.attempt.cancel.v1"
                        | "coven.automations.attempt.retry.v1"
                        | "coven.automations.run"
                        | "coven.automations.tick"
                        | "coven.automations.unquarantine"
                )
            {
                observe(ActionPhase::WakeStart);
                crate::automations::daemon_tick::wake_automations_scheduler(coven_home);
                observe(ActionPhase::WakeEnd);
            }
            json_response(status, &response)
        }
        ("POST", "/cast") => submit_cast(coven_home, body, runtime),
        ("GET", "/cast-codes") => cast_codes_response(),
        // Filesystem-backed reads under ~/.coven/. Missing files return [].
        ("GET", "/familiars") => {
            json_response(200, &crate::cockpit_sources::read_familiars(coven_home)?)
        }
        ("PUT", path) if path.starts_with("/familiars/") && path.ends_with("/icon") => {
            let id = path
                .trim_start_matches("/familiars/")
                .trim_end_matches("/icon");
            update_familiar_icon(coven_home, id, body)
        }
        // The declared Ward surface for one familiar — the read-side twin of
        // the `/edits` write path below (same config, same fail-closed 404s).
        ("GET", path) if path.starts_with("/familiars/") && path.ends_with("/ward") => {
            let id = path
                .trim_start_matches("/familiars/")
                .trim_end_matches("/ward");
            familiar_ward_response(coven_home, id)
        }
        // The Ward-enforced write path into a familiar home. Every write is
        // adjudicated by `ward::Ward::apply` (Gates 1–2, fail-closed, audited).
        ("POST", path) if path.starts_with("/familiars/") && path.ends_with("/edits") => {
            let id = path
                .trim_start_matches("/familiars/")
                .trim_end_matches("/edits");
            apply_familiar_edits(coven_home, id, body, authority)
        }
        // The append-only ward_audit ledger for one familiar — where the
        // /edits write path persists its Gate 4 apply records (#414).
        ("GET", path) if path.starts_with("/familiars/") && path.ends_with("/audit") => {
            let id = path
                .trim_start_matches("/familiars/")
                .trim_end_matches("/audit");
            familiar_audit_response(coven_home, id, query, runtime.store_pool())
        }
        ("GET", "/threads/weaves") => threads_weaves_response(coven_home, runtime.store_pool()),
        (_, path)
            if (path == "/threads/proposals" || path.starts_with("/threads/proposals/"))
                && !authority.allows_ward_proposal_access() =>
        {
            api_error(
                403,
                "transport_forbidden",
                "Ward proposal access requires the owner-gated local IPC transport.",
                Some(json!({
                    "requiredAuthority": "owner_local_ipc",
                    "writeApplied": false,
                })),
            )
        }
        (_, path)
            if (path == "/internal/native-agent/turns"
                || path == "/internal/native-agent/conversations/inspect"
                || path == "/internal/native-agent/invocations/inspect")
                && !authority.allows_native_agent_experiment() =>
        {
            api_error(
                403,
                "transport_forbidden",
                "Internal native-agent experiment routes require the owner-gated local IPC transport.",
                Some(json!({
                    "requiredAuthority": "owner_local_ipc",
                    "writeApplied": false,
                })),
            )
        }
        #[cfg(feature = "threads-test-clock")]
        (_, "/internal/ward/power-loss") if !authority.allows_ward_proposal_access() => api_error(
            403,
            "transport_forbidden",
            "Synthetic Ward power-loss control requires the owner-gated local IPC transport.",
            Some(json!({
                "requiredAuthority": "owner_local_ipc",
                "writeApplied": false,
            })),
        ),
        #[cfg(feature = "threads-test-clock")]
        (_, path)
            if (path == "/internal/threads/test-clock"
                || path == "/internal/threads/test-clock/tick")
                && !authority.allows_ward_proposal_access() =>
        {
            api_error(
                403,
                "transport_forbidden",
                "Deterministic Threads clock control requires the owner-gated local IPC transport.",
                Some(json!({
                    "requiredAuthority": "owner_local_ipc",
                    "writeApplied": false,
                })),
            )
        }
        ("GET", "/threads/proposals") => threads_proposals_response(coven_home, None, query),
        ("GET", path) if path.starts_with("/threads/proposals/") => {
            let id = path.trim_start_matches("/threads/proposals/");
            if Uuid::parse_str(id).is_err() {
                api_error(
                    400,
                    "invalid_request",
                    "Proposal id must be a UUID.",
                    Some(serde_json::json!({ "id": id })),
                )
            } else {
                threads_proposals_response(coven_home, Some(id), None)
            }
        }
        ("POST", path) if path.starts_with("/threads/proposals/") && path.ends_with("/restore") => {
            let Some(owner) = owner_ipc else {
                return api_error(
                    403,
                    "transport_forbidden",
                    "Restoring a proposal requires the owner-gated local IPC transport.",
                    Some(json!({ "requiredAuthority": "owner_local_ipc", "writeApplied": false })),
                );
            };
            let id = path
                .strip_prefix("/threads/proposals/")
                .and_then(|s| s.strip_suffix("/restore"))
                .unwrap_or_default();
            window_recovery::restore(coven_home, id, body, owner)
        }
        // Owner-only: the sole writer of the outcome-unknown close
        // (coven-threads#144 option B). The prefix gate above already refuses
        // every other transport. The owner is taken only from a request the
        // daemon accepted on its owner IPC socket, never from the request and
        // never from an in-process `OwnerLocalIpc` default (coven#1951 I1).
        ("POST", path)
            if path.starts_with("/threads/proposals/")
                && path.ends_with("/close-outcome-unknown") =>
        {
            let id = path
                .trim_start_matches("/threads/proposals/")
                .trim_end_matches("/close-outcome-unknown");
            match owner_ipc.map(owner_outcome_unknown::AuthenticatedOwner::from_owner_ipc) {
                Some(owner) => owner_outcome_unknown::close(coven_home, id, body, owner),
                None => api_error(
                    403,
                    "transport_forbidden",
                    "Closing a veto window as outcome unknown requires the owner-gated local IPC transport.",
                    Some(json!({ "requiredAuthority": "owner_local_ipc", "writeApplied": false })),
                ),
            }
        }
        ("POST", path) if path.starts_with("/threads/proposals/") && path.ends_with("/approve") => {
            let id = path
                .trim_start_matches("/threads/proposals/")
                .trim_end_matches("/approve");
            decide_threads_proposal(coven_home, id, "approve", body)
        }
        ("POST", path) if path.starts_with("/threads/proposals/") && path.ends_with("/reject") => {
            let id = path
                .trim_start_matches("/threads/proposals/")
                .trim_end_matches("/reject");
            decide_threads_proposal(coven_home, id, "reject", body)
        }
        #[cfg(feature = "threads-test-clock")]
        ("POST", "/internal/threads/test-clock") => {
            deterministic_threads_clock_response(coven_home, body)
        }
        #[cfg(feature = "threads-test-clock")]
        ("POST", "/internal/threads/test-clock/tick") => {
            deterministic_threads_tick_response(coven_home, body)
        }
        #[cfg(feature = "threads-test-clock")]
        ("POST", "/internal/ward/power-loss") => ward_power_loss_fixture_response(coven_home, body),
        ("POST", "/internal/native-agent/turns") => {
            crate::native_agent_experiment::handle_turn_request(coven_home, body)
        }
        ("POST", "/internal/native-agent/conversations/inspect") => {
            crate::native_agent_experiment::handle_inspect_conversation(coven_home, body)
        }
        ("POST", "/internal/native-agent/invocations/inspect") => {
            crate::native_agent_experiment::handle_inspect_invocation(coven_home, body)
        }
        ("GET", "/skills") => json_response(200, &crate::cockpit_sources::scan_skills(coven_home)?),
        ("GET", p) if p.starts_with("/skills/eval-loop/") && !p.ends_with("/run") => {
            let familiar_id = p.trim_start_matches("/skills/eval-loop/");
            match crate::eval_loop::get_eval_loop_state(coven_home, familiar_id)? {
                Some(state) => {
                    json_response(200, &serde_json::json!({ "ok": true, "state": state }))
                }
                None => api_error(
                    404,
                    "skill_not_active",
                    "eval-loop skill is not active for this familiar.",
                    Some(serde_json::json!({ "familiarId": familiar_id })),
                ),
            }
        }
        ("POST", p) if p.starts_with("/skills/eval-loop/") && p.ends_with("/run") => {
            let familiar_id = p
                .trim_start_matches("/skills/eval-loop/")
                .trim_end_matches("/run");
            let track = body
                .and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok())
                .and_then(|v| v.get("track").and_then(|t| t.as_str()).map(str::to_string))
                .unwrap_or_else(|| "synthesis".to_string());
            match crate::eval_loop::enqueue_run(coven_home, familiar_id, &track) {
                Ok(spec) => json_response(
                    202,
                    &serde_json::json!({ "ok": true, "runId": spec.run_id, "track": spec.track }),
                ),
                Err(err) => {
                    let msg = err.to_string();
                    if msg.contains("already in progress") {
                        api_error(
                            409,
                            "run_in_progress",
                            &msg,
                            Some(serde_json::json!({ "familiarId": familiar_id })),
                        )
                    } else if msg.contains("track must be") {
                        api_error(400, "invalid_request", &msg, None)
                    } else {
                        Err(err)
                    }
                }
            }
        }
        ("DELETE", p) if p.starts_with("/skills/eval-loop/") && p.ends_with("/run-lock") => {
            let familiar_id = p
                .trim_start_matches("/skills/eval-loop/")
                .trim_end_matches("/run-lock");
            let force = body
                .and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok())
                .and_then(|v| v.get("force").and_then(|force| force.as_bool()))
                .unwrap_or(false);
            match crate::eval_loop::clear_eval_loop_lock(coven_home, familiar_id, force) {
                Ok(cleared) => json_response(
                    200,
                    &serde_json::json!({
                        "ok": true,
                        "cleared": cleared,
                        "familiarId": familiar_id,
                    }),
                ),
                Err(err) => {
                    let msg = err.to_string();
                    if msg.contains("not stale") {
                        api_error(
                            409,
                            "lock_not_stale",
                            &msg,
                            Some(serde_json::json!({ "familiarId": familiar_id })),
                        )
                    } else {
                        Err(err)
                    }
                }
            }
        }
        // Harness-native capability manifests. The bare `/capabilities` path is
        // the control-plane catalog (matched above), so the aggregate lives at
        // the reserved `harnesses` segment.
        ("GET", "/capabilities/harnesses") => {
            let refresh = query.is_some_and(|q| query_param(q, "refresh") == Some("1"));
            json_response(200, &crate::capabilities::get_all(coven_home, refresh))
        }
        ("GET", p) if p.starts_with("/capabilities/") => {
            let harness_id = p.trim_start_matches("/capabilities/");
            let refresh = query.is_some_and(|q| query_param(q, "refresh") == Some("1"));
            match crate::capabilities::get_one(coven_home, harness_id, refresh) {
                Some(m) => json_response(200, &m),
                None => api_error(
                    404,
                    "harness_not_found",
                    "Harness id is not a known capability scan target.",
                    Some(serde_json::json!({ "harnessId": harness_id })),
                ),
            }
        }
        // Coven Calls delegation ledger. A `running` record is checked
        // against its callee session on every read; nothing is written.
        ("GET", "/coven-calls") => {
            let session_id = query.and_then(|q| decoded_query_param(q, "sessionId"));
            let familiar_id = query.and_then(|q| decoded_query_param(q, "familiarId"));
            let calls = report_coven_calls(
                coven_home,
                crate::coven_calls::CallFilter {
                    session_id: session_id.as_deref(),
                    familiar_id: familiar_id.as_deref(),
                    ..Default::default()
                },
            )?;
            json_response(
                200,
                &serde_json::json!({
                    "ok": true,
                    "lifecycle": crate::coven_calls::LIFECYCLE_CONTRACT,
                    "calls": calls,
                }),
            )
        }
        ("GET", path) if path.starts_with("/coven-calls/") => {
            let call_id = path.trim_start_matches("/coven-calls/");
            let calls = report_coven_calls(
                coven_home,
                crate::coven_calls::CallFilter {
                    call_id: Some(call_id),
                    ..Default::default()
                },
            )?;
            match calls.into_iter().next() {
                Some(call) => json_response(
                    200,
                    &serde_json::json!({
                        "ok": true,
                        "lifecycle": crate::coven_calls::LIFECYCLE_CONTRACT,
                        "call": call,
                    }),
                ),
                None => api_error(
                    404,
                    "call_not_found",
                    "Coven call was not found.",
                    Some(serde_json::json!({ "callId": call_id })),
                ),
            }
        }

        ("GET", "/memory/overview") => {
            json_response(200, &crate::cockpit_sources::memory_overview(coven_home)?)
        }
        ("GET", path) if path.starts_with("/memory/") => {
            let id = path.trim_start_matches("/memory/");
            if id.contains('/') || Uuid::parse_str(id).is_err() {
                return api_error(400, "invalid_request", "Memory id must be a UUID.", None);
            }
            match crate::cockpit_sources::read_memory_detail(coven_home, id) {
                Ok(Some(detail)) => json_response(200, &detail),
                Ok(None) => api_error(
                    404,
                    "memory_not_found",
                    "Memory entry was not found.",
                    Some(serde_json::json!({ "memoryId": id })),
                ),
                Err(error) => match error
                    .downcast_ref::<crate::cockpit_sources::MemoryContentError>()
                {
                    Some(crate::cockpit_sources::MemoryContentError::TooLarge { max_bytes }) => {
                        api_error(
                            413,
                            "memory_content_too_large",
                            "Memory entry exceeds the maximum readable size.",
                            Some(serde_json::json!({
                                "memoryId": id,
                                "maxBytes": max_bytes,
                            })),
                        )
                    }
                    Some(crate::cockpit_sources::MemoryContentError::InvalidUtf8) => api_error(
                        422,
                        "memory_content_invalid",
                        "Memory entry is not valid UTF-8.",
                        Some(serde_json::json!({ "memoryId": id })),
                    ),
                    Some(crate::cockpit_sources::MemoryContentError::MissingOrUnsafe) => api_error(
                        404,
                        "memory_not_found",
                        "Memory entry was not found.",
                        Some(serde_json::json!({ "memoryId": id })),
                    ),
                    Some(crate::cockpit_sources::MemoryContentError::Unavailable(_)) => api_error(
                        503,
                        "memory_content_unavailable",
                        "Memory entry content is temporarily unavailable.",
                        Some(serde_json::json!({ "memoryId": id })),
                    ),
                    None => api_error(
                        503,
                        "memory_content_unavailable",
                        "Memory entry content is temporarily unavailable.",
                        Some(serde_json::json!({ "memoryId": id })),
                    ),
                },
            }
        }
        ("GET", "/memory") => json_response(200, &crate::cockpit_sources::scan_memory(coven_home)?),
        ("GET", "/research") => {
            json_response(200, &crate::cockpit_sources::read_research(coven_home)?)
        }
        ("POST", "/store/vacuum") => vacuum_store(coven_home, runtime.store_pool()),
        ("POST", "/travel/profiles") => generate_travel_profile(coven_home, body),
        ("POST", "/travel/deltas") => {
            let q = query.unwrap_or_default();
            upload_travel_delta(coven_home, body, q)
        }
        ("GET", "/travel/state") => {
            let q = query.unwrap_or_default();
            travel_state(coven_home, q, runtime.store_pool())
        }
        ("POST", "/scheduler/decisions") => {
            hub_mutation_response(coven_home, || scheduler_decision(coven_home, body))
        }
        ("POST", "/scheduler/redispatch") => {
            hub_mutation_response(coven_home, || scheduler_redispatch(coven_home, body))
        }
        ("GET", "/hub/status") => crate::hub::hub_status(coven_home),
        ("POST", "/hub/nodes") => {
            hub_mutation_response(coven_home, || crate::hub::register_node(coven_home, body))
        }
        ("GET", "/hub/nodes") => crate::hub::list_nodes(coven_home),
        ("POST", path) if path.starts_with("/hub/nodes/") && path.ends_with("/health") => {
            let node_id = path
                .trim_start_matches("/hub/nodes/")
                .trim_end_matches("/health");
            hub_mutation_response(coven_home, || {
                crate::hub::report_node_health(coven_home, node_id, body)
            })
        }
        ("POST", path) if path.starts_with("/hub/nodes/") && path.ends_with("/poll") => {
            let node_id = path
                .trim_start_matches("/hub/nodes/")
                .trim_end_matches("/poll");
            hub_mutation_response(coven_home, || crate::hub::poll_node(coven_home, node_id))
        }
        ("POST", path) if path.starts_with("/hub/nodes/") && path.ends_with("/dispatch") => {
            let node_id = path
                .trim_start_matches("/hub/nodes/")
                .trim_end_matches("/dispatch");
            hub_mutation_response(coven_home, || {
                crate::hub::dispatch_to_node(coven_home, node_id, body)
            })
        }
        ("GET", path) if path.starts_with("/hub/dispatches/") => {
            let job_id = path.trim_start_matches("/hub/dispatches/");
            crate::hub::get_dispatch(coven_home, job_id)
        }
        ("GET", path) if path.starts_with("/hub/nodes/") => {
            let node_id = path.trim_start_matches("/hub/nodes/");
            crate::hub::get_node(coven_home, node_id)
        }
        ("POST", "/hub/jobs") => {
            hub_mutation_response(coven_home, || crate::hub::enqueue_job(coven_home, body))
        }
        ("GET", "/hub/jobs") => {
            let q = query.unwrap_or_default();
            crate::hub::list_jobs(coven_home, q)
        }
        ("POST", path) if path.starts_with("/hub/jobs/") && path.ends_with("/assign") => {
            let job_id = path
                .trim_start_matches("/hub/jobs/")
                .trim_end_matches("/assign");
            hub_mutation_response(coven_home, || {
                crate::hub::assign_job(coven_home, job_id, body)
            })
        }
        ("POST", path) if path.starts_with("/hub/jobs/") && path.ends_with("/complete") => {
            let job_id = path
                .trim_start_matches("/hub/jobs/")
                .trim_end_matches("/complete");
            hub_mutation_response(coven_home, || {
                crate::hub::complete_job(coven_home, job_id, body, runtime)
            })
        }
        ("GET", path) if path.starts_with("/hub/jobs/") => {
            let job_id = path.trim_start_matches("/hub/jobs/");
            crate::hub::get_job(coven_home, job_id)
        }
        ("GET", "/hub/routing") => crate::hub::list_routing_table(coven_home),
        ("GET", path) if path.starts_with("/scheduler/decisions/") => {
            let decision_id = path.trim_start_matches("/scheduler/decisions/");
            get_scheduler_decision(coven_home, decision_id, runtime.store_pool())
        }
        ("GET", path) if path.starts_with("/scheduler/loops/") => {
            let loop_id = path.trim_start_matches("/scheduler/loops/");
            get_scheduler_loop_state(coven_home, loop_id, runtime.store_pool())
        }
        (_, path) if path.starts_with("/attribution/") => crate::reply_attribution_routes::route(
            coven_home, method, path, body, runtime, authority,
        ),
        ("GET", "/sessions") => list_sessions_response(coven_home, query, runtime.store_pool()),
        ("POST", "/sessions") => launch_session(coven_home, body, runtime, authority),
        ("POST", crate::dispatch::ROUTE) => crate::dispatch::launch(
            coven_home,
            body,
            authority,
            &mut |launch, writer| match writer {
                Some(writer) => runtime.launch_session_with_writer(launch, writer),
                None => runtime.launch_session(launch),
            },
        ),
        ("GET", "/main-session") => crate::main_session_routes::get_main_session(coven_home, query),
        ("POST", "/main-session/turn") => {
            crate::main_session_routes::turn(coven_home, body, runtime, authority)
        }
        ("POST", "/main-session/reset") => {
            crate::main_session_routes::reset(coven_home, body, runtime)
        }
        ("POST", "/main-session/rollover") => {
            crate::main_session_routes::rollover(coven_home, body)
        }
        ("POST", "/adopted-sessions") => {
            launch_adopted_session(coven_home, body, runtime, authority, None, None)
        }
        ("POST", "/sessions/external") => register_external_session(coven_home, body, runtime),
        ("POST", path) if path.starts_with("/sessions/") && path.ends_with("/adopted-input") => {
            let session_id = session_action_id(path, "/adopted-input");
            record_adopted_input(coven_home, session_id, body, runtime, None, None)
        }
        ("POST", path) if path.starts_with("/sessions/") && path.ends_with("/complete") => {
            let session_id = session_action_id(path, "/complete");
            complete_external_session(coven_home, session_id, body, runtime.store_pool())
        }
        ("POST", path) if path.starts_with("/sessions/") && path.ends_with("/input") => {
            let session_id = session_action_id(path, "/input");
            record_input(coven_home, session_id, body, runtime)
        }
        ("POST", path) if path.starts_with("/sessions/") && path.ends_with("/kill") => {
            let session_id = session_action_id(path, "/kill");
            kill_session(coven_home, session_id, body, runtime)
        }
        ("POST", path) if path.starts_with("/sessions/") && path.ends_with("/handoffs") => {
            let session_id = session_action_id(path, "/handoffs");
            emit_handoff(coven_home, session_id, body)
        }
        ("POST", path)
            if path.starts_with("/sessions/")
                && path.contains("/handoffs/")
                && path.ends_with("/claim") =>
        {
            claim_session_handoff(coven_home, path, body)
        }
        ("POST", path)
            if path.starts_with("/sessions/")
                && path.contains("/handoffs/")
                && path.ends_with("/ack") =>
        {
            acknowledge_session_handoff(coven_home, path, body)
        }
        ("POST", path)
            if path.starts_with("/sessions/")
                && path.contains("/handoffs/")
                && path.ends_with("/continuations") =>
        {
            import_handoff_continuation(coven_home, path, body)
        }
        ("GET", path) if path.starts_with("/sessions/") && path.ends_with("/handoffs") => {
            let session_id = session_action_id(path, "/handoffs");
            list_session_handoffs(
                coven_home,
                session_id,
                query.unwrap_or_default(),
                runtime.store_pool(),
            )
        }
        ("GET", path) if path.starts_with("/sessions/") && path.ends_with("/log") => {
            let session_id = session_action_id(path, "/log");
            list_session_log(coven_home, session_id, runtime.store_pool())
        }
        ("GET", path) if path.starts_with("/sessions/") && path.ends_with("/events") => {
            let session_id = session_action_id(path, "/events");
            let q = query.unwrap_or_default();
            list_session_events_with_pool(coven_home, session_id, q, runtime.store_pool())
        }
        ("GET", path) if path.starts_with("/sessions/") && path.contains("/artifacts/") => {
            let q = query.unwrap_or_default();
            get_session_artifact(coven_home, path, q, runtime.store_pool())
        }
        ("GET", path) if path.starts_with("/sessions/") => {
            let session_id = path.strip_prefix("/sessions/").unwrap_or(path);
            with_read_store(runtime.store_pool(), coven_home, |conn| {
                match store::get_session(conn, session_id)? {
                    // A dispatched session also reports who dispatched it and
                    // under which permission. Every other record is unchanged.
                    Some(session) => match crate::dispatch::attribution(conn, &session.id)? {
                        Some(dispatch) => json_response(
                            200,
                            &crate::dispatch::DispatchedSession {
                                session: &session,
                                dispatch,
                            },
                        ),
                        None => json_response(200, &session),
                    },
                    None => api_error(
                        404,
                        "session_not_found",
                        "Session was not found.",
                        Some(json!({ "sessionId": session_id })),
                    ),
                }
            })
        }
        ("GET", "/events") => {
            let q = query.unwrap_or_default();
            match query_param(q, "sessionId") {
                Some(session_id) => {
                    list_session_events_with_pool(coven_home, session_id, q, runtime.store_pool())
                }
                None => api_error(
                    400,
                    "invalid_request",
                    "sessionId query parameter is required.",
                    None,
                ),
            }
        }
        _ => api_error(404, "not_found", "Route not found.", None),
    }
}

pub(crate) fn store_path(coven_home: &Path) -> std::path::PathBuf {
    coven_home.join("coven.sqlite3")
}

fn with_read_store<T>(
    pool: Option<&store::pool::StorePool>,
    coven_home: &Path,
    read: impl FnOnce(&mut rusqlite::Connection) -> Result<T>,
) -> Result<T> {
    let path = store_path(coven_home);
    match pool {
        Some(pool) => pool.with_read_connection(&path, read),
        None => {
            let mut conn = store::open_event_page(&path)?;
            read(&mut conn)
        }
    }
}

fn with_write_store<T>(
    pool: Option<&store::pool::StorePool>,
    coven_home: &Path,
    write: impl FnOnce(&mut rusqlite::Connection) -> Result<T>,
) -> Result<T> {
    let path = store_path(coven_home);
    match pool {
        Some(pool) => pool.with_write_connection(&path, write),
        None => {
            let mut conn = store::open_store(&path)?;
            write(&mut conn)
        }
    }
}

#[cfg(test)]
mod owner_close_outcome_unknown_route_tests {
    use super::*;
    use crate::ward_audit_census::tests::seed_held_window;
    use coven_threads_core::{AuditEventType, WindowCloseReason};

    const RATIONALE: &str = "The daemon stopped mid-apply; I cannot tell if the file was written.";

    fn past_deadline() -> Result<time::OffsetDateTime> {
        Ok(time::OffsetDateTime::parse(
            "2026-09-13T00:05:00Z",
            &time::format_description::well_known::Rfc3339,
        )?)
    }

    fn home_with_window(intent: bool) -> Result<(tempfile::TempDir, String)> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        let id = seed_held_window(&conn, intent, past_deadline()?)?;
        Ok((home, id))
    }

    fn route(id: &str) -> String {
        format!("/api/v1/threads/proposals/{id}/close-outcome-unknown")
    }

    /// As the daemon dispatches it: `OwnerLocalIpc` arrives with the owner
    /// socket's proof, `Tcp` without.
    fn close_as(
        home: &Path,
        id: &str,
        body: &Value,
        authority: RequestAuthority,
    ) -> Result<(u16, Value)> {
        let connection = crate::daemon::OwnerIpcConnection::for_tests();
        let owner_ipc = (authority == RequestAuthority::OwnerLocalIpc).then_some(&connection);
        let response = handle_daemon_request(
            "POST",
            &route(id),
            home,
            None,
            Some(&body.to_string()),
            &NoopSessionRuntime,
            authority,
            owner_ipc,
        )?;
        Ok((response.status, serde_json::from_str(&response.body)?))
    }

    fn close(home: &Path, id: &str, rationale: &str) -> Result<(u16, Value)> {
        close_as(
            home,
            id,
            &json!({ "rationale": rationale }),
            RequestAuthority::OwnerLocalIpc,
        )
    }

    /// `(id, event_type, approver, detail)` for one proposal, in append order.
    type AuditRow = (i64, String, Option<String>, Option<String>);

    fn rows(home: &Path, id: &str) -> Result<Vec<AuditRow>> {
        let conn = store::open_store(&home.join(crate::STORE_FILE_NAME))?;
        let mut statement = conn.prepare(
            "SELECT id, event_type, approver, detail FROM ward_audit WHERE proposal_id=?1 ORDER BY id",
        )?;
        let rows = statement
            .query_map([id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn closes(home: &Path, id: &str) -> Result<usize> {
        Ok(rows(home, id)?
            .iter()
            .filter(|row| row.1 == AuditEventType::ProposalOutcomeUnresolved.tag())
            .count())
    }

    #[test]
    fn owner_closes_a_held_interrupted_apply_exactly_once() -> Result<()> {
        let (home, id) = home_with_window(true)?;
        let before = rows(home.path(), &id)?;

        let (status, body) = close(home.path(), &id, RATIONALE)?;

        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body["decision"],
            WindowCloseReason::RecoveryUnresolved.tag()
        );
        assert_eq!(
            body["eventType"],
            AuditEventType::ProposalOutcomeUnresolved.tag()
        );
        assert_eq!(body["idempotent"], false);
        let after = rows(home.path(), &id)?;
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(
            &after[..before.len()],
            &before[..],
            "earlier rows, including the intent, changed"
        );
        let close_row = after.last().context("the close row")?;
        assert_eq!(close_row.2.as_deref(), Some(OWNER_LOCAL_DECISION_ACTOR));
        let detail: Value = serde_json::from_str(close_row.3.as_deref().context("detail")?)?;
        assert_eq!(detail["attestation"]["eligibility"], "interrupted_apply");
        assert_eq!(detail["attestation"]["apply_intent_present"], true);
        assert_eq!(detail["rationale"], RATIONALE);

        // A repeated identical command is idempotent; a different one is refused.
        let (status, body) = close(home.path(), &id, RATIONALE)?;
        assert_eq!((status, &body["idempotent"]), (200, &json!(true)), "{body}");
        assert_eq!(body["auditId"], close_row.0);
        let (status, body) = close(home.path(), &id, "a different owner request")?;
        assert_eq!(
            (status, &body["why"]),
            (409, &json!("proposal-already-decided"))
        );
        assert_eq!(closes(home.path(), &id)?, 1);
        Ok(())
    }

    #[test]
    fn concurrent_owner_commands_append_one_close() -> Result<()> {
        let (home, id) = home_with_window(true)?;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let results = (0..2)
            .map(|_| {
                let (home, id, barrier) = (home.path().to_owned(), id.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    close(&home, &id, RATIONALE)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().expect("owner command thread panicked"))
            .collect::<Result<Vec<_>>>()?;

        assert!(
            results.iter().all(|(status, _)| *status == 200),
            "{results:?}"
        );
        let fresh = results
            .iter()
            .filter(|(_, body)| body["idempotent"] == false)
            .count();
        assert_eq!(fresh, 1, "{results:?}");
        assert_eq!(closes(home.path(), &id)?, 1);
        Ok(())
    }

    #[test]
    fn the_close_is_refused_over_tcp_and_with_owner_fields_in_the_request() -> Result<()> {
        let (home, id) = home_with_window(true)?;

        let (status, _) = close_as(
            home.path(),
            &id,
            &json!({ "rationale": RATIONALE }),
            RequestAuthority::Tcp,
        )?;
        assert_eq!(status, 403);
        // The owner comes from the transport, never from the request: a caller
        // (or a daemon) naming itself as the owner is refused.
        let (status, _) = close_as(
            home.path(),
            &id,
            &json!({ "rationale": RATIONALE, "ownerPrincipal": "coven:scheduler" }),
            RequestAuthority::OwnerLocalIpc,
        )?;
        assert_eq!(status, 400);
        for blank in ["", " \t\n"] {
            let (status, _) = close(home.path(), &id, blank)?;
            assert_eq!(status, 400);
        }
        assert_eq!(closes(home.path(), &id)?, 0);
        Ok(())
    }

    /// The in-process entry points default to `RequestAuthority::OwnerLocalIpc`
    /// (the CLI's `ward decide`, `familiar_cli` and any future scheduler or
    /// automation caller use them). None of them is the owner's IPC connection,
    /// so none may mint the owner for this close (#1951 review I1).
    #[test]
    fn an_in_process_owner_local_caller_cannot_close() -> Result<()> {
        let (home, id) = home_with_window(true)?;
        let body = json!({ "rationale": RATIONALE }).to_string();
        let defaulted =
            handle_request_with_body("POST", &route(&id), home.path(), None, Some(&body))?;
        assert_eq!(defaulted.status, 403, "{}", defaulted.body);
        let explicit = handle_request_with_runtime_and_authority(
            "POST",
            &route(&id),
            home.path(),
            None,
            Some(&body),
            &NoopSessionRuntime,
            RequestAuthority::OwnerLocalIpc,
        )?;
        assert_eq!(explicit.status, 403, "{}", explicit.body);
        assert_eq!(closes(home.path(), &id)?, 0);
        Ok(())
    }

    #[test]
    fn the_ordinary_decision_writer_refuses_a_daemon_self_attestation() -> Result<()> {
        let (home, id) = home_with_window(true)?;
        let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        // The ordinary decision writer cannot write this event at all. This
        // is Coven's refusal only: the store itself would accept a row whose
        // owner fields a daemon filled in (Threads design record, section
        // 3.3), so "never automatic" rests on the owner-socket proof.
        let error = append_proposal_decision_audit(
            &conn,
            ProposalDecisionAudit {
                event_type: AuditEventType::ProposalOutcomeUnresolved,
                proposal_id: &id,
                familiar_id: "sage",
                weave_hash: &[0_u8; 32],
                approver: Some(&coven_threads_core::WriterId::new("coven:scheduler")),
                files_touched: &["reviewed/skill.md".to_owned()],
                decision: WindowCloseReason::RecoveryUnresolved.tag(),
                approval_rationale: None,
                approval_path_label: "familiar_review",
                window_close: None,
                channel: coven_threads_core::Channel::Mutation,
            },
            time::OffsetDateTime::now_utc(),
        )
        .expect_err("only the owner command writes an outcome-unknown close");
        assert!(format!("{error:#}").contains("owner"), "{error:#}");
        assert_eq!(closes(home.path(), &id)?, 0);
        Ok(())
    }

    #[test]
    fn windows_that_are_not_held_are_refused() -> Result<()> {
        // Before the deadline the window is still live.
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        let live = seed_held_window(
            &conn,
            true,
            time::OffsetDateTime::now_utc() + time::Duration::hours(1),
        )?;
        let (status, body) = close(home.path(), &live, RATIONALE)?;
        assert_eq!(
            (status, &body["why"]),
            (409, &json!("proposal-veto-window-open")),
            "{body}"
        );
        assert_eq!(closes(home.path(), &live)?, 0);

        // A pending proposal is still the ordinary path's.
        let (home, pending) = home_with_window(true)?;
        fs::create_dir_all(home.path().join("pending"))?;
        fs::write(
            home.path().join("pending").join(format!("{pending}.json")),
            b"{}",
        )?;
        let (status, body) = close(home.path(), &pending, RATIONALE)?;
        assert_eq!(
            (status, &body["why"]),
            (409, &json!("close-outcome-unknown-window-not-held")),
            "{body}"
        );
        assert_eq!(closes(home.path(), &pending)?, 0);

        // A post-marker window without an intent is option A's to settle.
        let (home, orphan) = home_with_window(false)?;
        let (status, body) = close(home.path(), &orphan, RATIONALE)?;
        assert_eq!(
            (status, &body["why"]),
            (409, &json!("close-outcome-unknown-not-eligible")),
            "{body}"
        );

        // A window with no opening at all.
        let (status, _) = close(home.path(), &Uuid::new_v4().to_string(), RATIONALE)?;
        assert_eq!(status, 409);
        assert_eq!(closes(home.path(), &orphan)?, 0);
        Ok(())
    }

    #[test]
    fn a_crashed_decisions_leftover_reservation_is_released_not_in_flight() -> Result<()> {
        // A crash mid-apply leaves its persisted reservation. The decision
        // path holds the Ward lock for its whole run and needs a pending file
        // or live claim, so without either the reservation is only leftover
        // capacity: it neither blocks the owner nor outlives the close.
        let (home, id) = home_with_window(true)?;
        let token = format!("proposal:{id}:approve");
        {
            let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
            conn.execute(
                "INSERT INTO coven_ward_audit_reservations (token, purpose, reserved_bytes)
                 VALUES (?1, 'proposal-approval-automatic', 4096)",
                [&token],
            )?;
        }

        let (status, body) = close(home.path(), &id, RATIONALE)?;

        assert_eq!(status, 200, "{body}");
        let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        let left: i64 = conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations WHERE token = ?1",
            [&token],
            |row| row.get(0),
        )?;
        assert_eq!(
            left, 0,
            "the close must release the proposal's leftover reservation"
        );
        Ok(())
    }

    #[test]
    fn concurrent_commands_with_different_requests_close_once() -> Result<()> {
        let (home, id) = home_with_window(true)?;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let results = ["first owner request", "second owner request"]
            .into_iter()
            .map(|rationale| {
                let (home, id, barrier) = (home.path().to_owned(), id.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    close(&home, &id, rationale)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().expect("owner command thread panicked"))
            .collect::<Result<Vec<_>>>()?;

        let mut statuses = results
            .iter()
            .map(|(status, _)| *status)
            .collect::<Vec<_>>();
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 409], "{results:?}");
        assert!(results
            .iter()
            .any(|(_, body)| body["why"] == json!("proposal-already-decided")));
        assert_eq!(closes(home.path(), &id)?, 1);
        Ok(())
    }

    #[test]
    fn a_missing_or_malformed_store_marker_refuses_the_close() -> Result<()> {
        // The marker is set when the store is created. Without a canonical
        // one the attestation cannot be built; it never defaults.
        for marker in [None, Some("-1"), Some("07"), Some("not-a-number")] {
            let (home, id) = home_with_window(true)?;
            {
                let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
                match marker {
                    None => conn.execute(
                        "DELETE FROM store_meta WHERE key = 'threads_window_durability_v1'",
                        [],
                    )?,
                    Some(value) => conn.execute(
                        "UPDATE store_meta SET value = ?1 WHERE key = 'threads_window_durability_v1'",
                        [value],
                    )?,
                };
            }
            let (status, body) = close(home.path(), &id, RATIONALE)?;
            assert_eq!(
                (status, &body["why"]),
                (409, &json!("close-outcome-unknown-marker-invalid")),
                "{marker:?}: {body}"
            );
            assert_eq!(closes(home.path(), &id)?, 0);
        }
        Ok(())
    }

    #[test]
    fn the_close_observes_artifacts_under_the_proposal_store_lock() -> Result<()> {
        // `ward_write_audit_lock` is per process, and `coven ward approve`
        // decides in its own process. Every pending-store rename takes the
        // store lock, so a close that observes artifacts under it cannot miss
        // a proposal mid-rename from pending to claim.
        let (home, id) = home_with_window(true)?;
        fs::create_dir_all(home.path().join("pending"))?;
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder_home = home.path().to_owned();
        let holder = std::thread::spawn(move || {
            crate::proposal_store::with_store_lock(&holder_home, || {
                held_tx.send(()).ok();
                release_rx.recv().ok();
                Ok(())
            })
        });
        held_rx.recv()?;
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (closer_home, closer_id) = (home.path().to_owned(), id.clone());
        let closer = std::thread::spawn(move || {
            let result = close(&closer_home, &closer_id, RATIONALE);
            done_tx.send(()).ok();
            result
        });

        let finished_while_locked = done_rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .is_ok();
        release_tx.send(())?;
        holder.join().expect("store lock holder panicked")?;
        let (status, body) = closer.join().expect("owner command thread panicked")?;

        assert!(
            !finished_while_locked,
            "the close observed the proposal store without its lock"
        );
        assert_eq!(status, 200, "{body}");
        Ok(())
    }

    #[test]
    fn a_receipt_time_that_does_not_round_trip_is_refused_not_a_server_error() -> Result<()> {
        // The store binds staged_at to the receipt's stored text; Threads
        // compares parsed times. A receipt stored in another RFC 3339
        // spelling must be a typed refusal, not a failed insert.
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        let id = crate::ward_audit_census::tests::seed_held_window_at(
            &conn,
            true,
            past_deadline()?,
            "2026-09-13T00:00:00+00:00",
        )?;

        let (status, body) = close(home.path(), &id, RATIONALE)?;

        assert_eq!(
            (status, &body["why"]),
            (409, &json!("close-outcome-unknown-history-invalid")),
            "{body}"
        );
        assert_eq!(closes(home.path(), &id)?, 0);
        Ok(())
    }

    #[test]
    fn a_live_claim_keeps_the_window_with_the_ordinary_path() -> Result<()> {
        let (home, id) = home_with_window(true)?;
        fs::create_dir_all(home.path().join("pending"))?;
        fs::write(
            home.path()
                .join("pending")
                .join(format!("{id}.json.approve.deciding")),
            b"{}",
        )?;
        let (status, body) = close(home.path(), &id, RATIONALE)?;
        assert_eq!(
            (status, &body["why"]),
            (409, &json!("close-outcome-unknown-window-not-held")),
            "{body}"
        );
        assert_eq!(closes(home.path(), &id)?, 0);
        Ok(())
    }

    #[test]
    fn a_retained_applying_sidecar_alone_is_an_interrupted_apply() -> Result<()> {
        let (home, id) = home_with_window(false)?;
        let quarantine = home.path().join("pending").join("quarantine");
        fs::create_dir_all(&quarantine)?;
        let sidecar = quarantine.join(format!(
            "{id}.json.approve.deciding.interrupted.{}",
            Uuid::new_v4()
        ));
        let sidecar_bytes: &[u8] = br#"{"decisionState":{"phase":"applying"}}"#;
        fs::write(&sidecar, sidecar_bytes)?;
        let (status, body) = close(home.path(), &id, RATIONALE)?;
        assert_eq!(status, 200, "{body}");
        // The close attests; it preserves the evidence it attests about
        // (#1951 review M4), on the first command and on a repeat.
        let (repeat, repeat_body) = close(home.path(), &id, RATIONALE)?;
        assert_eq!(repeat, 200, "{repeat_body}");
        assert_eq!(fs::read(&sidecar)?, sidecar_bytes);
        assert_eq!(fs::read_dir(&quarantine)?.count(), 1);
        let detail: Value = serde_json::from_str(
            rows(home.path(), &id)?
                .last()
                .and_then(|row| row.3.clone())
                .as_deref()
                .context("detail")?,
        )?;
        assert_eq!(detail["attestation"]["eligibility"], "interrupted_apply");
        assert_eq!(detail["attestation"]["apply_intent_present"], false);
        assert_eq!(detail["attestation"]["applying_sidecar_retained"], true);
        Ok(())
    }

    #[test]
    fn retained_evidence_keeps_a_pre_marker_window_with_recovery() -> Result<()> {
        // Quarantined (non-applying) evidence or a replay copy means recovery
        // or owner restore may still act: not a pre-marker orphan.
        for retained in ["quarantine", "replay"] {
            let (home, id) = home_with_window(false)?;
            let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
            conn.execute(
                "UPDATE store_meta SET value = (SELECT CAST(MAX(id) AS TEXT) FROM ward_audit)
                 WHERE key = 'threads_window_durability_v1'",
                [],
            )?;
            if retained == "quarantine" {
                let quarantine = home.path().join("pending").join("quarantine");
                fs::create_dir_all(&quarantine)?;
                fs::write(
                    quarantine.join(format!("{id}.json.invalid.{}", Uuid::new_v4())),
                    b"{}",
                )?;
            } else {
                conn.execute(
                    "INSERT INTO coven_window_replay (proposal_id, submission_id, envelope)
                     SELECT proposal_id, id, x'00' FROM ward_audit
                     WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
                    [&id],
                )?;
            }
            let (status, body) = close(home.path(), &id, RATIONALE)?;
            assert_eq!(
                (status, &body["why"]),
                (409, &json!("close-outcome-unknown-not-eligible")),
                "{retained}: {body}"
            );
            assert_eq!(closes(home.path(), &id)?, 0);
        }
        Ok(())
    }

    #[test]
    fn a_pre_marker_orphan_may_be_closed_by_the_owner() -> Result<()> {
        let (home, id) = home_with_window(false)?;
        let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        // The receipt predates the durability marker: no intent row is not
        // proof that nothing was written.
        conn.execute(
            "UPDATE store_meta SET value = (SELECT CAST(MAX(id) AS TEXT) FROM ward_audit)
             WHERE key = 'threads_window_durability_v1'",
            [],
        )?;

        let (status, body) = close(home.path(), &id, RATIONALE)?;

        assert_eq!(status, 200, "{body}");
        let detail: Value = serde_json::from_str(
            rows(home.path(), &id)?
                .last()
                .and_then(|row| row.3.clone())
                .as_deref()
                .context("detail")?,
        )?;
        assert_eq!(detail["attestation"]["eligibility"], "pre_marker_history");
        assert_eq!(detail["attestation"]["apply_intent_present"], false);
        Ok(())
    }

    /// The boundary itself (#1951 review nit 7). The marker is the highest
    /// audit id the store held when it was written, so a receipt with exactly
    /// that id is pre-marker history, and the next id is option A's.
    #[test]
    fn the_marker_boundary_is_inclusive_for_the_owner_close() -> Result<()> {
        for (offset, expected) in [(0_i64, 200_u16), (-1, 409)] {
            let (home, id) = home_with_window(false)?;
            let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
            let submission: i64 = conn.query_row(
                "SELECT id FROM ward_audit
                 WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
                [&id],
                |row| row.get(0),
            )?;
            conn.execute(
                "UPDATE store_meta SET value = ?1 WHERE key = 'threads_window_durability_v1'",
                [(submission + offset).to_string()],
            )?;

            let (status, body) = close(home.path(), &id, RATIONALE)?;

            assert_eq!(status, expected, "marker = submission {offset:+}: {body}");
            if expected == 200 {
                assert_eq!(closes(home.path(), &id)?, 1);
            } else {
                assert_eq!(body["why"], "close-outcome-unknown-not-eligible", "{body}");
                assert_eq!(closes(home.path(), &id)?, 0);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod outcome_unresolved_terminal_tests {
    use super::*;
    use coven_threads_core::{AuditEventType, WindowCloseReason};

    fn store_with_outcome_unresolved_close(
    ) -> Result<(tempfile::TempDir, rusqlite::Connection, String)> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        let (id, _) = crate::ward_audit_census::tests::seed_owner_outcome_unresolved(&conn)?;
        Ok((home, conn, id))
    }

    #[test]
    fn outcome_unresolved_close_is_a_terminal_with_its_own_label() -> Result<()> {
        let (_home, conn, id) = store_with_outcome_unresolved_close()?;

        let terminal = proposal_terminal_event(&conn, &id)?
            .context("an outcome-unknown close is a terminal")?;

        assert_eq!(
            terminal.event_type,
            AuditEventType::ProposalOutcomeUnresolved.tag()
        );
        assert_eq!(
            terminal
                .window_close
                .as_ref()
                .map(|close| close.reason.clone()),
            Some(WindowCloseReason::RecoveryUnresolved)
        );
        let label = terminal_decision_label(&terminal);
        assert_ne!(
            label, "rejected",
            "outcome unknown must never read as rejected"
        );
        assert_eq!(label, WindowCloseReason::RecoveryUnresolved.tag());
        Ok(())
    }

    #[test]
    fn ordinary_decisions_cannot_append_after_an_outcome_unresolved_close() -> Result<()> {
        let (_home, conn, id) = store_with_outcome_unresolved_close()?;
        let close = coven_threads_core::ProposalWindowCloseAuditDetail {
            reason: WindowCloseReason::Vetoed,
            replay_hash_matched: None,
            rationale: None,
        };

        let error = append_proposal_decision_audit(
            &conn,
            ProposalDecisionAudit {
                event_type: AuditEventType::ProposalVetoed,
                proposal_id: &id,
                familiar_id: "sage",
                weave_hash: &[0_u8; 32],
                approver: None,
                files_touched: &["reviewed/skill.md".to_owned()],
                decision: WindowCloseReason::Vetoed.tag(),
                approval_rationale: None,
                approval_path_label: "familiar_review",
                window_close: Some(&close),
                channel: coven_threads_core::Channel::Mutation,
            },
            time::OffsetDateTime::now_utc(),
        )
        .expect_err("a second terminal must be refused");

        assert!(
            format!("{error:#}").contains("already has a terminal"),
            "{error:#}"
        );
        Ok(())
    }

    #[test]
    fn outcome_unresolved_is_a_known_ward_audit_event_tag() {
        validate_ward_audit_event_tag(AuditEventType::ProposalOutcomeUnresolved.tag())
            .expect("the 0.3.0 terminal is a ward_audit event tag");
    }

    #[test]
    fn a_window_closed_as_outcome_unresolved_is_not_restored_for_review() -> Result<()> {
        // No intent row: only the terminal itself keeps it out of restore.
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        let (id, _) =
            crate::ward_audit_census::tests::seed_owner_outcome_unresolved_with(&conn, false)?;
        let submission: i64 = conn.query_row(
            "SELECT id FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_submitted'",
            [&id],
            |row| row.get(0),
        )?;
        conn.execute(
            "INSERT INTO coven_window_replay (proposal_id, submission_id, envelope) VALUES (?1, ?2, X'7B7D')",
            rusqlite::params![id, submission],
        )?;

        let missing = window_recovery::missing_windows(home.path(), &conn, Some(&id))?;

        assert!(
            missing.is_empty(),
            "a closed window was offered for restore: {missing:?}"
        );
        Ok(())
    }
}

pub(crate) fn parse_body(body: Option<&str>) -> Result<Value> {
    match body.filter(|body| !body.trim().is_empty()) {
        Some(body) => serde_json::from_str(body).context("failed to parse request body"),
        None => Ok(json!({})),
    }
}

pub(crate) fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|part| {
        let (candidate, value) = part.split_once('=')?;
        (candidate == key).then_some(value)
    })
}

pub(crate) fn decoded_query_param(query: &str, key: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find_map(|(candidate, value)| (candidate == key).then_some(value.into_owned()))
}

fn session_action_id<'a>(path: &'a str, suffix: &str) -> &'a str {
    path.strip_prefix("/sessions/")
        .and_then(|rest| rest.strip_suffix(suffix))
        .unwrap_or_default()
}

pub(crate) fn current_timestamp() -> String {
    UtcTime::now().nanos_z()
}

/// The daemon has no periodic maintenance loop, so the sessions list — the
/// endpoint Cave polls constantly — doubles as the reap tick for rows a dead
/// `coven run` stranded in `created` (#342). Throttled so back-to-back polls
/// don't each pay a write, and best-effort: a failed repair never fails the
/// read it piggybacks on. Startup recovery covers daemons nobody lists.
const STALE_CREATED_REAP_INTERVAL_SECS: u64 = 60;

fn reap_stale_created_sessions_if_due(coven_home: &Path, pool: Option<&store::pool::StorePool>) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST_REAP_EPOCH_SECS: AtomicU64 = AtomicU64::new(0);

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let last = LAST_REAP_EPOCH_SECS.load(Ordering::Relaxed);
    if now_secs.saturating_sub(last) < STALE_CREATED_REAP_INTERVAL_SECS {
        return;
    }
    if LAST_REAP_EPOCH_SECS
        .compare_exchange(last, now_secs, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        // Another connection claimed this tick.
        return;
    }
    let cutoff = (UtcTime::now()
        - jiff::SignedDuration::from_secs(crate::daemon::STALE_CREATED_TTL_SECS))
    .nanos_z();
    let _ = with_write_store(pool, coven_home, |conn| {
        store::mark_stale_created_sessions_failed(conn, &cutoff, &current_timestamp())
    });
}

#[cfg(test)]
pub(crate) mod tests;
